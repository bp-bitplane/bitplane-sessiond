//! What one client has seen of a conversation: a position in its file. A client
//! that is behind is sent nothing until it catches up, then the file goes on
//! from there, so only the live text it missed is lost.

use std::collections::VecDeque;

use bitplane_protocol::Frame;

use super::log::Log;
use crate::module::Connection;

/// How many bytes are sent beyond the last acknowledged record, live text
/// included. Only a record that nothing sent before it still holds up can go
/// over it.
pub const WINDOW: u64 = 1024 * 1024;

pub struct Attachment {
    pub id: u32,
    pub conversation: String,
    pub connection: Connection,
    /// The last record sent.
    sent: u64,
    /// The records sent and not acknowledged, each with its size and that of the
    /// live text sent before it.
    unacked: VecDeque<(u64, u64)>,
    /// The total size of `unacked` and `live`.
    bytes: u64,
    /// Bytes of live text sent since the last record.
    live: u64,
}

impl Attachment {
    pub fn new(id: u32, conversation: String, connection: Connection, after: u64) -> Self {
        Self {
            id,
            conversation,
            connection,
            sent: after,
            unacked: VecDeque::new(),
            bytes: 0,
            live: 0,
        }
    }

    /// Sends the records that fit the window. `false` once the client is gone.
    pub fn feed(&mut self, log: &Log) -> bool {
        while self.sent < log.last() {
            let n = self.sent + 1;
            let size = log.size(n);
            // Without a record to acknowledge, the client couldn't make room.
            if !self.unacked.is_empty() && self.bytes + size > WINDOW {
                break;
            }
            let record = match log.read(n) {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(conversation = self.conversation, n, %error, "couldn't read a record");
                    break;
                }
            };
            let id = self.id;
            let params = format!(r#"{{"attachment":{id},"n":{n},"record":{record}}}"#);
            if !self.send("adjutant.record", &params) {
                return false;
            }
            self.sent = n;
            let live = std::mem::take(&mut self.live);
            self.unacked.push_back((n, live + size));
            self.bytes += size;
        }
        true
    }

    /// Sends text that is never stored, unless the client is behind.
    pub fn live(&mut self, record: &str, log: &Log) {
        let size = record.len() as u64;
        if self.is_behind(log) || self.bytes + size > WINDOW {
            return;
        }
        self.live += size;
        self.bytes += size;
        let id = self.id;
        let params = format!(r#"{{"attachment":{id},"record":{record}}}"#);
        self.send("adjutant.live", &params);
    }

    /// Whether there are records that weren't sent yet.
    pub fn is_behind(&self, log: &Log) -> bool {
        self.sent < log.last()
    }

    /// The client has the records up to `n`. Said again of the last one, it has
    /// the live text since then too.
    pub fn ack(&mut self, n: u64) {
        if self.unacked.is_empty() && n >= self.sent {
            self.bytes -= std::mem::take(&mut self.live);
        }
        while let Some(&(sent, size)) = self.unacked.front()
            && sent <= n
        {
            self.unacked.pop_front();
            self.bytes -= size;
        }
    }

    /// `params` is JSON already, so that a record is passed on as stored.
    pub fn send(&self, method: &str, params: &str) -> bool {
        let event = format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{params}}}"#);
        let frame = Frame::Json(event.into_bytes());
        self.connection.frames.send(frame).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::super::log::Author;
    use super::*;

    fn attached(log: &Log) -> (Attachment, UnboundedReceiver<Frame>) {
        let (frames, sent) = unbounded_channel();
        let connection = Connection {
            id: 1,
            frames,
            client: None,
        };
        (
            Attachment::new(1, "s1".into(), connection, log.last()),
            sent,
        )
    }

    fn count(sent: &mut UnboundedReceiver<Frame>) -> usize {
        std::iter::from_fn(|| sent.try_recv().ok()).count()
    }

    #[test]
    fn live_text_goes_on_once_the_last_record_is_acknowledged_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Log::open(&dir.path().join("s1.jsonl")).unwrap();
        log.append(Author::Agent, &json!({})).unwrap();
        let (mut attachment, mut sent) = attached(&log);
        let text = format!("\"{}\"", "x".repeat(WINDOW as usize / 4 - 2));

        for _ in 0..6 {
            attachment.live(&text, &log);
        }
        assert_eq!(count(&mut sent), 4);

        attachment.ack(1);
        attachment.live(&text, &log);
        assert_eq!(count(&mut sent), 1);
    }

    #[test]
    fn live_text_and_records_share_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Log::open(&dir.path().join("s1.jsonl")).unwrap();
        let (mut attachment, mut sent) = attached(&log);
        let text = format!("\"{}\"", "x".repeat(WINDOW as usize - 2));
        attachment.live(&text, &log);
        for _ in 0..2 {
            log.append(Author::Agent, &json!({ "type": "assistant" }))
                .unwrap();
            attachment.feed(&log);
        }
        // The first one goes out, or the client had nothing to acknowledge.
        assert_eq!(count(&mut sent), 2);
        assert!(attachment.is_behind(&log));

        attachment.ack(1);
        attachment.feed(&log);
        assert_eq!(count(&mut sent), 1);
        assert!(!attachment.is_behind(&log));
    }
}
