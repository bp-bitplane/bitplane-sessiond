//! A versioned list in the state dir, `{ "version": N, "<key>": [...] }`,
//! shared by the files that survive a restart.

use std::io::Write;
use std::marker::PhantomData;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub enum Read<T> {
    Found(Vec<T>),
    Missing,
    Newer(u32),
    Invalid(String),
}

pub struct StateFile<T> {
    key: &'static str,
    version: u32,
    items: PhantomData<fn() -> T>,
}

impl<T: Serialize + DeserializeOwned> StateFile<T> {
    pub const fn new(key: &'static str, version: u32) -> Self {
        Self {
            key,
            version,
            items: PhantomData,
        }
    }

    pub fn read(&self, path: &Path) -> Read<T> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Read::Missing,
            Err(error) => return Read::Invalid(error.to_string()),
        };
        let mut file = match serde_json::from_slice::<Map<String, Value>>(&bytes) {
            Ok(file) => file,
            Err(error) => return Read::Invalid(error.to_string()),
        };
        match file.get("version").map(u32::deserialize) {
            Some(Ok(version)) if version > self.version => return Read::Newer(version),
            Some(Ok(_)) => {}
            Some(Err(error)) => return Read::Invalid(error.to_string()),
            None => return Read::Invalid("missing field `version`".into()),
        }
        match file.remove(self.key).map(serde_json::from_value) {
            Some(Ok(items)) => Read::Found(items),
            Some(Err(error)) => Read::Invalid(error.to_string()),
            None => Read::Found(Vec::new()),
        }
    }

    /// tmp + fsync + rename, so a crash leaves the old file or the new one.
    pub fn write(&self, path: &Path, items: &[T]) -> std::io::Result<()> {
        let mut file = Map::new();
        file.insert("version".into(), self.version.into());
        file.insert(
            self.key.into(),
            serde_json::to_value(items).expect("state serializes"),
        );
        let bytes = serde_json::to_vec_pretty(&file).expect("state serializes");
        let tmp = path.with_extension("json.tmp");
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        out.write_all(&bytes)?;
        out.sync_all()?;
        std::fs::rename(&tmp, path)
    }
}
