use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};

const RETRY: Duration = Duration::from_millis(20);

/// The instance's claim (ADR 0022): held for the daemon's lifetime and
/// released by the kernel when the process dies. The file is never deleted,
/// since unlinking it would let a second starter lock a fresh inode.
pub struct Pidfile {
    _file: File,
}

#[derive(Debug)]
pub enum PidfileError {
    /// Another instance of this version holds the lock.
    Held,
    Io(io::Error),
}

impl Pidfile {
    /// [`Pidfile::acquire`], retried while another instance holds the lock,
    /// for up to `wait`: an instance that was just shut down still releases it.
    pub async fn acquire_within(path: &Path, wait: Duration) -> Result<Self, PidfileError> {
        let deadline = Instant::now() + wait;
        loop {
            match Self::acquire(path) {
                Err(PidfileError::Held) if Instant::now() < deadline => {
                    tokio::time::sleep(RETRY).await;
                }
                result => return result,
            }
        }
    }

    pub fn acquire(path: &Path) -> Result<Self, PidfileError> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(PidfileError::Io)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => return Err(PidfileError::Held),
            Err(errno) => return Err(PidfileError::Io(errno.into())),
        }
        file.set_len(0).map_err(PidfileError::Io)?;
        writeln!(file, "{}", std::process::id()).map_err(PidfileError::Io)?;
        Ok(Self { _file: file })
    }
}

/// Holds another instance's lock without claiming its pidfile, so that
/// instance cannot start meanwhile. `None` while it runs.
pub fn try_lock(path: &Path) -> io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// Whether an instance holds the lock on `path`; a missing pidfile is free.
/// Never creates the file.
pub fn is_held(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    matches!(
        flock(&file, FlockOperation::NonBlockingLockShared),
        Err(rustix::io::Errno::WOULDBLOCK)
    )
}

/// The pid an instance wrote into its pidfile.
pub fn read_pid(path: &Path) -> Option<rustix::process::Pid> {
    let text = std::fs::read_to_string(path).ok()?;
    rustix::process::Pid::from_raw(text.trim().parse().ok()?)
}

impl std::fmt::Display for PidfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PidfileError::Held => write!(f, "another daemon instance of this version is running"),
            PidfileError::Io(error) => write!(f, "pidfile: {error}"),
        }
    }
}

impl std::error::Error for PidfileError {}
