mod support;

use std::process::Stdio;
use std::time::{Duration, Instant};

use bitplane_protocol::{Frame, decode_envelope};
use bitplane_sessiond::client::Client;
use bitplane_sessiond::pidfile::{Pidfile, is_held};
use serde_json::{Value, json};
use support::{DAEMON_EXE, Host, Stop, open};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

#[test]
fn version_prints_one_json_line() {
    let output = std::process::Command::new(DAEMON_EXE)
        .arg("version")
        .output()
        .unwrap();

    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    let line: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        line,
        json!({
            "name": "bitplane-sessiond",
            "version": env!("CARGO_PKG_VERSION"),
            "protocolVersion": bitplane_protocol::PROTOCOL_VERSION,
            "minProtocolVersion": bitplane_protocol::MIN_PROTOCOL_VERSION,
        })
    );
}

#[tokio::test]
async fn stdio_bridges_to_the_running_daemon() {
    let host = Host::new();
    let mut daemon = host.serve();
    let direct = daemon.connect().await.hello("direct").await.unwrap();

    let mut stdio = StdioBridge::spawn(&host, &[]);
    let hello = stdio.hello().await;

    assert_eq!(hello["daemon"]["instance"], json!(direct.daemon.instance));
    let listed = stdio.call("session.list", json!(null)).await;
    assert_eq!(listed["result"]["sessions"], json!([]));
}

#[tokio::test]
async fn stdio_picks_the_newest_running_version() {
    let host = Host::new();
    let mut ours = host.serve();
    ours.connect().await;
    let newer_dirs = host.other_version("9.0.0");
    let mut newer = host.serve_in(&newer_dirs, &host.host_env());
    let newer_hello = newer.connect().await.hello("direct").await.unwrap();

    let mut stdio = StdioBridge::spawn(&host, &["--no-start"]);

    assert_eq!(
        stdio.hello().await["daemon"]["instance"],
        json!(newer_hello.daemon.instance)
    );
}

#[tokio::test]
async fn stdio_skips_an_instance_that_refuses_its_hello() {
    let host = Host::new();
    let mut ours = host.serve();
    let ours_hello = ours.connect().await.hello("direct").await.unwrap();
    let refusing = host.other_version("99.0.0");
    let _refusing = RefusingInstance::start(&refusing);

    let mut stdio = StdioBridge::spawn(&host, &["--no-start"]);

    assert_eq!(
        stdio.hello().await["daemon"]["instance"],
        json!(ours_hello.daemon.instance)
    );
}

#[tokio::test]
async fn stdio_no_start_exits_with_its_code_when_no_daemon_accepts() {
    let host = Host::new();
    let refusing = host.other_version("99.0.0");
    let _refusing = RefusingInstance::start(&refusing);

    let output = Command::new(DAEMON_EXE)
        .args(["stdio", "--no-start"])
        .env_clear()
        .envs(host.host_env())
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no compatible daemon running (found: 99.0.0)"),
        "{stderr}"
    );
    assert!(!host.dirs.socket().exists(), "nothing was started");
}

#[tokio::test]
async fn stdio_no_start_with_nothing_running_finds_none() {
    let host = Host::new();

    let output = Command::new(DAEMON_EXE)
        .args(["stdio", "--no-start"])
        .env_clear()
        .envs(host.host_env())
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("no compatible daemon running (found: none)")
    );
}

#[tokio::test]
async fn stdio_starts_its_own_version_which_outlives_it() {
    let host = Host::new();
    let _cleanup = StopStarted(&host);
    let root = tempfile::tempdir().unwrap();

    let mut stdio = StdioBridge::spawn(&host, &[]);
    stdio.hello().await;
    let opened = stdio
        .call("session.open", json!({ "root": root.path() }))
        .await;
    let id = opened["result"]["session"]["id"].clone();
    stdio.kill().await;

    assert!(
        host.dirs.log().exists(),
        "started detached, logging to its log"
    );
    let client = Client::connect(&host.dirs.socket()).await.unwrap();
    client.hello("test").await.unwrap();
    let listed = client.call("session.list", None).await.unwrap();
    assert_eq!(listed["sessions"][0]["id"], id, "the session keeps running");
}

