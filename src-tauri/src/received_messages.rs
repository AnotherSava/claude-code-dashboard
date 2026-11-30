//! What this dashboard wrote into a local session's inbox on another
//! machine's behalf, kept so a session can check a relayed message by its id
//! without trusting the message's own text.
//!
//! A relayed envelope says who sent it, but an envelope is text, and text can
//! be copied: a process on this machine could paste a real envelope's header
//! above words of its own and hand it to a session. So the receiving side
//! keeps its own record of each frame it actually wrote (which session it went
//! into, how far the sending device was established, the sender as the sending
//! dashboard resolved it, and the exact text) and serves it on
//! `GET /api/message/received`. A check reads the record and acts on the text
//! the record holds.
//!
//! Only a `written` outcome is recorded. A duplicate was recorded the first
//! time, and anything else put nothing into a session.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::caller::ResolvedSender;
use crate::json_store;

pub const FILE_NAME: &str = "received_messages.json";

/// How long a record is kept: long enough for a session to check a brief it
/// was sent days ago, short enough that the file stays small.
pub const RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The most records kept, newest first. A text may be 64 KB, and the file is
/// rewritten on every write.
pub const MAX_RECORDS: usize = 200;

/// How far the sending device was established when the frame was written.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTrust {
    /// This machine's `sync.peer_identity` binds the claimed device name to the
    /// Tailscale node the connection came from (`TailnetResolver::peer_is_bound`).
    Bound,
    /// Tailscale named the node and it matched the claim, with no binding this
    /// machine wrote down; see `tailnet::attest` for why that is weaker.
    Attested,
    /// Nothing established which machine sent it.
    Claimed,
}

impl DeviceTrust {
    /// A `Mismatch` attestation is refused before any write, so it never
    /// reaches a record.
    pub fn of(bound: bool, attestation: crate::tailnet::Attestation) -> Self {
        match (bound, attestation) {
            (true, _) => Self::Bound,
            (false, crate::tailnet::Attestation::Attested) => Self::Attested,
            _ => Self::Claimed,
        }
    }
}

/// The session a frame was written into. The session id moves on that
/// session's `/clear` while the pid stays, so both are kept.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReceivedTarget {
    pub project: String,
    pub pid: u32,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReceivedMessage {
    pub message_id: String,
    pub written_at: i64,
    /// The sending device as it named itself; [`Self::device`] says how far that
    /// name was established.
    pub origin_device: String,
    pub device: DeviceTrust,
    pub target: ReceivedTarget,
    /// The sender as the sending dashboard resolved it from its caller's
    /// process, or `None` where the envelope carried none (a sending dashboard
    /// built before resolution existed) or one the header the session was shown
    /// did not count as resolved (`ResolvedSender::resolves`: a method this
    /// build does not recognise, or a project other than the envelope's
    /// `from_agent`), which `sync::record_received` drops before recording.
    /// It is the sending dashboard's statement, worth as much as [`Self::device`]
    /// says that dashboard is.
    #[serde(default)]
    pub sender: Option<ResolvedSender>,
    pub text: String,
}

/// Whether a record's sender was resolved, as the route reports it. Derived
/// from [`ReceivedMessage::sender`] when served rather than stored beside it.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SenderResolution {
    KernelPid,
    NotResolved,
}

impl ReceivedMessage {
    pub fn sender_resolution(&self) -> SenderResolution {
        match &self.sender {
            Some(s) if s.is_kernel_resolved() => SenderResolution::KernelPid,
            _ => SenderResolution::NotResolved,
        }
    }
}

/// Managed state: the records, newest last, and where they are saved.
pub struct ReceivedMessages {
    path: PathBuf,
    records: Mutex<Vec<ReceivedMessage>>,
}

impl ReceivedMessages {
    pub fn new(path: PathBuf) -> Self {
        let records = json_store::load(&path, "received messages");
        Self { path, records: Mutex::new(records) }
    }

    /// Keep a record of a frame just written, dropping what retention and the
    /// cap no longer allow.
    pub fn record(&self, rec: ReceivedMessage) {
        let mut records = self.records.lock().unwrap();
        let now = rec.written_at;
        records.push(rec);
        prune(&mut records, now);
        json_store::save_compact(&self.path, &*records, "received messages");
    }

