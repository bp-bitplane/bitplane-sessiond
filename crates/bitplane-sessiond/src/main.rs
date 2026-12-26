use std::io::IsTerminal;
use std::os::fd::{AsFd, FromRawFd};
use std::path::PathBuf;
use std::process::ExitCode;

use bitplane_sessiond::adjutant::{self, Adjutant};
use bitplane_sessiond::agent::{Agents, hook};
use bitplane_sessiond::autostart::{Launch, connect_or_start};
use bitplane_sessiond::client::Client;
use bitplane_sessiond::fs::Fs;
use bitplane_sessiond::git::Git;
use bitplane_sessiond::lifecycle::{self, LifecycleError};
use bitplane_sessiond::paths::{DEFAULT_INSTANCE, Dirs, Layout, m1_dirs, validate_instance};
use bitplane_sessiond::pidfile::is_held;
use bitplane_sessiond::plane::Plane;
use bitplane_sessiond::server::{Config, OWNED_EXIT, ServeError, running_sibling, serve};
use bitplane_sessiond::session::Sessions;
use bitplane_sessiond::{DAEMON_NAME, DAEMON_VERSION, dev, status, stdio};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = DAEMON_NAME, version)]
struct Cli {
    /// The instance to work on; each has its own sessions, jobs and settings.
    #[arg(long, global = true, default_value = DEFAULT_INSTANCE, value_parser = instance_name)]
    instance: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon.
    Serve {
        /// Overrides the socket and pidfile directory.
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        /// Overrides the state directory.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Shut down with restore once this inherited fd reaches EOF.
        #[arg(long)]
        lifeline_fd: Option<i32>,
        /// Write one byte to this inherited fd once the socket is bound.
        #[arg(long)]
        ready_fd: Option<i32>,
        /// Exit with code 4 at once instead of starting or handing over when
        /// any version of this instance is already running.
        #[arg(long)]
        exclusive: bool,
    },
    /// Forward a hook payload on stdin to the daemon; run by the agent hooks.
    Hook,
    /// Bridge stdin/stdout to the newest running daemon that accepts this
    /// version's protocol range, starting this version when none does.
    Stdio {
        /// Exit with code 3 instead of starting a daemon.
        #[arg(long)]
        no_start: bool,
    },
    /// Print this binary's name, version and protocol range as one JSON line.
    Version,
    /// Print the running daemon's session and busy agent counts as one JSON
    /// line; exits with code 3 when none is running.
    Status,
    /// Restart the instance's running version, which restores its sessions,
    /// and print the version line of the daemon now running. For daemons run
    /// by hand; the gateway restarts its local instances itself.
    Restart {
        /// Start this version instead, over an older one only; the new
        /// instance hands the old one over and adopts its sessions.
        #[arg(long)]
        update: bool,
    },
    /// Stop this version's daemon of the instance and print this binary's
    /// version line; exits with code 3 when none is running.
    Shutdown {
        /// Save the sessions for the next instance to restore.
        #[arg(long)]
        restore: bool,
    },
    /// Talk to a running daemon by hand.
    Dev {
        /// Connects to this socket instead, and never starts a daemon.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Fails instead of starting a daemon when none is running.
        #[arg(long)]
        no_start: bool,
        #[command(subcommand)]
        command: DevCommand,
    },
}

#[derive(Subcommand)]
enum DevCommand {
    /// Print the daemon's hello reply.
    Hello,
    /// Call one method and print its result.
    Call {
        method: String,
        params: Option<String>,
    },
    /// Print every event as a JSON line.
    Events,
    /// Attach this terminal to a session; Ctrl-] detaches.
    Attach { session: String },
}

