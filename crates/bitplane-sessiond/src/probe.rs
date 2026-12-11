//! Short-lived commands with a deadline, shared by modules that probe a CLI.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `command`'s stdout when it succeeds within `timeout`; it is killed otherwise.
pub fn output(mut command: Command, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let bytes = read_within(child.stdout.take()?, deadline);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return bytes.filter(|_| status.success()),
            Ok(None) if bytes.is_some() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// All of `reader` if it ends by `deadline`; a reader that doesn't keeps
/// its thread blocked.
pub fn read_within(mut reader: impl Read + Send + 'static, deadline: Instant) -> Option<Vec<u8>> {
    let (done, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = done.send(reader.read_to_end(&mut bytes).map(|_| bytes));
    });
    read.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()
}
