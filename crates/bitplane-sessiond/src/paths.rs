use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The instance every subcommand works on without `--instance`.
pub const DEFAULT_INSTANCE: &str = "local";

/// Where bitplane keeps everything it owns: `home` is `BITPLANE_HOME_DIR`,
/// `runtime_base` holds sockets and pidfiles.
#[derive(Debug, Clone)]
pub struct Layout {
    pub home: PathBuf,
    pub runtime_base: PathBuf,
}

/// One daemon instance's directories (ADR 0020): `runtime` holds its socket
/// and pidfile, `state` what it persists. One pair per (instance, version).
#[derive(Debug, Clone)]
pub struct Dirs {
    pub runtime: PathBuf,
    pub state: PathBuf,
    /// The M1 cc sidecar's dirs, whose sessions only `local` adopts.
    pub m1: Option<Box<Dirs>>,
}

impl Layout {
    /// The layout every client and daemon on this account agrees on.
    pub fn host() -> Result<Self, String> {
        Self::from_env(&|name| std::env::var(name).ok())
    }

    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        Ok(Self {
            home: home_dir(env),
            runtime_base: runtime_base(env).ok_or("neither XDG_RUNTIME_DIR nor TMPDIR is set")?,
        })
    }

    /// Where gateway-run daemons are installed, one dir per version.
    pub fn install_dir(&self) -> PathBuf {
        self.home.join(".bitplane").join("bin")
    }

    /// The instance's settings file and its versions' state dirs.
    pub fn instance_dir(&self, instance: &str) -> PathBuf {
        self.home.join(".bitplane").join("sessiond").join(instance)
    }

    pub fn settings(&self, instance: &str) -> PathBuf {
        self.instance_dir(instance).join("settings.toml")
    }

    /// The runtime dir is named by a hash so the socket path fits the
    /// 104-byte `sun_path` whatever the home and instance.
    pub fn dirs(&self, instance: &str, version: &str) -> Dirs {
        let mut hash = Sha256::new();
        hash.update(self.home.as_os_str().as_encoded_bytes());
        hash.update(instance.as_bytes());
        let key: String = hash.finalize()[..5]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Dirs {
            runtime: self
                .runtime_base
                .join("bitplane")
                .join("sessiond")
                .join(format!("{key}-{version}")),
            state: self.instance_dir(instance).join(version),
            m1: None,
        }
    }
}

impl Dirs {
    /// The version these dirs belong to: their last path component.
    pub fn version(&self) -> String {
        self.state
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("sessiond.sock")
    }

    pub fn pidfile(&self) -> PathBuf {
        self.runtime.join("sessiond.pid")
    }

    /// Where an auto-started daemon's stdout and stderr go. Under `state`,
    /// so it outlives a reboot that clears the runtime dir.
    pub fn log(&self) -> PathBuf {
        self.state.join("sessiond.log")
    }

    /// The instance's other versions that have state, oldest first.
    pub fn sibling_versions(&self) -> Vec<Self> {
        let (Some(state_base), Some(own)) = (self.state.parent(), self.state.file_name()) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(state_base) else {
            return Vec::new();
        };
        let mut versions: Vec<(VersionKey, String)> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.as_str() != own)
            .filter_map(|name| Some((VersionKey::parse(&name)?, name)))
            .collect();
        versions.sort();
        versions
            .into_iter()
            .map(|(_, version)| self.sibling(&version))
            .collect()
    }

    /// Every dir whose sessions and jobs this instance adopts, oldest first:
    /// the M1 sidecar's, then the instance's other versions.
    pub fn other_versions(&self) -> Vec<Self> {
        self.m1
            .iter()
            .map(|m1| (**m1).clone())
            .filter(|m1| m1.state.is_dir())
            .chain(self.sibling_versions())
            .collect()
    }

    fn sibling(&self, version: &str) -> Self {
        let name = self
            .runtime
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split_once('-'))
            .map_or_else(
                || version.to_string(),
                |(key, _)| format!("{key}-{version}"),
            );
        Self {
            runtime: self.runtime.with_file_name(name),
            state: self.state.with_file_name(version),
            m1: None,
        }
    }
}

/// `BITPLANE_HOME_DIR` when absolute, else `$HOME`, else the account
/// database's home.
pub fn home_dir(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    env("BITPLANE_HOME_DIR")
        .filter(|dir| Path::new(dir).is_absolute())
        .or_else(|| env("HOME").filter(|home| !home.is_empty()))
        .map_or_else(crate::env::home_from_passwd, PathBuf::from)
}