#[tokio::test]
async fn stdio_waits_for_a_starting_instance_instead_of_starting_another() {
    let host = Host::new();
    std::fs::create_dir_all(&host.dirs.runtime).unwrap();
    let starting = Pidfile::acquire(&host.dirs.pidfile()).unwrap();

    let mut stdio = StdioBridge::spawn_logged(&host, &[]);
    stdio.wait_for_log("waiting for its socket").await;
    drop(starting);
    let mut daemon = host.serve();
    let direct = daemon.connect().await.hello("direct").await.unwrap();

    assert_eq!(
        stdio.hello().await["daemon"]["instance"],
        json!(direct.daemon.instance)
    );
    assert!(
        !host.dirs.log().exists(),
        "stdio started no daemon of its own"
    );
}

#[tokio::test]
async fn a_new_instance_stops_the_m1_sidecar_and_adopts_its_sessions() {
    let host = Host::new();
    let root = tempfile::tempdir().unwrap();
    let m1 = host.m1();
    let mut sidecar = host.serve_in(&m1, &host.host_env());
    let client = sidecar.connect().await;
    client.hello("cc").await.unwrap();
    let opened = open(&client, json!({ "root": root.path(), "name": "m1" })).await;

    let mut ours = host.serve_from_env(&host.host_env());
    let client = ours.connect().await;
    client.hello("test").await.unwrap();

    sidecar.wait().await;
    assert!(!is_held(&m1.pidfile()));
    let listed = client.call("session.list", None).await.unwrap();
    assert_eq!(listed["sessions"][0]["id"], opened["id"]);
    assert_eq!(listed["sessions"][0]["name"], "m1");
}

#[tokio::test]
async fn a_daemon_on_overridden_dirs_leaves_the_m1_sidecar_alone() {
    let host = Host::new();
    let m1 = host.m1();
    let mut sidecar = host.serve_in(&m1, &host.host_env());
    let sidecar_client = sidecar.connect().await;
    sidecar_client.hello("cc").await.unwrap();

    let mut ours = host.serve_with(&host.host_env());
    ours.connect().await.hello("test").await.unwrap();

    assert!(is_held(&m1.pidfile()), "the sidecar keeps running");
    sidecar.stop(&sidecar_client, Stop::Sigterm).await;
}

#[tokio::test]
async fn only_the_local_instance_adopts_the_m1_sidecar() {
    let host = Host::new();
    let m1 = host.m1();
    let mut sidecar = host.serve_in(&m1, &host.host_env());
    let sidecar_client = sidecar.connect().await;
    sidecar_client.hello("cc").await.unwrap();
    let work = host.layout.dirs("work", env!("CARGO_PKG_VERSION"));
    let mut command = std::process::Command::new(DAEMON_EXE);
    command.args(["serve", "--instance", "work"]);

    let mut ours = host.spawn(command, &work, &host.host_env());
    ours.connect().await.hello("test").await.unwrap();

    assert!(is_held(&m1.pidfile()), "the sidecar keeps running");
    sidecar.stop(&sidecar_client, Stop::Sigterm).await;
}

#[tokio::test]
async fn stdio_replaces_the_m1_sidecar_instead_of_bridging_to_it() {
    let host = Host::new();
    let _cleanup = StopStarted(&host);
    let root = tempfile::tempdir().unwrap();
    let m1 = host.m1();
    let mut sidecar = host.serve_in(&m1, &host.host_env());
    let client = sidecar.connect().await;
    client.hello("cc").await.unwrap();
    let opened = open(&client, json!({ "root": root.path(), "name": "m1" })).await;

    let mut stdio = StdioBridge::spawn(&host, &[]);
    let hello = stdio.hello().await;

    sidecar.wait().await;
    assert_eq!(hello["daemon"]["version"], env!("CARGO_PKG_VERSION"));
    let listed = stdio.call("session.list", json!(null)).await;
    assert_eq!(listed["result"]["sessions"][0]["id"], opened["id"]);
}

