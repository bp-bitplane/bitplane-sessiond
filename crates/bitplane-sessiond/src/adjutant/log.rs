//! One conversation's file: a JSON record per line, numbered from 1 by its line.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

/// A longer line loses its long strings, which keeps every record well under
/// the protocol's frame limit.
pub const MAX_LINE: usize = 1024 * 1024;
/// Which strings are long, tried in turn until the line fits. Ids are shorter.
const LONG: [usize; 3] = [16 * 1024, 1024, 128];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Author {
    Agent,
    Client,
    Daemon,
}

#[derive(Serialize)]
struct Record<'a> {
    at: u64,
    from: Author,
    m: &'a Value,
}

pub struct Log {
    file: File,
    /// Where each line ends, its newline included.
    ends: Vec<u64>,
}

impl Log {
    /// Opens or creates the file. A last line that was only half written is
    /// cut off.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        let mut ends = Vec::new();
        let mut end = 0;
        let mut reader = BufReader::new(&file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
            end += line.len() as u64;
            ends.push(end);
            line.clear();
        }
        file.set_len(end)?;
        Ok(Self { file, ends })
    }

    /// The number of the last record; 0 when there is none.
    pub fn last(&self) -> u64 {
        self.ends.len() as u64
    }

    pub fn append(&mut self, from: Author, m: &Value) -> std::io::Result<()> {
        let mut line = line(from, m);
        line.push('\n');
        let start = self.ends.last().copied().unwrap_or(0);
        if let Err(error) = self.file.write_all_at(line.as_bytes(), start) {
            let _ = self.file.set_len(start);
            return Err(error);
        }
        self.ends.push(start + line.len() as u64);
        Ok(())
    }

    /// Record `n` as stored, in bytes. `n` is at most [`Log::last`].
    pub fn size(&self, n: u64) -> u64 {
        let (start, end) = self.range(n);
        end - start
    }

    /// Record `n` as stored: one JSON object.
    pub fn read(&self, n: u64) -> std::io::Result<String> {
        let (start, end) = self.range(n);
        let mut line = vec![0; (end - start) as usize];
        self.file.read_exact_at(&mut line, start)?;
        String::from_utf8(line).map_err(std::io::Error::other)
    }

    /// Without the newline.
    fn range(&self, n: u64) -> (u64, u64) {
        let index = n as usize - 1;
        let start = index.checked_sub(1).map_or(0, |before| self.ends[before]);
        (start, self.ends[index] - 1)
    }
}

/// `m` as a record of now.
pub fn line(from: Author, m: &Value) -> String {
    let at = crate::job::now_millis();
    let to_line =
        |m: &Value| serde_json::to_string(&Record { at, from, m }).expect("JSON values serialize");
    let mut line = to_line(m);
    if line.len() > MAX_LINE {
        let mut m = m.clone();
        for long in LONG {
            shorten(&mut m, long);
            line = to_line(&m);
            if line.len() <= MAX_LINE {
                break;
            }
        }
    }
    line
}

fn shorten(value: &mut Value, long: usize) {
    match value {
        Value::String(text) if text.len() > long => {
            *text = format!("[{} bytes, too long to keep]", text.len());
        }
        Value::Array(items) => items.iter_mut().for_each(|item| shorten(item, long)),
        Value::Object(fields) => fields.values_mut().for_each(|field| shorten(field, long)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_torn_last_line_is_cut_off_and_numbering_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "{\"a\":1}\n{\"b\":2}\n{\"c\":").unwrap();

        let mut log = Log::open(&path).unwrap();
        assert_eq!(log.last(), 2);
        log.append(Author::Daemon, &json!({ "type": "cut" }))
            .unwrap();

        let log = Log::open(&path).unwrap();
        assert_eq!(log.last(), 3);
        assert_eq!(log.read(1).unwrap(), "{\"a\":1}");
        let third: Value = serde_json::from_str(&log.read(3).unwrap()).unwrap();
        assert_eq!(third["from"], "daemon");
        assert_eq!(third["m"], json!({ "type": "cut" }));
        assert!(third["at"].is_u64());
    }

    #[test]
    fn a_huge_line_loses_its_long_strings_only() {
        let m = json!({ "id": "t1", "output": "x".repeat(MAX_LINE), "note": "kept" });
        let line: Value = serde_json::from_str(&line(Author::Agent, &m)).unwrap();
        assert_eq!(line["m"]["id"], "t1");
        assert_eq!(line["m"]["note"], "kept");
        assert_eq!(line["m"]["output"], "[1048576 bytes, too long to keep]");
    }

    #[test]
    fn many_middling_strings_are_shortened_too() {
        let lines = vec!["y".repeat(2000); 1000];
        let line = line(Author::Agent, &json!({ "id": "t1", "lines": lines }));
        assert!(line.len() <= MAX_LINE);
        assert!(line.contains("\"id\":\"t1\""));
    }
}
