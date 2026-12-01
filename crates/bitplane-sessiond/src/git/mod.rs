//! The `git` module: status per repo path, blobs at HEAD or the index, and
//! watching repos, all read through the git CLI (ADR 0032). A repo path is
//! a worktree: a folder holding `.git`. Watches cover the worktree and its
//! git dirs recursively.

mod repo;
mod status;

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bitplane_protocol::fs::{Blob, READ_LIMIT};
use bitplane_protocol::git::{
    GitRepo, GitRev, GitShowParams, GitStatus, GitStatusParams, GitStatusResult,
};
use bitplane_protocol::{ErrorCode, RpcError, method};
use serde_json::{Value, json};

use crate::env::EnvMap;
use crate::git_cli::GitCli;
use crate::module::{Availability, BoxFuture, Call, Module, ModuleContext, absolute, params};
use crate::watch::{Identity, Subscriber, Target, Targets, Watches};

use repo::Change;
pub use repo::Repo;

const NAMESPACE: &str = "git";

pub const NO_GIT: &str = "git not found on PATH; install it and restart the daemon";

#[derive(Default)]
pub struct Git {
    cli: OnceLock<Arc<GitCli>>,
    watches: Watches,
}

/// Watched repos, each with its git dirs, recursively.
struct Repos {
    cli: Arc<GitCli>,
}

struct Watched {
    repo: Repo,
    identity: (Identity, Identity),
    /// What each subscriber was last sent, so a change that leaves the
    /// status as it was sends nothing.
    sent: HashMap<(u64, String), Outcome>,
}

type Outcome = Result<GitStatus, String>;

impl Git {
    pub fn module() -> Arc<dyn Module> {
        Arc::new(Self::default())
    }

    fn cli(&self) -> &Arc<GitCli> {
        self.cli.get().expect("available only with git")
    }

    async fn status(&self, params: GitStatusParams) -> Result<Value, RpcError> {
        for path in &params.paths {
            absolute(path)?;
        }
        let repos = read_all(
            self.cli(),
            params.paths.into_iter().map(|path| {
                let repo = Repo::at(Path::new(&path));
                (path, repo)
            }),
        )
        .await;
        Ok(json!(GitStatusResult { repos }))
    }

    async fn show(&self, params: GitShowParams) -> Result<Value, RpcError> {
        let repo = absolute(&params.repo)?;
        let relative = Path::new(&params.path);
        if params.path.is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("{} is not a path inside the repo", params.path),
            ));
        }
        let spec = match params.rev {
            GitRev::Head => format!("HEAD:{}", params.path),
            GitRev::Index => format!(":{}", params.path),
            GitRev::Unknown => {
                return Err(RpcError::new(RpcError::INVALID_PARAMS, "unknown rev"));
            }
        };
        let not_found = || {
            RpcError::protocol(
                ErrorCode::NotFound,
                format!("{} is not in {} at {spec}", params.path, params.repo),
                Some(json!({ "repo": params.repo, "path": params.path })),
            )
        };
        if Repo::at(&repo).is_none() {
            return Err(not_found());
        }
        let limit = params.max_bytes.unwrap_or(READ_LIMIT).min(READ_LIMIT);
        let cli = self.cli();
        let size: u64 = cli
            .run(&repo, &["cat-file", "-s", &spec])
            .await
            .ok()
            .and_then(|size| String::from_utf8_lossy(&size).trim().parse().ok())
            .ok_or_else(not_found)?;
        if size > limit {
            return Ok(json!(Blob { size, data: None }));
        }
        let bytes = cli
            .run(&repo, &["cat-file", "blob", &spec])
            .await
            .map_err(|_| not_found())?;
        Ok(json!(Blob {
            size: bytes.len() as u64,
            data: Some(STANDARD.encode(bytes)),
        }))
    }
}

impl Module for Git {
    fn namespace(&self) -> &'static str {
        NAMESPACE
    }

    fn probe(&self, env: &EnvMap) -> Availability {
        let Some(cli) = GitCli::find(env) else {
            return Availability::Unavailable {
                reason: NO_GIT.into(),
            };
        };
        let _ = self.cli.set(Arc::new(cli));
        self.watches.probe()
    }

    fn start(&self, _context: ModuleContext) {
        self.watches.start(Repos {
            cli: self.cli().clone(),
        });
    }

    fn handle(&self, call: Call) -> BoxFuture<'_, Result<Value, RpcError>> {
        Box::pin(async move {
            match call.method.as_str() {
                method::GIT_STATUS => self.status(params(call.params.clone())?).await,
                method::GIT_SHOW => self.show(params(call.params.clone())?).await,
                method::GIT_WATCH => {
                    let params = params(call.params.clone())?;
                    self.watches.watch(&call, params).await
                }
                _ => Err(RpcError::new(
                    RpcError::METHOD_NOT_FOUND,
                    format!("no method {}", call.method),
                )),
            }
        })
    }

    fn disconnected(&self, connection: u64) {
        self.watches.disconnect(connection);
    }
}

impl Targets for Repos {
    type State = Watched;
    const CHANGED: &'static str = method::GIT_CHANGED;