#[tokio::test]
async fn another_running_version_is_left_running() {
    let host = Host::new();
    let other_dirs = host.other_version("0.0.9");
    let mut other = host.serve_in(&other_dirs, &host.host_env());
    let other_client = other.connect().await;
    other_client.hello("cc").await.unwrap();

    let mut ours = host.serve();
    ours.connect().await.hello("test").await.unwrap();

    assert!(is_held(&other_dirs.pidfile()));
    other_client.call("session.list", None).await.unwrap();
    other.stop(&other_client, Stop::Sigterm).await;
}

#[tokio::test]
async fn each_instance_has_its_own_daemon_and_sessions() {
    let host = Host::new();
    let work = host.layout.dirs("work", env!("CARGO_PKG_VERSION"));
    let _cleanup = (StopStarted(&host), StopDirs(work.clone()));
    let root = tempfile::tempdir().unwrap();

    let mut on_work = StdioBridge::spawn(&host, &["--instance", "work"]);
    on_work.hello().await;
    on_work
        .call("session.open", json!({ "root": root.path() }))
        .await;
    let mut on_local = StdioBridge::spawn(&host, &[]);
    on_local.hello().await;

    let listed = on_local.call("session.list", json!(null)).await;
    assert_eq!(listed["result"]["sessions"], json!([]));
    assert!(
        work.state
            .starts_with(host.home.path().join(".bitplane/sessiond/work")),
        "{}",
        work.state.display()
    );
    assert!(
        work.log().exists(),
        "work's daemon logs under its own state dir"
    );
    assert_ne!(work.socket(), host.dirs.socket());
}

#[tokio::test]
async fn an_invalid_instance_name_is_refused() {
    let output = Command::new(DAEMON_EXE)
        .args(["status", "--instance", "../x"])
        .output()
        .await
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid instance name"));
}

#[tokio::test]
async fn status_reports_sessions_and_busy_agents_of_the_running_daemon() {
    let host = Host::new();
    let mut daemon = host.serve_with(&host.host_env());
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let root = tempfile::tempdir().unwrap();
    open(&client, json!({ "root": root.path() })).await;

    let output = Command::new(DAEMON_EXE)
        .arg("status")
        .env_clear()
        .envs(host.host_env())
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(line, json!({ "sessions": 1, "busyAgents": 0 }));
}

#[tokio::test]
async fn status_exits_with_the_no_daemon_code_when_none_runs() {
    let host = Host::new();

    let output = Command::new(DAEMON_EXE)
        .args(["status", "--instance", "work"])
        .env_clear()
        .envs(host.host_env())
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
}

#[tokio::test]
async fn a_closed_lifeline_shuts_the_daemon_down_with_restore() {
    let host = Host::new();
    let (read, write) = {
        let mut fds = [0; 2];
        // SAFETY: pipe writes two fds this test then owns.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        for fd in fds {
            // As std's pipes are: the daemon must not inherit the write end.
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        use std::os::fd::{FromRawFd, OwnedFd};
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    };
    let mut command = std::process::Command::new(DAEMON_EXE);
    command.args(["serve", "--lifeline-fd", "3"]);
    let read_fd = std::os::fd::AsRawFd::as_raw_fd(&read);
    // SAFETY: dup2 is async-signal-safe.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, move || {
            if libc::dup2(read_fd, 3) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut daemon = host.spawn(command, &host.dirs, &host.host_env());
    drop(read);
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let opened = open(&client, json!({ "root": root.path(), "name": "kept" })).await;

    drop(write);

    daemon.wait().await;
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(host.sessions_file()).unwrap()).unwrap();
    assert_eq!(saved["sessions"][0]["id"], opened["id"]);
}

/// `bitplane-sessiond stdio` with the host's env, spoken to over its pipes.
struct StdioBridge {
    child: Child,
    buf: Vec<u8>,
    next_id: i64,
}

impl StdioBridge {
    fn spawn(host: &Host, args: &[&str]) -> Self {
        Self::spawn_with(host, args, Stdio::inherit())
    }

