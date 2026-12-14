mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use bitplane_sessiond::client::Client;
use bitplane_sessiond::pidfile::is_held;
use serde_json::{Value, json};
use support::{DAEMON_EXE, Host, StopDirs, StopStarted, open, wait_until};

#[tokio::test]
async fn shutdown_with_restore_stops_the_daemon_and_saves_its_sessions() {
    let host = Host::new();
    let mut daemon = host.serve_from_env(&host.host_env());
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let opened = open(&client, json!({ "root": root.path() })).await;

    let output = run(&host, &["shutdown", "--restore"]).await;

    assert_eq!(version_line(&output), own_version_line());
    daemon.wait().await;
    assert!(!is_held(&host.dirs.pidfile()));
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(host.sessions_file()).unwrap()).unwrap();
    assert_eq!(saved["sessions"][0]["id"], opened["id"]);
}

#[tokio::test]
async fn shutdown_with_nothing_running_exits_with_the_no_daemon_code() {
    let host = Host::new();

    let output = command(&host, &["shutdown", "--restore"]).await;

    assert_eq!(output.status.code(), Some(3));
}

#[tokio::test]
async fn restart_brings_the_same_version_back_with_its_sessions() {
    let host = Host::new();
    let _cleanup = StopStarted(&host);
    let mut daemon = host.serve_from_env(&host.host_env());
    let client = daemon.connect().await;
    let before = client.hello("test").await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let opened = open(&client, json!({ "root": root.path() })).await;

    let output = run(&host, &["restart"]).await;

    assert_eq!(version_line(&output), own_version_line());
    daemon.wait().await;
    let client = Client::connect(&host.dirs.socket()).await.unwrap();
    let after = client.hello("test").await.unwrap();
    assert_ne!(after.daemon.instance, before.daemon.instance);
    assert_eq!(after.daemon.version, env!("CARGO_PKG_VERSION"));
    let listed = client.call("session.list", None).await.unwrap();
    assert_eq!(listed["sessions"][0]["id"], opened["id"]);
}

#[tokio::test]
async fn restart_keeps_an_older_running_version() {
    let host = Host::new();
    let older = host.other_version("0.0.9");
    let _cleanup = StopDirs(older.clone());
    let mut daemon = host.serve_in(&older, &host.host_env());
    daemon.connect().await.hello("test").await.unwrap();
    let invoked = stub_binary(&host, "0.0.9");

    let output = run(&host, &["restart"]).await;

    assert_eq!(version_line(&output)["version"], "0.0.9");
    assert_eq!(
        std::fs::read_to_string(invoked).unwrap().trim(),
        "--instance local restart"
    );
    assert!(!is_held(&host.dirs.pidfile()), "no new version started");
}

#[tokio::test]
async fn restart_update_hands_an_older_version_over_and_adopts_its_sessions() {
    let host = Host::new();
    let _cleanup = StopStarted(&host);
    let older = host.other_version("0.0.9");
    let _older_cleanup = StopDirs(older.clone());
    let mut daemon = host.serve_in(&older, &host.host_env());
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let opened = open(&client, json!({ "root": root.path() })).await;

    let output = run(&host, &["restart", "--update"]).await;

    assert_eq!(version_line(&output), own_version_line());
    daemon.wait().await;
    let client = Client::connect(&host.dirs.socket()).await.unwrap();
    let hello = client.hello("test").await.unwrap();
    assert_eq!(hello.daemon.version, env!("CARGO_PKG_VERSION"));
    let listed = client.call("session.list", None).await.unwrap();
    assert_eq!(listed["sessions"][0]["id"], opened["id"]);
}

#[tokio::test]
async fn restart_update_never_downgrades_a_newer_running_version() {
    let host = Host::new();
    let newer = host.other_version("9.0.0");
    let _cleanup = StopDirs(newer.clone());
    let mut daemon = host.serve_in(&newer, &host.host_env());
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let invoked = stub_binary(&host, "9.0.0");

    let output = run(&host, &["restart", "--update"]).await;

    assert_eq!(version_line(&output)["version"], "9.0.0");
    assert_eq!(
        std::fs::read_to_string(invoked).unwrap().trim(),
        "--instance local restart",
        "the newer version restarts itself"
    );
    assert!(!is_held(&host.dirs.pidfile()), "no older version started");
    assert!(is_held(&newer.pidfile()));
}

#[tokio::test]
async fn shutdown_and_restart_act_only_on_their_instance() {
    let host = Host::new();
    let work = host.layout.dirs("work", env!("CARGO_PKG_VERSION"));
    let _cleanup = (StopStarted(&host), StopDirs(work.clone()));
    let mut local = host.serve_from_env(&host.host_env());
    let local_hello = local.connect().await.hello("test").await.unwrap();
    run(&host, &["restart", "--instance", "work"]).await;
    wait_until(|| is_held(&work.pidfile())).await;

    run(&host, &["shutdown", "--restore", "--instance", "work"]).await;

    wait_until(|| !is_held(&work.pidfile())).await;
    let client = Client::connect(&host.dirs.socket()).await.unwrap();
    let hello = client.hello("test").await.unwrap();
    assert_eq!(hello.daemon.instance, local_hello.daemon.instance);
}

async fn command(host: &Host, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(DAEMON_EXE)
        .args(args)
        .env_clear()
        .envs(host.host_env())
        .output()
        .await
        .unwrap()
}

/// `args` run to success.
async fn run(host: &Host, args: &[&str]) -> std::process::Output {
    let output = command(host, args).await;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn version_line(output: &std::process::Output) -> Value {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn own_version_line() -> Value {
    json!({
        "name": "bitplane-sessiond",
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersion": bitplane_protocol::PROTOCOL_VERSION,
        "minProtocolVersion": bitplane_protocol::MIN_PROTOCOL_VERSION,
    })
}

/// An installed `version` that records its arguments in the returned file
/// and prints its version line.
fn stub_binary(host: &Host, version: &str) -> PathBuf {
    let dir = host.home.path().join(".bitplane/bin").join(version);
    std::fs::create_dir_all(&dir).unwrap();
    let invoked = host.base.join(format!("invoked-{version}"));
    let line = json!({
        "name": "bitplane-sessiond",
        "version": version,
        "protocolVersion": bitplane_protocol::PROTOCOL_VERSION,
        "minProtocolVersion": bitplane_protocol::MIN_PROTOCOL_VERSION,
    });
    let binary = dir.join("bitplane-sessiond");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\necho \"$@\" > '{}'\necho '{line}'\n",
            invoked.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    invoked
}
