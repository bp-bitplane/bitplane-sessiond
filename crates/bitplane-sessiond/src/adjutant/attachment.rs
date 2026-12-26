//! What one client has seen of a session: a position in its file. A client
//! that is behind is sent nothing until it catches up, then the file goes on
//! from there, so only the live text it missed is lost.

use std::collections::VecDeque;

use bitplane_protocol::Frame;

use super::log::Log;
use crate::module::Connection;

/// How many bytes are sent beyond the last acknowledged record.
pub const WINDOW: u64 = 1024 * 1024;

pub struct Attachment {
    pub id: u32,
    pub session: String,
    pub connection: Connection,
    /// The last record sent.
    sent: u64,
    /// The records sent and not acknowledged, with their sizes.
    unacked: VecDeque<(u64, u64)>,
    /// Bytes sent since the last acknowledgement caught up.
    bytes: u64,
    /// Bytes of live text since the client last acknowledged anything.
    live: u64,
}

impl Attachment {
    pub fn new(id: u32, session: String, connection: Connection, after: u64) -> Self {
        Self {
            id,
            session,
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
            if self.bytes > 0 && self.bytes + size > WINDOW {
                break;
            }
            let record = match log.read(n) {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(session = self.session, n, %error, "couldn't read a record");
                    break;
                }
            };
            let id = self.id;
            let params = format!(r#"{{"attachment":{id},"n":{n},"record":{record}}}"#);
            if !self.send("adjutant.record", &params) {
                return false;
            }
            self.sent = n;
            self.unacked.push_back((n, size));
            self.bytes += size;
        }
        true
    }

    /// Sends text that is never stored, unless the client is behind.
    pub fn live(&mut self, record: &str, log: &Log) {
        if self.sent < log.last() || self.live >= WINDOW {
            return;
        }
        self.live += record.len() as u64;
        let id = self.id;
        let params = format!(r#"{{"attachment":{id},"record":{record}}}"#);
        self.send("adjutant.live", &params);
    }

    pub fn ack(&mut self, n: u64) {
        self.live = 0;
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