/// The M1 cc sidecar's dirs at their XDG paths, keyed by protocol version 1.
pub fn m1_dirs(env: &dyn Fn(&str) -> Option<String>) -> Option<Dirs> {
    let nonempty = |name| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let state = nonempty("XDG_STATE_HOME")
        .or_else(|| nonempty("HOME").map(|home| home.join(".local/state")))?;
    let relative = Path::new("bitplane").join("sessiond").join("1");
    Some(Dirs {
        runtime: runtime_base(env)?.join(&relative),
        state: state.join(relative),
        m1: None,
    })
}

/// Instance names follow host ids: `[a-z0-9][a-z0-9._-]*`, at most 64.
pub fn validate_instance(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        && name.len() <= 64;
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid instance name {name:?}: use [a-z0-9][a-z0-9._-]*, at most 64 characters"
        ))
    }
}

/// Orders release version dir names numerically.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VersionKey(Vec<u64>);

impl VersionKey {
    pub fn parse(name: &str) -> Option<Self> {
        let core = name.split(['-', '+']).next()?;
        let parts: Option<Vec<u64>> = core.split('.').map(|part| part.parse().ok()).collect();
        parts.filter(|parts| parts.len() > 1).map(VersionKey)
    }
}

/// `$XDG_RUNTIME_DIR`, else `$TMPDIR` (macOS), else the dir launchd would
/// name.
fn runtime_base(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let nonempty = |name| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    nonempty("XDG_RUNTIME_DIR")
        .or_else(|| nonempty("TMPDIR"))
        .or_else(darwin_user_temp_dir)
}

/// launchd agents start without `TMPDIR`; this is the dir it would name.
#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 1024];
    // SAFETY: confstr writes at most `buf.len()` bytes, NUL included.
    let len = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    (len > 1 && len <= buf.len())
        .then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len - 1])))
}

#[cfg(not(target_os = "macos"))]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(home: &str) -> Layout {
        Layout {
            home: home.into(),
            runtime_base: "/run".into(),
        }
    }

    #[test]
    fn everything_but_the_runtime_dir_is_under_the_home_dir() {
        let layout = layout("/h");
        let dirs = layout.dirs("work", "0.2.0");
        assert_eq!(dirs.state, Path::new("/h/.bitplane/sessiond/work/0.2.0"));
        assert_eq!(
            layout.settings("work"),
            Path::new("/h/.bitplane/sessiond/work/settings.toml")
        );
        assert_eq!(layout.install_dir(), Path::new("/h/.bitplane/bin"));
        let name = dirs.runtime.file_name().unwrap().to_str().unwrap();
        assert!(dirs.runtime.starts_with("/run/bitplane/sessiond"));
        assert_eq!(name.len(), "0123456789-0.2.0".len());
        assert!(name.ends_with("-0.2.0"));
    }

    #[test]
    fn the_runtime_dir_differs_per_home_and_instance_but_not_per_version_key() {
        let a = layout("/h").dirs("local", "0.2.0").runtime;
        let b = layout("/h").dirs("work", "0.2.0").runtime;
        let c = layout("/other").dirs("local", "0.2.0").runtime;
        assert_ne!(a, b);
        assert_ne!(a, c);
        let older = layout("/h").dirs("local", "0.1.0");
        assert_eq!(
            layout("/h").dirs("local", "0.2.0").sibling("0.1.0").runtime,
            older.runtime
        );
    }

    #[test]
    fn bitplane_home_dir_must_be_absolute_to_win_over_home() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert_eq!(
            home_dir(&env(&[("BITPLANE_HOME_DIR", "/scoped"), ("HOME", "/h")])),
            Path::new("/scoped")
        );
        assert_eq!(
            home_dir(&env(&[("BITPLANE_HOME_DIR", "rel"), ("HOME", "/h")])),
            Path::new("/h")
        );
    }

    #[test]
    fn instance_names_follow_host_ids() {
        assert!(validate_instance("local").is_ok());
        assert!(validate_instance("work-2.a_b").is_ok());
        assert!(validate_instance("").is_err());
        assert!(validate_instance("Work").is_err());
        assert!(validate_instance("../x").is_err());
        assert!(validate_instance(&"a".repeat(65)).is_err());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod darwin_tests {
    #[test]
    fn launchd_agents_find_the_same_temp_dir_as_a_login_session() {
        let dir = super::darwin_user_temp_dir().unwrap();
        assert!(dir.is_dir());
        if let Some(tmpdir) = std::env::var_os("TMPDIR") {
            assert_eq!(
                dir.canonicalize().unwrap(),
                std::path::Path::new(&tmpdir).canonicalize().unwrap()
            );
        }
    }
}