    /// Its stderr is read by [`StdioBridge::wait_for_log`].
    fn spawn_logged(host: &Host, args: &[&str]) -> Self {
        Self::spawn_with(host, args, Stdio::piped())
    }

    fn spawn_with(host: &Host, args: &[&str], stderr: Stdio) -> Self {
        let child = Command::new(DAEMON_EXE)
            .arg("stdio")
            .args(args)
            .env_clear()
            .envs(host.host_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            child,
            buf: Vec::new(),
            next_id: 1,
        }
    }

    async fn wait_for_log(&mut self, needle: &str) {
        let stderr = self.child.stderr.as_mut().unwrap();
        let mut log = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&log).contains(needle) {
            let read = tokio::time::timeout_at(deadline.into(), stderr.read_buf(&mut log))
                .await
                .expect("stdio logged in time")
                .unwrap();
            assert!(read > 0, "stdio exited: {}", String::from_utf8_lossy(&log));
        }
    }

    async fn hello(&mut self) -> Value {
        let reply = self
            .call(
                "hello",
                json!({
                    "protocolVersion": bitplane_protocol::PROTOCOL_VERSION,
                    "minProtocolVersion": bitplane_protocol::MIN_PROTOCOL_VERSION,
                    "client": { "name": "test", "version": "0" },
                }),
            )
            .await;
        reply["result"].clone()
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let frame = Frame::Json(serde_json::to_vec(&request).unwrap());
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(&frame.encode_envelope()).await.unwrap();
        stdin.flush().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(Some((frame, used))) = decode_envelope(&self.buf) {
                self.buf.drain(..used);
                if let Frame::Json(bytes) = frame {
                    let message: Value = serde_json::from_slice(&bytes).unwrap();
                    if message["id"] == json!(id) {
                        return message;
                    }
                }
            }
            let stdout = self.child.stdout.as_mut().unwrap();
            let read = tokio::time::timeout_at(deadline.into(), stdout.read_buf(&mut self.buf))
                .await
                .expect("stdio answered in time")
                .unwrap();
            assert!(read > 0, "stdio closed its stdout");
        }
    }

    async fn kill(mut self) {
        self.child.kill().await.unwrap();
    }
}

/// Holds a version's pidfile lock and answers every `hello` with an error,
/// like a daemon whose protocol range does not overlap.
struct RefusingInstance {
    _lock: Pidfile,
    task: tokio::task::JoinHandle<()>,
}

impl RefusingInstance {
    fn start(dirs: &bitplane_sessiond::paths::Dirs) -> Self {
        std::fs::create_dir_all(&dirs.runtime).unwrap();
        std::fs::create_dir_all(&dirs.state).unwrap();
        let lock = Pidfile::acquire(&dirs.pidfile()).unwrap();
        let listener = tokio::net::UnixListener::bind(dirs.socket()).unwrap();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    loop {
                        if let Ok(Some((Frame::Json(bytes), _))) = decode_envelope(&buf) {
                            let request: Value = serde_json::from_slice(&bytes).unwrap();
                            let reply = json!({ "jsonrpc": "2.0", "id": request["id"],
                                "error": { "code": -32600, "message": "version mismatch" } });
                            let frame = Frame::Json(serde_json::to_vec(&reply).unwrap());
                            let _ = stream.write_all(&frame.encode_envelope()).await;
                            return;
                        }
                        match stream.read_buf(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        }
                    }
                });
            }
        });
        Self { _lock: lock, task }
    }
}

impl Drop for RefusingInstance {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Sends SIGTERM to the daemon `stdio` started, through its pidfile, while
/// it still holds the lock.
struct StopStarted<'a>(&'a Host);

impl Drop for StopStarted<'_> {
    fn drop(&mut self) {
        StopDirs(self.0.dirs.clone());
    }
}

/// [`StopStarted`] for any instance's dirs.
struct StopDirs(bitplane_sessiond::paths::Dirs);

impl Drop for StopDirs {
    fn drop(&mut self) {
        let pidfile = self.0.pidfile();
        if !is_held(&pidfile) {
            return;
        }
        if let Some(pid) = bitplane_sessiond::pidfile::read_pid(&pidfile) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_held(&pidfile) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