    /// Every record still kept for `message_id`. More than one means two
    /// senders minted the same id, which a check must not resolve by picking.
    pub fn lookup(&self, message_id: &str, now: i64) -> Vec<ReceivedMessage> {
        self.records.lock().unwrap().iter().filter(|r| r.message_id == message_id && now - r.written_at <= RETENTION_MS).cloned().collect()
    }
}

/// Drop records older than [`RETENTION_MS`], then the oldest past
/// [`MAX_RECORDS`]. Records arrive in write order, so the oldest are first.
fn prune(records: &mut Vec<ReceivedMessage>, now: i64) {
    records.retain(|r| now - r.written_at <= RETENTION_MS);
    if records.len() > MAX_RECORDS {
        let excess = records.len() - MAX_RECORDS;
        records.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caller::ResolvedVia;

    fn rec(id: &str, at: i64, sender: Option<ResolvedSender>) -> ReceivedMessage {
        ReceivedMessage {
            message_id: id.into(),
            written_at: at,
            origin_device: "CHROME".into(),
            device: DeviceTrust::Bound,
            target: ReceivedTarget { project: "claude".into(), pid: 7, session_id: Some("s".into()) },
            sender,
            text: "hello".into(),
        }
    }

    fn kernel() -> ResolvedSender {
        ResolvedSender { project: "claude".into(), session_name: Some("shepherd-4c".into()), session_id: Some("x".into()), resolved_via: ResolvedVia::KernelPid }
    }

    /// A scratch directory removed when the test ends.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store() -> (ReceivedMessages, PathBuf, Scratch) {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u8(0);
        let dir = std::env::temp_dir().join(format!("ccdash-received-{}-{:x}", std::process::id(), h.finish()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        (ReceivedMessages::new(path.clone()), path, Scratch(dir))
    }

    #[test]
    fn retention_drops_records_older_than_a_week() {
        let mut v = vec![rec("old", 0, None), rec("new", RETENTION_MS, None)];
        prune(&mut v, RETENTION_MS + 1);
        assert_eq!(v.iter().map(|r| r.message_id.as_str()).collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn the_cap_drops_the_oldest_first() {
        let mut v: Vec<_> = (0..MAX_RECORDS as i64 + 3).map(|i| rec(&i.to_string(), i, None)).collect();
        prune(&mut v, MAX_RECORDS as i64 + 3);
        assert_eq!(v.len(), MAX_RECORDS);
        assert_eq!(v[0].message_id, "3");
    }

    #[test]
    fn an_envelope_without_a_sender_reads_as_not_resolved() {
        assert_eq!(rec("m", 0, None).sender_resolution(), SenderResolution::NotResolved);
        assert_eq!(rec("m", 0, Some(kernel())).sender_resolution(), SenderResolution::KernelPid);
    }

    #[test]
    fn records_survive_a_restart_and_expire_on_read() {
        let (s, path, _dir) = store();
        s.record(rec("m", 10, Some(kernel())));
        let reloaded = ReceivedMessages::new(path);
        assert_eq!(reloaded.lookup("m", 10).len(), 1);
        assert!(reloaded.lookup("m", 10 + RETENTION_MS + 1).is_empty());
        assert!(reloaded.lookup("other", 10).is_empty());
    }

    #[test]
    fn a_colliding_id_returns_every_record() {
        let (s, _, _dir) = store();
        s.record(rec("m", 1, Some(kernel())));
        let mut forged = rec("m", 2, Some(kernel()));
        forged.origin_device = "EVIL".into();
        forged.device = DeviceTrust::Claimed;
        s.record(forged);
        assert_eq!(s.lookup("m", 2).len(), 2);
    }

    #[test]
    fn device_trust_prefers_the_binding() {
        use crate::tailnet::Attestation;
        assert_eq!(DeviceTrust::of(true, Attestation::Attested), DeviceTrust::Bound);
        assert_eq!(DeviceTrust::of(false, Attestation::Attested), DeviceTrust::Attested);
        assert_eq!(DeviceTrust::of(false, Attestation::Claimed), DeviceTrust::Claimed);
    }
}
