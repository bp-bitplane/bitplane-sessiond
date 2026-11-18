//! The `fs` module: listing, reading and watching any path the daemon's OS
//! account can read (ADR 0032). Watches are non-recursive: a path is one
//! folder.

mod list;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bitplane_protocol::fs::{
    Blob, FsChanged, FsListResult, FsPathParams, FsReadParams, READ_LIMIT,
};
use bitplane_protocol::{ErrorCode, RpcError, method};
use serde_json::{Value, json};

use crate::env::EnvMap;
use crate::git_cli::GitCli;
use crate::module::{Availability, BoxFuture, Call, Module, ModuleContext, absolute, params};
use crate::watch::{Identity, RecursiveMode, Subscriber, Target, Targets, Watches};

const NAMESPACE: &str = "fs";

#[derive(Default)]
pub struct Fs {
    watches: Watches,
    git: OnceLock<Option<GitCli>>,
}

/// Watched folders, each non-recursively.
struct Folders;

impl Fs {
    pub fn module() -> Arc<dyn Module> {
        Arc::new(Self::default())
    }

    fn git(&self) -> Option<&GitCli> {
        self.git.get().and_then(Option::as_ref)
    }

    async fn list(&self, params: FsPathParams) -> Result<Value, RpcError> {
        let path = absolute(&params.path)?;
        let entries = list::list(&path, self.git())
            .await
            .ok_or_else(|| not_found(&params.path))?;
        Ok(json!(FsListResult { entries }))
    }

    async fn read(&self, params: FsReadParams) -> Result<Value, RpcError> {
        let path = absolute(&params.path)?;
        let limit = params.max_bytes.unwrap_or(READ_LIMIT).min(READ_LIMIT);
        let blob = tokio::task::spawn_blocking(move || read_blob(&path, limit))
            .await
            .map_err(|error| RpcError::new(RpcError::INTERNAL_ERROR, error.to_string()))?
            .ok_or_else(|| not_found(&params.path))?;
        Ok(json!(blob))
    }
}

impl Module for Fs {
    fn namespace(&self) -> &'static str {
        NAMESPACE
    }

    fn probe(&self, env: &EnvMap) -> Availability {
        let _ = self.git.set(GitCli::find(env));
        self.watches.probe()
    }

    fn start(&self, _context: ModuleContext) {
        self.watches.start(Folders);
    }

    fn handle(&self, call: Call) -> BoxFuture<'_, Result<Value, RpcError>> {
        Box::pin(async move {
            match call.method.as_str() {
                method::FS_LIST => self.list(params(call.params.clone())?).await,
                method::FS_READ => self.read(params(call.params.clone())?).await,
                method::FS_WATCH => {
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

impl Targets for Folders {
    type State = Identity;
    const CHANGED: &'static str = method::FS_CHANGED;

    fn resolve(&self, path: &str) -> Option<(Target, Identity)> {
        let key = Path::new(path)
            .canonicalize()
            .ok()
            .filter(|key| key.is_dir())?;
        let identity = Identity::of(&key)?;
        let target = Target {
            watch: vec![(key.clone(), RecursiveMode::NonRecursive)],
            key,
        };
        Some((target, identity))
    }

    fn is_gone(&self, key: &Path, identity: &Identity) -> bool {
        !key.is_dir() || Identity::of(key) != Some(*identity)
    }

    fn gone(&self, path: String) -> Value {
        json!(FsChanged { path, gone: true })
    }

    fn touched<'a>(
        &'a self,
        states: &'a HashMap<PathBuf, Identity>,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, Vec<PathBuf>> {
        let touched = states
            .keys()
            .filter(|key| {
                paths
                    .iter()
                    .any(|path| path == *key || path.parent() == Some(key.as_path()))
            })
            .cloned()
            .collect();
        Box::pin(std::future::ready(touched))
    }

    fn send<'a>(
        &'a self,
        _states: &'a mut HashMap<PathBuf, Identity>,
        targets: Vec<(PathBuf, Vec<Subscriber>)>,
        _initial: bool,
    ) -> BoxFuture<'a, ()> {
        for subscriber in targets.into_iter().flat_map(|(_, subscribers)| subscribers) {
            let path = subscriber.path.clone();
            subscriber.send(method::FS_CHANGED, FsChanged { path, gone: false });
        }
        Box::pin(std::future::ready(()))
    }
}

fn read_blob(path: &Path, limit: u64) -> Option<Blob> {
    let meta = std::fs::metadata(path).ok().filter(|meta| meta.is_file())?;
    let size = meta.len();
    if size > limit {
        return Some(Blob { size, data: None });
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Blob {
        size: bytes.len() as u64,
        data: Some(STANDARD.encode(bytes)),
    })
}

fn not_found(path: &str) -> RpcError {
    RpcError::protocol(
        ErrorCode::NotFound,
        format!("{path} does not exist"),
        Some(json!({ "path": path })),
    )
}
