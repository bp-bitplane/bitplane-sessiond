//! `stdio`: one daemon connection on stdin/stdout, for the gateway (gateway
//! ADR 0039). It bridges to the newest running instance that accepts a
//! `hello` with this binary's protocol range.

use std::path::Path;
use std::time::{Duration, Instant};

use bitplane_protocol::{
    ClientInfo, Frame, HelloParams, Id, MIN_PROTOCOL_VERSION, Message, PROTOCOL_VERSION, Request,
    decode_envelope, method, rpc::Outcome,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::autostart::{self, START_TIMEOUT};
use crate::paths::{Dirs, VersionKey};
use crate::pidfile;

/// `stdio --no-start` found no instance that accepts its `hello`.
pub const NO_DAEMON_EXIT: u8 = 3;

/// How long a candidate instance may take to answer the probing `hello`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum StdioError {
    /// `found` lists the versions of the running instances.
    NoDaemon {
        found: Vec<String>,
    },
    Start(autostart::StartError),
    Io(std::io::Error),
}

/// A connection to the instance to bridge to, starting this version's
/// daemon with `setsid` when none accepts and `start` is set.
pub async fn connect(
    dirs: &Dirs,
    exe: &Path,
    instance: &str,
    start: bool,
) -> Result<UnixStream, StdioError> {
    match running(dirs).await {
        Ok(running) => {
            tracing::info!(version = %running.version(), "bridging");
            if let Ok(stream) = UnixStream::connect(running.socket()).await {
                return Ok(stream);
            }
        }
        Err(error) if !start => return Err(error),
        Err(_) => {}
    }
    if pidfile::is_held(&dirs.pidfile()) && !dirs.socket().exists() {
        tracing::info!("this version is starting; waiting for its socket");
    } else {
        autostart::spawn_detached(dirs, exe, autostart::Launch::Instance(instance))
            .map_err(|error| StdioError::Start(autostart::StartError::Spawn(error)))?;
    }
    wait_for_socket(dirs).await
}

/// Copies stdin to the daemon and the daemon to stdout until either ends.
pub async fn bridge(
    stream: UnixStream,
    stdin: impl AsyncRead + Unpin,
    stdout: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let (from_daemon, to_daemon) = stream.into_split();
    tokio::select! {
        result = pump(stdin, to_daemon) => result,
        result = pump(from_daemon, stdout) => result,
    }
}

/// The newest running version of the instance that accepts this binary's
/// `hello`.
pub async fn running(dirs: &Dirs) -> Result<Dirs, StdioError> {
    let running = running_versions(dirs);
    for candidate in &running {
        if accepts(candidate).await {
            return Ok(candidate.clone());
        }
    }
    Err(StdioError::NoDaemon {
        found: running.iter().map(Dirs::version).collect(),
    })
}

/// The instance's versions whose pidfile lock is held, newest first. This
/// version's socket counts too, so a socket-activated unit still starts.
/// The M1 sidecar is left out: the version started instead stops it and
/// adopts its sessions.
fn running_versions(dirs: &Dirs) -> Vec<Dirs> {
    let mut running: Vec<(VersionKey, Dirs)> = std::iter::once(dirs.clone())
        .chain(dirs.sibling_versions())
        .filter(|candidate| {
            pidfile::is_held(&candidate.pidfile())
                || (candidate.state == dirs.state && candidate.socket().exists())
        })
        .filter_map(|candidate| Some((VersionKey::parse(&candidate.version())?, candidate)))
        .collect();
    running.sort_by(|a, b| b.0.cmp(&a.0));
    running
        .into_iter()
        .map(|(_, candidate)| candidate)
        .collect()
}

/// Whether the instance answers a `hello` with this binary's range, on a
/// connection of its own that is closed right after.
async fn accepts(candidate: &Dirs) -> bool {
    let probe = async {
        let mut stream = UnixStream::connect(candidate.socket()).await.ok()?;
        let params = HelloParams {
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            client: ClientInfo {
                name: "bitplane-sessiond stdio".into(),
                version: crate::DAEMON_VERSION.into(),
            },
        };
        let request = Request::new(
            Id::Number(1),
            method::HELLO,
            Some(serde_json::to_value(params).ok()?),
        );
        let frame = Frame::Json(serde_json::to_vec(&request).ok()?);
        stream.write_all(&frame.encode_envelope()).await.ok()?;
        let mut buf = Vec::new();
        loop {
            if let Ok(Some((Frame::Json(bytes), _))) = decode_envelope(&buf) {
                return match serde_json::from_slice(&bytes).ok()? {
                    Message::Response(response) => {
                        Some(matches!(response.outcome, Outcome::Result(_)))
                    }
                    _ => Some(false),
                };
            }
            if stream.read_buf(&mut buf).await.ok()? == 0 {
                return None;
            }
        }
    };
    let accepted = tokio::time::timeout(PROBE_TIMEOUT, probe)
        .await
        .ok()
        .flatten()
        .unwrap_or(false);
    if !accepted {
        tracing::info!(version = %candidate.version(), "instance did not accept hello");
    }
    accepted
}

async fn wait_for_socket(dirs: &Dirs) -> Result<UnixStream, StdioError> {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut delay = Duration::from_millis(10);
    loop {
        if let Ok(stream) = UnixStream::connect(dirs.socket()).await {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err(StdioError::Start(autostart::StartError::Timeout {
                log: dirs.log(),
            }));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(200));
    }
}

/// Flushes after every read: the peer waits on each frame.
async fn pump(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        let read = from.read(&mut buf).await?;
        if read == 0 {
            return Ok(());
        }
        to.write_all(&buf[..read]).await?;
        to.flush().await?;
    }
}

impl std::fmt::Display for StdioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StdioError::NoDaemon { found } if found.is_empty() => {
                write!(f, "no compatible daemon running (found: none)")
            }
            StdioError::NoDaemon { found } => write!(
                f,
                "no compatible daemon running (found: {})",
                found.join(", ")
            ),
            StdioError::Start(error) => write!(f, "{error}"),
            StdioError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StdioError {}
