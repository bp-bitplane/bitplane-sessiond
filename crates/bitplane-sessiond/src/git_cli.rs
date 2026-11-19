//! Running the git CLI (ADR 0032), the one way the daemon reads git.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::env::EnvMap;

pub struct GitCli {
    program: PathBuf,
    env: EnvMap,
}

impl GitCli {
    /// `None` when git isn't on `env`'s `PATH`.
    pub fn find(env: &EnvMap) -> Option<GitCli> {
        let path = env.get("PATH").map(String::as_str).unwrap_or_default();
        let program = std::env::split_paths(OsStr::new(path))
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("git"))
            .find(|candidate| {
                std::fs::metadata(candidate)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })?;
        Some(GitCli {
            program,
            env: no_prompts(env),
        })
    }

    /// Only the captured environment, no stdin, output piped, killed when
    /// dropped so an abandoned read doesn't linger.
    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .current_dir(dir)
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Stdout of a run that exits 0.
    pub async fn run(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
        let output = self
            .command(dir, args)
            .output()
            .await
            .map_err(|error| format!("couldn't run git: {error}"))?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(failure(&output))
        }
    }

    /// Which of `paths`, relative to the worktree `repo`, its ignore rules
    /// match; tracked files never do. Any failure leaves everything unignored.
    pub async fn ignored(&self, repo: &Path, paths: &[PathBuf]) -> BTreeSet<PathBuf> {
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path.to_string_lossy().as_bytes());
            input.push(0);
        }
        if input.is_empty() {
            return BTreeSet::new();
        }
        let args = [
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "-z",
            "--stdin",
        ];
        let Ok(mut child) = self
            .command(repo, &args)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return BTreeSet::new();
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&input).await;
        }
        let Ok(output) = child.wait_with_output().await else {
            return BTreeSet::new();
        };
        // 1 means nothing matched; 128 means `repo` isn't usable as a repo.
        if !output.status.success() {
            return BTreeSet::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect()
    }
}

/// Git's own stderr, or the exit status when it said nothing.
fn failure(output: &Output) -> String {
    match String::from_utf8_lossy(&output.stderr).trim() {
        "" => format!("git exited with {}", output.status),
        message => message.to_string(),
    }
}

pub(crate) fn no_prompts(env: &EnvMap) -> EnvMap {
    let mut env = env.clone();
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    let ssh = match env.get("GIT_SSH_COMMAND").filter(|s| !s.trim().is_empty()) {
        Some(theirs) => format!("{theirs} -o BatchMode=yes"),
        None => "ssh -o BatchMode=yes".into(),
    };
    env.insert("GIT_SSH_COMMAND".into(), ssh);
    env
}
