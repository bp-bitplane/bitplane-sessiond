//! `shutdown` and `restart [--update]`, an update handing the old version
//! over (ADR 0035): for daemons run by hand; the gateway restarts its local
//! instances itself.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use bitplane_protocol::hello::DaemonShutdownParams;
use bitplane_protocol::method;

use crate::autostart::{self, Launch, START_TIMEOUT};
use crate::client::Client;
use crate::paths::{Dirs, Layout, VersionKey};
use crate::{DAEMON_NAME, DAEMON_VERSION, pidfile, stdio};

/// How long a daemon may take to save its sessions and free its lock.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum LifecycleError {
    /// No daemon of the version runs; `shutdown` exits with
    /// [`stdio::NO_DAEMON_EXIT`].
    NotRunning {
        version: String,
    },
    Stop {
        version: String,
        message: String,
    },
    Start(autostart::StartError),
    /// The running version's own `restart` failed.
    Delegate {
        binary: PathBuf,
        message: String,
    },
}

/// Stops `dirs`' daemon, saving its sessions for the next instance when
/// `restore` is set, and waits until its lock is free.
pub async fn shutdown(dirs: &Dirs, restore: bool) -> Result<(), LifecycleError> {
    let version = dirs.version();
    let stopping = pidfile::read_pid(&dirs.pidfile());
    let stop_failed = |message: String| LifecycleError::Stop {
        version: version.clone(),
        message,
    };
    let Ok(client) = Client::connect(&dirs.socket()).await else {
        if pidfile::is_held(&dirs.pidfile()) {
            return Err(stop_failed(
                "it holds its lock but does not answer on its socket".into(),
            ));
        }
        return Err(LifecycleError::NotRunning { version });
    };
    let params = serde_json::to_value(DaemonShutdownParams { restore }).expect("serializes");
    let asked = async {
        client
            .hello("bitplane-sessiond shutdown")
            .await
            .map_err(|error| format!("{error:?}"))?;
        client
            .call(method::DAEMON_SHUTDOWN, Some(params))
            .await
            .map_err(|error| format!("{error:?}"))
    };
    tokio::time::timeout(STOP_TIMEOUT, asked)
        .await
        .map_err(|_| stop_failed("no reply to daemon.shutdown".into()))?
        .map_err(stop_failed)?;
    wait_for_exit(dirs, stopping)
        .await
        .map_err(|()| stop_failed("it did not exit".into()))
}

/// Restarts the instance's newest running version and returns the version
/// line of the daemon now running. A restart keeps that version; `update`
/// starts this one instead, but only over an older one, so nothing
/// downgrades. With none running, this version starts.
pub async fn restart(
    layout: &Layout,
    dirs: &Dirs,
    exe: &Path,
    instance: &str,
    update: bool,
) -> Result<String, LifecycleError> {
    if let Ok(running) = stdio::running(dirs).await {
        let version = running.version();
        if version == DAEMON_VERSION {
            shutdown(&running, true).await?;
        } else if update && VersionKey::parse(&version) < VersionKey::parse(DAEMON_VERSION) {
            hand_over(layout, dirs, instance).await?;
        } else {
            return delegate(&installed(layout, &version), instance).await;
        }
    }
    start(dirs, exe, instance).await?;
    Ok(crate::version_line())
}

/// Stops every older running version of the instance with restore, so this
/// version, started next, adopts their sessions (ADR 0035). Each stops
/// through its own installed binary when there is one.
async fn hand_over(layout: &Layout, dirs: &Dirs, instance: &str) -> Result<(), LifecycleError> {
    let own = VersionKey::parse(DAEMON_VERSION);
    for sibling in dirs.sibling_versions() {
        if !pidfile::is_held(&sibling.pidfile()) || VersionKey::parse(&sibling.version()) >= own {
            continue;
        }
        let version = sibling.version();
        let binary = installed(layout, &version);
        tracing::info!(%version, "handing over");
        if binary.exists() {
            run_shutdown(&binary, instance)
                .await
                .map_err(|message| LifecycleError::Stop { version, message })?;
        } else {
            shutdown(&sibling, true).await?;
        }
    }
    Ok(())
}

fn installed(layout: &Layout, version: &str) -> PathBuf {
    layout.install_dir().join(version).join(DAEMON_NAME)
}

/// Runs this version's `serve` detached and waits until it answers.
async fn start(dirs: &Dirs, exe: &Path, instance: &str) -> Result<(), LifecycleError> {
    autostart::spawn_detached(dirs, exe, Launch::Instance(instance))
        .map_err(|error| LifecycleError::Start(autostart::StartError::Spawn(error)))?;
    let deadline = Instant::now() + START_TIMEOUT;
    while Client::connect(&dirs.socket()).await.is_err() {
        if Instant::now() >= deadline {
            return Err(LifecycleError::Start(autostart::StartError::Timeout {
                log: dirs.log(),
            }));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// The running version's own `restart`, which keeps it; its version line
/// is passed on.
async fn delegate(binary: &Path, instance: &str) -> Result<String, LifecycleError> {
    let failed = |message: String| LifecycleError::Delegate {
        binary: binary.to_path_buf(),
        message,
    };
    let output = tokio::process::Command::new(binary)
        .args(["--instance", instance, "restart"])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .await
        .map_err(|error| failed(error.to_string()))?;
    if !output.status.success() {
        return Err(failed(output.status.to_string()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn run_shutdown(binary: &Path, instance: &str) -> Result<(), String> {
    let status = tokio::process::Command::new(binary)
        .args(["--instance", instance, "shutdown", "--restore"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(STOP_TIMEOUT, status).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{} shutdown: {status}", binary.display())),
        Ok(Err(error)) => Err(format!("{}: {error}", binary.display())),
        Err(_) => Err(format!("{} shutdown timed out", binary.display())),
    }
}

/// Until the lock is free, or held by another pid: a starter racing the
/// exit may already run the next instance.
async fn wait_for_exit(dirs: &Dirs, stopping: Option<rustix::process::Pid>) -> Result<(), ()> {
    let deadline = Instant::now() + STOP_TIMEOUT;
    let pidfile = dirs.pidfile();
    while pidfile::is_held(&pidfile) && pidfile::read_pid(&pidfile) == stopping {
        if Instant::now() >= deadline {
            return Err(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LifecycleError::NotRunning { version } => {
                write!(f, "no daemon of version {version} is running")
            }
            LifecycleError::Stop { version, message } => {
                write!(f, "could not stop version {version}: {message}")
            }
            LifecycleError::Start(error) => write!(f, "{error}"),
            LifecycleError::Delegate { binary, message } => {
                write!(f, "{} restart failed: {message}", binary.display())
            }
        }
    }
}

impl std::error::Error for LifecycleError {}
