mod support;

use std::process::Stdio;

use bitplane_sessiond::env::EnvMap;
use bitplane_sessiond::pidfile::{is_held, try_lock};
use serde_json::{Value, json};
use support::{DAEMON_EXE, Host};

/// `serve --exclusive`, finding its dirs from the host env as the gateway does.
fn exclusive_serve(env: &EnvMap) -> std::process::Output {
    std::process::Command::new(DAEMON_EXE)
        .args(["serve", "--exclusive"])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap()
}

fn owned_version(output: &std::process::Output) -> Value {
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let line: Value = serde_json::from_slice(&output.stdout).unwrap();
    line["owned"]["version"].clone()
}

#[tokio::test]
async fn exclusive_serve_leaves_another_running_version_alone() {
    let host = Host::new();
    let other = host.other_version("9.0.0");
    let mut running = host.serve_in(&other, &host.host_env());
    running.connect().await;

    let env = host.host_env();
    let output = tokio::task::spawn_blocking(move || exclusive_serve(&env))
        .await
        .unwrap();

    assert_eq!(owned_version(&output), json!("9.0.0"));
    assert!(
        is_held(&other.pidfile()),
        "the running version keeps running"
    );
    assert!(!is_held(&host.dirs.pidfile()));
}

#[test]
fn exclusive_serve_counts_a_hung_daemon_holding_its_lock() {
    let host = Host::new();
    let other = host.other_version("9.0.0");
    std::fs::create_dir_all(&other.state).unwrap();
    let _hung = try_lock(&other.pidfile()).unwrap().unwrap();

    assert_eq!(
        owned_version(&exclusive_serve(&host.host_env())),
        json!("9.0.0")
    );
}

#[tokio::test]
async fn exclusive_serve_counts_its_own_version_running() {
    let host = Host::new();
    let mut running = host.serve_from_env(&host.host_env());
    running.connect().await;

    let env = host.host_env();
    let output = tokio::task::spawn_blocking(move || exclusive_serve(&env))
        .await
        .unwrap();

    assert_eq!(owned_version(&output), json!(env!("CARGO_PKG_VERSION")));
}

#[test]
fn ready_fd_gets_one_byte_once_the_socket_is_bound() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let host = Host::new();
    let (mut ready, writer) = std::io::pipe().unwrap();
    let write_fd = writer.as_raw_fd();
    let mut command = std::process::Command::new(DAEMON_EXE);
    command
        .args(["serve", "--exclusive", "--ready-fd", "4"])
        .env_clear()
        .envs(host.host_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: dup2 is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(write_fd, 4) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(writer);

    let mut byte = [0u8; 1];
    ready.read_exact(&mut byte).unwrap();

    assert!(host.dirs.socket().exists());
    assert!(is_held(&host.dirs.pidfile()));
    child.kill().unwrap();
    child.wait().unwrap();
}