fn main() -> ExitCode {
    let Cli { instance, command } = Cli::parse();
    match command {
        Command::Hook => {
            hook::forward();
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("{}", bitplane_sessiond::version_line());
            ExitCode::SUCCESS
        }
        Command::Status => no_daemon_exit(|| async {
            let line = status::query(&dirs(&instance)?).await?;
            println!("{}", serde_json::to_string(&line)?);
            Ok(())
        }),
        Command::Restart { update } => run(async {
            let layout = Layout::host()?;
            let line = lifecycle::restart(
                &layout,
                &dirs(&instance)?,
                &std::env::current_exe()?,
                &instance,
                update,
            )
            .await?;
            println!("{line}");
            Ok(())
        }),
        Command::Shutdown { restore } => no_daemon_exit(|| async {
            lifecycle::shutdown(&dirs(&instance)?, restore).await?;
            println!("{}", bitplane_sessiond::version_line());
            Ok(())
        }),
        Command::Stdio { no_start } => no_daemon_exit(|| async {
            let stream = stdio::connect(
                &dirs(&instance)?,
                &std::env::current_exe()?,
                &instance,
                !no_start,
            )
            .await?;
            Ok(stdio::bridge(stream, tokio::io::stdin(), tokio::io::stdout()).await?)
        }),
        Command::Serve {
            runtime_dir,
            state_dir,
            lifeline_fd,
            ready_fd,
            exclusive,
        } => {
            let mut owned = None;
            let code = run(async {
                let result = serve_daemon(
                    instance,
                    runtime_dir,
                    state_dir,
                    lifeline_fd,
                    ready_fd,
                    exclusive,
                )
                .await;
                if let Err(error) = &result
                    && let Some(Owned(version)) = error.downcast_ref::<Owned>()
                {
                    owned = Some(version.clone());
                }
                result
            });
            match owned {
                Some(version) => {
                    println!("{}", serde_json::json!({ "owned": { "version": version } }));
                    ExitCode::from(OWNED_EXIT)
                }
                None => code,
            }
        }
        Command::Dev {
            socket,
            no_start,
            command,
        } => run(dev_command(instance, socket, no_start, command)),
    }
}

/// This version's dirs for `instance`, from the process env.
fn dirs(instance: &str) -> Result<Dirs, String> {
    let mut dirs = Layout::host()?.dirs(instance, DAEMON_VERSION);
    if instance == DEFAULT_INSTANCE {
        dirs.m1 = m1_dirs(&|name| std::env::var(name).ok()).map(Box::new);
    }
    Ok(dirs)
}

fn instance_name(name: &str) -> Result<String, String> {
    validate_instance(name).map(|()| name.to_string())
}

/// `run`, exiting with `stdio::NO_DAEMON_EXIT` when no daemon accepted.
fn no_daemon_exit<F: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>>(
    command: impl FnOnce() -> F,
) -> ExitCode {
    let mut no_daemon = false;
    let code = run(async {
        let result = command().await;
        no_daemon = result.as_ref().is_err_and(|error| {
            matches!(
                error.downcast_ref::<stdio::StdioError>(),
                Some(stdio::StdioError::NoDaemon { .. })
            ) || matches!(
                error.downcast_ref::<LifecycleError>(),
                Some(LifecycleError::NotRunning { .. })
            )
        });
        result
    });
    if no_daemon {
        ExitCode::from(stdio::NO_DAEMON_EXIT)
    } else {
        code
    }
}

/// Runs `command` on a tokio runtime with logging, as every subcommand but
/// the hook forwarder does.
fn run(
    command: impl std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
) -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result = runtime.block_on(command);
    // Stdin is read on a blocking thread that never returns on its own.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{DAEMON_NAME}: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn serve_daemon(
    instance: String,
    runtime_dir: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    lifeline_fd: Option<i32>,
    ready_fd: Option<i32>,
    exclusive: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let layout = Layout::host()?;
    let own = dirs(&instance)?;
    if exclusive {
        // No LOCK_WAIT: meanwhile the running daemon would answer the
        // gateway's readiness check as if it were this one.
        if is_held(&own.pidfile()) {
            return Err(Owned(DAEMON_VERSION.into()).into());
        }
        if let Some(version) = running_sibling(&own) {
            return Err(Owned(version).into());
        }
    }
    // Overridden dirs are a test's or a hand-run daemon's: never the M1
    // sidecar's successor.
    let overridden = runtime_dir.is_some() || state_dir.is_some();
    let dirs = Dirs {
        runtime: runtime_dir.unwrap_or(own.runtime),
        state: state_dir.unwrap_or(own.state),
        m1: own.m1.filter(|_| !overridden),
    };
    let lifeline = lifeline_fd.map(lifeline_eof);
    let on_ready = ready_fd.map(ready_signal);
    // Every version of the instance shares it, so it isn't in the state dir.
    let adjutant_dir = dirs.state.with_file_name(adjutant::DIR);
    let config = Config {
        dirs,
        listener: activated_listener(),
        peer_uid: rustix::process::getuid().as_raw(),
        modules: vec![
            Sessions::module(),
            Agents::claude(std::env::current_exe()?),
            Fs::module(),
            Git::module(),
            Plane::module(),
            Adjutant::module(adjutant_dir),
        ],
        env: None,
        settings: layout.settings(&instance),
        home: layout.home,
        on_ready,
    };
    let served = serve(config, async {
        match lifeline {
            Some(eof) => tokio::select! {
                () = shutdown_signal() => {}
                _ = eof => tracing::info!("lifeline closed; shutting down with restore"),
            },
            None => shutdown_signal().await,
        }
    })
    .await;
    match served {
        Err(ServeError::AlreadyRunning) if exclusive => Err(Owned(DAEMON_VERSION.into()).into()),
        served => Ok(served?),
    }
}

