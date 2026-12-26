//! Ending a process with everything below it, and never another one.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bitplane_sessiond::process::{ProcessId, end_tree};

const GRACE: Duration = Duration::from_millis(500);

/// `script` in sh, once it has written its children's pids to `pids`.
fn sh(dir: &std::path::Path, script: &str) -> (ProcessId, Vec<ProcessId>) {
    let child = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let root = reaped(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pids = std::fs::read_to_string(dir.join("pids")).unwrap_or_default();
        if pids.ends_with("ready\n") {
            let pids = pids.lines().filter_map(|line| line.parse().ok());
            let children = pids.map(|pid| ProcessId::of(pid).unwrap()).collect();
            return (root, children);
        }
        assert!(Instant::now() < deadline, "the script never got ready");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Reaps `child` in the background, as the daemon does with its own.
fn reaped(mut child: Child) -> ProcessId {
    let id = ProcessId::of(child.id()).unwrap();
    std::thread::spawn(move || child.wait());
    id
}

#[test]
fn a_process_that_ignores_sigterm_is_killed_with_its_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let (root, children) = sh(
        dir.path(),
        "trap '' TERM; sleep 60 & echo $! >> pids; sh -c 'sleep 61 & echo $! >> pids; echo ready >> pids; wait' & wait; sleep 62",
    );
    assert_eq!(children.len(), 2);

    end_tree(&root, GRACE);

    assert!(!root.is_alive());
    assert!(children.iter().all(|child| !child.is_alive()));
}

#[test]
fn what_a_process_leaves_behind_on_sigterm_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let (root, children) = sh(
        dir.path(),
        "sleep 60 & echo $! >> pids; echo ready >> pids; wait",
    );

    end_tree(&root, Duration::from_secs(20));

    assert!(!root.is_alive());
    assert!(!children[0].is_alive());
}

#[test]
fn a_reused_pid_is_left_alone() {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let mut saved = ProcessId::of(child.id()).unwrap();
    saved.started = "earlier".into();

    end_tree(&saved, GRACE);

    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn a_saved_process_id_still_names_its_process() {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let id = ProcessId::of(child.id()).unwrap();

    let saved: ProcessId = serde_json::from_str(&serde_json::to_string(&id).unwrap()).unwrap();
    assert!(saved.is_alive());

    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!saved.is_alive());
}