    fn resolve(&self, path: &str) -> Option<(Target, Watched)> {
        let repo = Repo::at(Path::new(path))?;
        let watched = Watched {
            identity: repo.identity()?,
            sent: HashMap::new(),
            repo,
        };
        Some((watched.repo.target(), watched))
    }

    fn is_gone(&self, _key: &Path, watched: &Watched) -> bool {
        watched.repo.is_gone() || watched.repo.identity() != Some(watched.identity)
    }

    fn gone(&self, path: String) -> Value {
        json!(gone_repo(path))
    }

    fn touched<'a>(
        &'a self,
        repos: &'a HashMap<PathBuf, Watched>,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, Vec<PathBuf>> {
        Box::pin(async move {
            let mut touched = Vec::new();
            for (key, watched) in repos {
                let mut worktree = BTreeSet::new();
                let mut relevant = false;
                for path in paths {
                    match watched.repo.change(path) {
                        Change::Relevant => relevant = true,
                        Change::Worktree(relative) => {
                            worktree.insert(relative.to_path_buf());
                        }
                        Change::Irrelevant => {}
                    }
                }
                if !relevant && !worktree.is_empty() {
                    let worktree: Vec<PathBuf> = worktree.into_iter().collect();
                    let ignored = self.cli.ignored(key, &worktree).await;
                    relevant = worktree.iter().any(|path| !ignored.contains(path));
                }
                if relevant {
                    touched.push(key.clone());
                }
            }
            touched
        })
    }

    /// One status read per repo, sent to each subscriber under its own path.
    fn send<'a>(
        &'a self,
        repos: &'a mut HashMap<PathBuf, Watched>,
        targets: Vec<(PathBuf, Vec<Subscriber>)>,
        initial: bool,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let reads: Vec<_> = targets
                .into_iter()
                .map(|(key, subscribers)| {
                    let cli = self.cli.clone();
                    let dir = key.clone();
                    let read = tokio::spawn(async move { status::read(&cli, &dir).await });
                    (key, read, subscribers)
                })
                .collect();
            for (key, read, subscribers) in reads {
                let outcome = read
                    .await
                    .unwrap_or_else(|error| Err(format!("status read failed: {error}")));
                let Some(watched) = repos.get_mut(&key) else {
                    continue;
                };
                if !initial {
                    let current: Vec<_> = subscribers.iter().map(Subscriber::id).collect();
                    watched.sent.retain(|id, _| current.contains(id));
                }
                for subscriber in subscribers {
                    let id = subscriber.id();
                    if !initial && watched.sent.get(&id) == Some(&outcome) {
                        continue;
                    }
                    let repo = repo_state(subscriber.path.clone(), outcome.clone());
                    subscriber.send(method::GIT_CHANGED, repo);
                    watched.sent.insert(id, outcome.clone());
                }
            }
        })
    }
}

/// Every path's state, read in parallel and returned in order.
async fn read_all(
    cli: &Arc<GitCli>,
    paths: impl Iterator<Item = (String, Option<Repo>)>,
) -> Vec<GitRepo> {
    let reads: Vec<_> = paths
        .map(|(path, repo)| {
            let cli = cli.clone();
            let read = repo
                .map(|repo| tokio::spawn(async move { status::read(&cli, &repo.worktree).await }));
            (path, read)
        })
        .collect();
    let mut repos = Vec::with_capacity(reads.len());
    for (path, read) in reads {
        repos.push(match read {
            None => gone_repo(path),
            Some(read) => repo_state(
                path,
                read.await
                    .unwrap_or_else(|error| Err(format!("status read failed: {error}"))),
            ),
        });
    }
    repos
}

fn repo_state(path: String, outcome: Result<GitStatus, String>) -> GitRepo {
    match outcome {
        Ok(status) => GitRepo {
            path,
            status: Some(status),
            gone: false,
            error: None,
        },
        Err(error) => GitRepo {
            path,
            status: None,
            gone: false,
            error: Some(error),
        },
    }
}

fn gone_repo(path: String) -> GitRepo {
    GitRepo {
        path,
        status: None,
        gone: true,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::env::EnvMap;

    #[tokio::test]
    async fn only_paths_git_ignores_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().canonicalize().unwrap();
        let env = EnvMap::from([
            ("PATH".into(), std::env::var("PATH").unwrap_or_default()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ]);
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&worktree)
                .env_clear()
                .envs(&env)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(worktree.join(".gitignore"), "target/\ndist/\n").unwrap();
        std::fs::create_dir_all(worktree.join("target")).unwrap();
        std::fs::write(worktree.join("target/tracked.txt"), "x").unwrap();
        git(&["add", "-f", "target/tracked.txt"]);
        let repos = Repos {
            cli: Arc::new(GitCli::find(&env).unwrap()),
        };
        let (_, watched) = repos.resolve(worktree.to_str().unwrap()).unwrap();
        let states = HashMap::from([(worktree.clone(), watched)]);
        let touched = async |paths: &[&str]| {
            let paths: Vec<PathBuf> = paths.iter().map(|path| worktree.join(path)).collect();
            repos.touched(&states, &paths).await
        };

        assert_eq!(
            touched(&["dist/app.js", "target/debug/x"]).await,
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            touched(&["dist/app.js", "target/tracked.txt"]).await,
            [worktree.as_path()]
        );
    }
}