/// Another daemon of the instance runs, at this version.
#[derive(Debug)]
struct Owned(String);

impl std::fmt::Display for Owned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "version {} of this instance is already running", self.0)
    }
}

impl std::error::Error for Owned {}

/// Writes one byte to `fd` and closes it, telling the starter this daemon,
/// not another answering on the socket, is up.
fn ready_signal(fd: i32) -> Box<dyn FnOnce() + Send> {
    use std::io::Write;
    // SAFETY: the parent hands this fd over for exactly this use.
    let mut pipe = unsafe { std::fs::File::from_raw_fd(fd) };
    let _ = rustix::io::fcntl_setfd(&pipe, rustix::io::FdFlags::CLOEXEC);
    Box::new(move || {
        let _ = pipe.write_all(b"r");
    })
}

/// Resolves once `fd`, the read end of a pipe whose writer holds this
/// daemon's lifetime, reaches EOF or fails.
fn lifeline_eof(fd: i32) -> tokio::sync::oneshot::Receiver<()> {
    use std::io::Read;
    // SAFETY: the parent hands this fd over for exactly this use.
    let mut pipe = unsafe { std::fs::File::from_raw_fd(fd) };
    // Sessions must not inherit it.
    let _ = rustix::io::fcntl_setfd(&pipe, rustix::io::FdFlags::CLOEXEC);
    let (closed, eof) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        while matches!(pipe.read(&mut buf), Ok(read) if read > 0) {}
        let _ = closed.send(());
    });
    eof
}

async fn dev_command(
    instance: String,
    socket: Option<PathBuf>,
    no_start: bool,
    command: DevCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = match socket {
        Some(socket) => Client::connect(&socket).await?,
        None if no_start => Client::connect(&dirs(&instance)?.socket()).await?,
        None => {
            connect_or_start(
                &dirs(&instance)?,
                &std::env::current_exe()?,
                Launch::Instance(&instance),
            )
            .await?
        }
    };
    let hello = client.hello("bitplane-sessiond dev").await?;
    match command {
        DevCommand::Hello => println!("{}", serde_json::to_string_pretty(&hello)?),
        DevCommand::Call { method, params } => {
            let params = params.map(|text| serde_json::from_str(&text)).transpose()?;
            let result = client.call(&method, params).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        DevCommand::Events => dev::events(&mut client, tokio::io::stdout()).await?,
        DevCommand::Attach { session } => {
            let size = terminal_size().unwrap_or((80, 24));
            let _raw = RawMode::enter();
            dev::attach(
                &mut client,
                &session,
                size,
                window_changes()?,
                tokio::io::stdin(),
                tokio::io::stdout(),
            )
            .await?;
        }
    }
    Ok(())
}

/// Socket activation: systemd passes fd 3 with `LISTEN_PID` set to us.
fn activated_listener() -> Option<std::os::unix::net::UnixListener> {
    let pid: u32 = std::env::var("LISTEN_PID").ok()?.parse().ok()?;
    let fds: u32 = std::env::var("LISTEN_FDS").ok()?.parse().ok()?;
    (pid == std::process::id() && fds >= 1)
        // SAFETY: the service manager hands us fd 3 for exactly this use.
        .then(|| unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) })
}

fn terminal_size() -> Option<(u16, u16)> {
    rustix::termios::tcgetwinsize(std::io::stdin().as_fd())
        .ok()
        .map(|size| (size.ws_col, size.ws_row))
}

/// The terminal's size after every SIGWINCH.
fn window_changes() -> std::io::Result<tokio::sync::mpsc::UnboundedReceiver<(u16, u16)>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut winch = signal(SignalKind::window_change())?;
    let (sizes, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while winch.recv().await.is_some() {
            if let Some(size) = terminal_size()
                && sizes.send(size).is_err()
            {
                return;
            }
        }
    });
    Ok(received)
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

struct RawMode(Option<rustix::termios::Termios>);

impl RawMode {
    fn enter() -> Self {
        let stdin = std::io::stdin();
        let Ok(original) = rustix::termios::tcgetattr(stdin.as_fd()) else {
            return Self(None);
        };
        let mut raw = original.clone();
        raw.make_raw();
        let _ =
            rustix::termios::tcsetattr(stdin.as_fd(), rustix::termios::OptionalActions::Now, &raw);
        Self(Some(original))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(original) = &self.0 {
            let _ = rustix::termios::tcsetattr(
                std::io::stdin().as_fd(),
                rustix::termios::OptionalActions::Now,
                original,
            );
        }
    }
}
