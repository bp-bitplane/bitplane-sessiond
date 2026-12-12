//! `hello.daemon.build`: what tells two builds of the daemon apart, since
//! `DAEMON_VERSION` stays the same between them.

use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

/// The build of the daemon executable at `exe`, as `hello` reports it.
pub fn of(exe: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(exe)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// This process's own build; `None` when its executable can't be read.
pub fn current() -> Option<String> {
    of(&std::env::current_exe().ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_bytes_are_the_same_build_and_others_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("c"),
        );
        std::fs::write(&a, b"daemon").unwrap();
        std::fs::write(&b, b"daemon").unwrap();
        std::fs::write(&c, b"daemon 2").unwrap();
        assert_eq!(of(&a).unwrap(), of(&b).unwrap());
        assert_ne!(of(&a).unwrap(), of(&c).unwrap());
        assert_eq!(of(&a).unwrap().len(), 64);
    }
}
