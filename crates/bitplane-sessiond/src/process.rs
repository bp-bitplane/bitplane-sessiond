//! Just enough of the process tree to tell which session a pid runs in, and
//! to end a process with everything below it.

use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};

/// Deeper than any agent and its children.
const MAX_DEPTH: usize = 64;
const POLL: Duration = Duration::from_millis(20);

/// Whether `pid` is `ancestor` or runs below it.
pub fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut current = pid;
    for _ in 0..MAX_DEPTH {
        if current == ancestor {
            return true;
        }
        match parent(current) {
            Some(parent) if parent > 1 && parent != current => current = parent,
            _ => return false,
        }
    }
    false
}

/// One process, also after a restart of the daemon or the host: a pid is
/// reused, but not with the same start time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessId {
    pub pid: u32,
    /// Opaque; only good for comparing.
    pub started: String,
}

impl ProcessId {
    /// `None` when no process has this pid, or only one waiting to be reaped.
    pub fn of(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            started: started(pid)?,
        })
    }

    pub fn is_alive(&self) -> bool {
        started(self.pid).as_ref() == Some(&self.started)
    }

    fn signal(&self, signal: Signal) {
        if self.is_alive()
            && let Some(pid) = Pid::from_raw(self.pid as i32)
        {
            let _ = kill_process(pid, signal);
        }
    }
}

/// Ends `root`, by SIGKILL after `grace`, and everything below it. It blocks,
/// and a child of this process has to be reaped meanwhile.
pub fn end_tree(root: &ProcessId, grace: Duration) {
    if !root.is_alive() {
        return;
    }
    // Collected while their parents live: an orphan can't be traced back.
    let mut tree = vec![root.clone()];
    add_descendants(&mut tree);
    root.signal(Signal::TERM);
    let deadline = Instant::now() + grace;
    while root.is_alive() && Instant::now() < deadline {
        std::thread::sleep(POLL);
        add_descendants(&mut tree);
    }
    let deadline = Instant::now() + grace;
    while tree.iter().any(ProcessId::is_alive) && Instant::now() < deadline {
        add_descendants(&mut tree);
        for process in &tree {
            process.signal(Signal::KILL);
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(target_os = "macos")]
pub fn parent(pid: u32) -> Option<u32> {
    Some(info(pid)?.pbi_ppid)
}

#[cfg(not(target_os = "macos"))]
pub fn parent(pid: u32) -> Option<u32> {
    stat(pid)?.get(1)?.parse().ok()
}

/// Adds every process below a living one in `tree`.
fn add_descendants(tree: &mut Vec<ProcessId>) {
    let parents: Vec<(u32, u32)> = pids()
        .into_iter()
        .filter_map(|pid| Some((pid, parent(pid)?)))
        .collect();
    let mut next = 0;
    while let Some(process) = tree.get(next).cloned() {
        next += 1;
        if !process.is_alive() {
            continue;
        }
        let children = parents.iter().filter(|(_, parent)| *parent == process.pid);
        for child in children.filter_map(|(pid, _)| ProcessId::of(*pid)) {
            if !tree.contains(&child) {
                tree.push(child);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn started(pid: u32) -> Option<String> {
    let info = info(pid)?;
    (info.pbi_status != libc::SZOMB)
        .then(|| format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(target_os = "macos")]
fn info(pid: u32) -> Option<libc::proc_bsdinfo> {
    // SAFETY: proc_bsdinfo is plain old data; all zeroes is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (written == size).then_some(info)
}

#[cfg(target_os = "macos")]
fn pids() -> Vec<u32> {
    // SAFETY: without a buffer it only returns how many there are.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Room for those started since.
    let mut pids = vec![0u32; count.max(0) as usize + 64];
    let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: proc_listallpids writes at most `size` bytes into `pids`.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(count.max(0) as usize);
    pids
}

/// Counted from boot, so the boot is part of it.
#[cfg(not(target_os = "macos"))]
fn started(pid: u32) -> Option<String> {
    let stat = stat(pid)?;
    if matches!(stat.first()?.as_str(), "Z" | "X") {
        return None;
    }
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    Some(format!("{}:{}", boot.trim(), stat.get(19)?))
}

/// The fields of `/proc/<pid>/stat` from the third, the state, on.
#[cfg(not(target_os = "macos"))]
fn stat(pid: u32) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some(fields.map(String::from).collect())
}

#[cfg(not(target_os = "macos"))]
fn pids() -> Vec<u32> {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_descends_from_this_process_and_not_the_other_way() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let own = std::process::id();

        assert!(descends_from(child.id(), own));
        assert!(!descends_from(own, child.id()));

        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!descends_from(child.id(), own));
    }
}
