//! Claude Code's own list of live sessions (`<claude-config>/sessions/<pid>.json`),
//! read for two questions: **which process's terminal displays a row**
//! (`tab_pid`, for titling) and **which sessions are live on this machine right
//! now** (`live_sessions`, for the `/api/agents` roster).
//!
//! The first replaced walking the hook's ancestor chain for title targets. The
//! walk answers "which processes are above the hook", which stops being the same
//! question as "which tab is the user looking at" the moment Claude Code runs a
//! conversation somewhere other than the tab: a background agent executes
//! inside a detached daemon, so its chain is entirely tty-less, and an
//! unbounded chain climbs out through whichever client spawned the daemon —
//! which is how one agent's status was written onto a neighbour's tab 558
//! times. A daemon is shared, so no walk of any shape recovers the tab.
//!
//! The second exists because the dashboard learns a session exists only when
//! that session fires a hook, so every restart empties its own tracking and it
//! refills on session *activity*, not on a timer — a session idle since before
//! the restart stays invisible for as long as it stays idle, which is exactly
//! the session a caller is most likely asking after. Measured across one
//! redeploy: 9 live sessions, 1 row; six minutes later, 2. The registry knows
//! all 9 the whole time. `session_restore` now uses this same reading to put
//! those rows *back* within a tick where a terminal tab can also vouch for them,
//! which narrows the window but does not remove the reason this exists: the
//! roster must answer for a machine with no terminal adapter, for a session with
//! no tab, and in the moments before the reconcile has run.
//!
//! The registry sidesteps the process tree entirely. Claude Code writes one
//! file per live session carrying `{pid, sessionId, cwd, kind, name, status,
//! statusUpdatedAt, …}`; `kind` is `"interactive"` for a session that owns a
//! terminal, and `"bg"` / `"daemon"` / `"daemon-worker"` for ones that do not.
//! Matching on `cwd` is what makes it answer *our* questions: a row's identity
//! is already cwd-derived (`adapters::claude::derive_chat_id`), so the session
//! sharing a row's cwd is the session sitting in that row's tab — whether or
//! not the conversation is executing there.
//!
//! Two properties keep both readings honest:
//!
//! - **A pid must still be a live Claude Code process.** Verified against
//!   `liveness::process_images`, the same image test the reaper uses — which
//!   defeats pid reuse without parsing start times, and needs one process-table
//!   snapshot rather than one `ps` per candidate. A clean exit removes the
//!   file, a `SIGKILL` or a power loss does not, and the sweep is demonstrably
//!   imperfect (orphaned `.key` files outlive their `.json` siblings). Records
//!   also carry `procStart`, which Claude Code itself compares against the live
//!   process start time — a strictly stronger check, and the available upgrade
//!   if the image test ever proves too weak. Two residual holes stay open and
//!   are not papered over: a record written from another pid namespace (a
//!   devcontainer with `~/.claude` mounted, distinguishable only by the
//!   `pidDomain` field) can collide with a live local pid, and a config dir
//!   shared with another user can have an image match confirm a session that
//!   isn't ours.
//! - **Ambiguity is resolved per reading, not once for both.** Two interactive
//!   sessions in one directory (a `--fork-session --resume` migration leaves
//!   exactly that) are two tabs and one dashboard row. Titling either would be
//!   a coin flip, so `tab_pid` answers nothing — silence is the same answer the
//!   caller already handles for a session with no terminal at all. The roster
//!   cannot answer silence: dropping the cwd would hide *both* live sessions,
//!   which is the exact blindness `live_sessions` exists to remove. It emits
//!   one row per cwd (the dashboard's row model is one row per cwd anyway),
//!   picks the record with the freshest status stamp, and reports how many
//!   collapsed. Deliberately *not* a synthesized composite ("busy if any is
//!   busy"): that reading would be present in no record.
//!
//! Both readings share one cache, so a roster request costs no extra directory
//! read and no extra process-table snapshot, and a title and a roster served
//! within one TTL cannot disagree about which processes exist. The cache holds
//! the surviving *records* of every `kind` — a message's sender need not own a
//! terminal — and each reading about terminals keeps only the interactive ones
//! itself; `chat_id` is derived per query rather than baked in,
//! which also means a `projects_root` change takes effect immediately instead of
//! being masked for up to a TTL.
//!
//! The file is an undocumented Claude Code internal, so every failure degrades
//! to "no answer" and the caller falls back to its previous behaviour. Absence
//! from the registry is therefore *better* evidence than absence from the hook
//! stream, but still not conclusive: a headless `claude -p` session writes no
//! record at all.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::adapters::claude::derive_chat_id;
use crate::liveness;

/// How long a read of the registry is reused before the directory is read
/// again. Sessions start and exit on human timescales while
/// `terminal_title::sync` runs on every state transition and `/api/agents` is
/// polled, so an uncached read would open ~a dozen files several times a second
/// to learn nothing.
const CACHE_TTL_MS: i64 = 5_000;

/// The subset of a registry record this module needs. Claude Code writes many
/// more fields; `serde` ignores them, so a new one upstream is not a breaking
/// change here.
///
/// **Every added field must be optional.** `read_records` drops a record that
/// fails to deserialize, so one required field that upstream renames or omits
/// would silently empty the registry — taking terminal titles down with the
/// roster.
#[derive(Deserialize)]
struct Record {
    pid: u32,
    cwd: String,
    /// `"interactive"` (owns a terminal) or `"bg"` / `"daemon"` /
    /// `"daemon-worker"` (no terminal). Absent on a record shape we don't
    /// recognize, which is treated as "not interactive".
    #[serde(default)]
    kind: Option<String>,
    /// The session's own name, as Claude Code holds it (`nameSource: "user"`
    /// when the user set it). Reported under its own key rather than folded
    /// into `display_name`, which comes from this dashboard's `CustomNamesStore`
    /// and is a different fact with a different owner.
    #[serde(default)]
    name: Option<String>,
    /// `"idle"` or `"busy"` — see `Activity` for why this never becomes a
    /// dashboard `Status`.
    #[serde(default)]
    status: Option<String>,
    /// When `status` was last written, epoch ms on *this* machine's clock (the
    /// registry is local-only, so this age carries no skew).
    #[serde(default, rename = "statusUpdatedAt")]
    status_updated_at: Option<i64>,
    /// When the record was last written for any reason. A `/clear` moves this
    /// and not `status_updated_at`, since the session goes idle to idle.
    #[serde(default, rename = "updatedAt")]
    updated_at: Option<i64>,
    /// Claude Code's own session id — the key `ChatIdRegistry` anchors a row's
    /// chat_id under. Carried so the roster can prefer the anchored id over a
    /// fresh cwd derivation; see `live_rows`.
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
    /// Where this session listens for cross-session messages: a Unix socket on
    /// macOS/Linux, a named pipe (`\\.\pipe\LOCAL\cc-msg-<32hex>`) on Windows.
    ///
    /// Taken **verbatim**, never reconstructed from a template. The path is
    /// Claude Code's to choose — it falls back to `cc-socks-<uid>` when the
    /// primary directory is refused, and moves aside to `<pid>-<8hex>.sock` when
    /// a sibling pid namespace already holds the name — so a path we built from
    /// a pattern would address the wrong session, or nothing, exactly in the
    /// cases the fallbacks exist for. On Windows the shape is unverified from
    /// this machine, which is a second reason to copy rather than compose it.
    ///
    /// Read through [`SessionRegistry::inbox_for`] only; deliberately absent
    /// from [`LiveSession`], which is serialized onto the loopback roster. The
    /// address of a live agent's IPC channel is not a fact a roster reader needs.
    #[serde(default, rename = "messagingSocketPath")]
    messaging_socket_path: Option<String>,
    /// When the process started, epoch ms on this machine's clock.
    #[serde(default, rename = "startedAt")]
    started_at: Option<i64>,
}

/// What the registry says a session is doing — its own two words, unedited.
///
/// Deliberately **not** mapped onto `state::Status`. `Blocked`, `Waiting` and
/// `Error` exist precisely because idle/busy cannot express them, so
/// `busy -> Working` would not be coarse but false: a session parked on an
/// `AskUserQuestion` or a permission dialog has a turn in flight and is what
/// this dashboard calls `Blocked` — the one state a caller most needs not to
/// misread. `idle -> Idle` fails symmetrically, covering Done, Error and a
/// settled hand-back alike. `Unknown` absorbs both a missing field and a third
/// value upstream may add, so an unrecognized reading degrades instead of lying.
///
/// One hazard the naming has to carry: `"idle"` serializes identically to
/// `Status::Idle`, so it is the distinct *field name* and the distinct array
/// that stop a caller's `row.status ?? row.activity` from producing a confident
/// false state.
/// `Deserialize` as well as `Serialize` because a peer's registry rows cross the
/// sync wire (`sync::RegistrySync`); `Unknown` is the landing place for anything
/// a future build sends that this one does not know.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Idle,
    Busy,
    #[serde(other)]
    Unknown,
}

impl Activity {
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("idle") => Activity::Idle,
            Some("busy") => Activity::Busy,
            _ => Activity::Unknown,
        }
    }
}

/// One live interactive session as the roster sees it: everything the registry
/// can honestly say and nothing it cannot. No label, no task boundary, no
/// dialog — those exist only in the hook stream.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveSession {
    /// Derived exactly as a hook-driven row's id is, which is what lets the
    /// roster union dedupe against hook rows by equality.
    pub chat_id: String,
    pub name: Option<String>,
    pub activity: Activity,
    /// Time since `status` was last written, or `None` when the record carries
    /// no stamp. Clamped at 0 like every other age in the roster.
    pub activity_age_ms: Option<i64>,
    /// Time since the speaker's record was last written for any reason, never
    /// older than `activity_age_ms`. What dates a session that went CLEAN by a
    /// `/clear`, which rewrites the record without changing its status.
    pub record_age_ms: Option<i64>,
    /// Every record collapsed into this row, so a caller can prefer an id
    /// already anchored in `ChatIdRegistry` over `chat_id`'s fresh cwd
    /// derivation, and can name each process behind the row rather than only
    /// the speaker.
    pub records: Vec<RecordKey>,
    /// The latest `startedAt` among those records, epoch ms; `None` when none
    /// carries one. What tells `session_restore` a session started while the
    /// dashboard was down.
    pub newest_start_ms: Option<i64>,
    /// The speaker's working directory, which `session_restore` reads a
    /// restored row's `AgentSession::worker_of` from. Never on the wire.
    pub cwd: String,
}

/// One registry record behind a [`LiveSession`]: its process and, where the
/// record carries one, its Claude Code session id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordKey {
    pub pid: u32,
    pub session_id: Option<String>,
}

impl LiveSession {
    /// How many interactive sessions collapsed into this one row — 1 normally,
    /// 2 after a fork migration left two tabs in one directory.
    pub fn sessions(&self) -> usize {
        self.records.len()
    }

    /// The session ids behind this row; a record without one contributes nothing.
    pub fn session_ids(&self) -> impl Iterator<Item = &str> {
        self.records.iter().filter_map(|r| r.session_id.as_deref())
    }

    /// The dashboard row this session belongs to: the anchored id where
    /// `ChatIdRegistry` has pinned one of its session ids, else the cwd
    /// derivation.
    ///
    /// A `chat_id` is only a *first-seen anchor*, so a session that has `cd`-ed
    /// into a subdirectory derives some **other** row's id. Two callers need the
    /// same answer for opposite reasons and must not each keep a copy:
    /// `http_server::agent_roster` dedupes registry rows against hook rows with
    /// it — getting it wrong reports one live session twice, once in each array —
    /// and `session_restore` *creates* rows with it, where getting it wrong makes
    /// a duplicate and seeds the session's pid into it, so the session's next hook
    /// event follows that pid there and the conversation splits across two rows.
    ///
    /// `anchored` is deliberately a read-only lookup that inserts nothing, so
    /// both callers stay read paths.
    pub fn row_id(&self, anchored: &dyn Fn(&str) -> Option<String>) -> String {
        row_for(self.session_ids(), &self.chat_id, anchored)
    }

    /// Whether this dashboard has ever processed an event for one of the sessions
    /// behind this row.
    ///
    /// What it is for: tying a terminal tab's glyph to the session it is supposed
    /// to describe. Nothing rewrites a tab title while the dashboard is down —
    /// Claude Code's own titling is off — so a tab can carry a status belonging to
    /// a *previous* conversation. Quit the dashboard on a `✋`, answer it over the
    /// weekend, finish the work, exit, start a fresh session in that same tab, and
    /// the glyph still reads `✋` on Monday while nothing about it is true. A
    /// session this dashboard has never seen is exactly that case, and the only
    /// one, because a session it *has* seen is one it titled that tab for.
    ///
    /// Costs nothing in the ordinary case: measured against the live registry, ten
    /// of eleven session ids were anchored, and the eleventh shares its row with
    /// one that was.
    pub fn known_to(&self, anchored: &dyn Fn(&str) -> Option<String>) -> bool {
        self.session_ids().any(|sid| anchored(sid).is_some())
    }
}

/// The row a set of sessions writes to: the anchored id where `ChatIdRegistry`
/// has pinned one of them, else `derived`. The one rule behind
/// [`LiveSession::row_id`], [`record_row`] and every caller that names a row
/// from a Claude Code session id it was handed (a clean claim, a dev server).
pub(crate) fn row_for<'a>(session_ids: impl IntoIterator<Item = &'a str>, derived: &str, anchored: &dyn Fn(&str) -> Option<String>) -> String {
    session_ids.into_iter().find_map(anchored).unwrap_or_else(|| derived.to_string())
}

/// [`row_for`] for one record.
fn record_row(r: &Record, anchored: &dyn Fn(&str) -> Option<String>, projects_root: Option<&str>) -> String {
    row_for(r.session_id.as_deref(), &derive_chat_id(Some(&r.cwd), projects_root), anchored)
}

/// Whether a record is a session that owns a terminal.
fn is_interactive(r: &Record) -> bool {
    r.kind.as_deref() == Some("interactive")
}

/// What the registry can say about where to write a message for one row.
///
/// Five answers rather than an `Option`, because a caller that has to explain a
/// refusal needs to know *which* wall it hit: "that project runs nothing here"
/// and "two sessions run there and I will not choose" are different sentences to
/// the sender, and "the registry itself was unreadable" is our failure, not a
/// statement about the target. Collapsing them would produce the one answer this
/// module exists to never produce — an absence that was never established.
#[derive(Debug, PartialEq, Eq)]
pub enum InboxLookup {
    /// Exactly one live interactive session derives this id and publishes an
    /// inbox. `socket_path` is the record's own string, uncomposed, and `cwd`
    /// the record's working directory, which `sync::post_message` and a local
    /// `SendMessage`'s arrival in `http_server` ask the remote-session holder
    /// about. `session_id` is the same record's, which the received-message
    /// ledger stores as the session the frame went into, taken here so it
    /// cannot come from a later reading than the inbox did.
    Found { pid: u32, socket_path: String, cwd: String, session_id: Option<String> },
    /// Several live interactive sessions derive this id (a `--fork-session
    /// --resume` migration leaves two). Refused, never guessed.
    Ambiguous { sessions: usize },
    /// The session is live but publishes no `messagingSocketPath` — an older
    /// Claude Code, or one whose messaging failed to bind.
    NoInbox,
    /// No live interactive session on this machine derives this id.
    NotFound,
    /// The registry directory could not be read at all.
    Unreadable,
}

/// Pure resolver behind [`SessionRegistry::inbox_for`].
fn inbox_in(records: &[Record], chat_id: &str, projects_root: Option<&str>) -> InboxLookup {
    let matches: Vec<&Record> = records.iter().filter(|r| is_interactive(r) && derive_chat_id(Some(&r.cwd), projects_root) == chat_id).collect();
    match matches.as_slice() {
        [] => InboxLookup::NotFound,
        [only] => match only.messaging_socket_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(path) => InboxLookup::Found { pid: only.pid, socket_path: path.to_string(), cwd: only.cwd.clone(), session_id: only.session_id.clone() },
            None => InboxLookup::NoInbox,
        },
        many => InboxLookup::Ambiguous { sessions: many.len() },
    }
}

/// Managed state: the live records as last read, and when. Every kind is kept,
/// because a message's sender need not own a terminal; each reading that is
/// about terminals filters to [`is_interactive`] itself.
#[derive(Default)]
pub struct SessionRegistry {
    cached: Mutex<Option<(i64, Vec<Record>)>>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The pid whose terminal displays `chat_id`, or `None` when the registry
    /// is unreadable, holds no interactive session for that row, or holds more
    /// than one.
    pub fn tab_pid(&self, chat_id: &str, projects_root: Option<&str>, now: i64) -> Option<u32> {
        let mut cached = self.cached.lock().unwrap();
        tab_pid_in(Self::refresh(&mut cached, now)?, chat_id, projects_root)
    }

    /// Every live interactive session on this machine, one row per cwd-derived
    /// `chat_id` — or `None` when the registry could not be read at all.
    ///
    /// `Some(vec![])` and `None` are different answers and the caller must keep
    /// them apart: the first says this machine is running nothing, the second
    /// says we could not look. Collapsing them is what lets a roster assert an
    /// absence it never established.
    pub fn live_sessions(&self, projects_root: Option<&str>, now: i64) -> Option<Vec<LiveSession>> {
        let mut cached = self.cached.lock().unwrap();
        Self::refresh(&mut cached, now).map(|recs| live_rows(recs, projects_root, now))
    }

    /// Every live interactive session as a `(pid, cwd)` pair — one entry per
    /// *record*, not per row.
    ///
    /// The one reading that does not collapse a shared cwd, and deliberately so.
    /// Its caller is the Windows terminal adapter's `sessions()`, where a pid is
    /// how a console is addressed and the cwd is what `session_restore::plan`
    /// matches a row against; collapsing here would hand that caller one console
    /// to read where two exist, and it would restore a fork migration's row from
    /// whichever of the two happened to be titled. Two entries instead let
    /// `title_status` do what it already does on macOS with two tabs — restore
    /// when they agree, refuse when they disagree.
    ///
    /// `None` versus `Some(vec![])` carries the same weight as in
    /// [`live_sessions`](Self::live_sessions): could not look, versus nothing
    /// running.
    // Read by `terminals::windows`, which titles per console rather than per tab,
    // and by nothing on any other platform — see the note on `observe_caption`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn live_records(&self, now: i64) -> Option<Vec<(u32, String)>> {
        let mut cached = self.cached.lock().unwrap();
        Self::refresh(&mut cached, now).map(|recs| recs.iter().filter(|r| is_interactive(r)).map(|r| (r.pid, r.cwd.clone())).collect())
    }

    /// Where a cross-machine message for `chat_id` must be written, or why it
    /// cannot be. Shares the same 5 s cache as the other two readings, so a
    /// message delivery costs no extra directory read and no extra
    /// process-table snapshot, and cannot disagree with the roster served
    /// alongside it about which sessions exist.
    ///
    /// Ambiguity is answered like [`tab_pid`](Self::tab_pid) and **not** like
    /// `live_sessions`: two interactive sessions in one directory are two
    /// inboxes, and the roster's freshest-status tiebreak — acceptable when the
    /// stake is which tab gets a title — would here decide *which agent reads a
    /// stranger's message*. So it refuses and says so, and the receipt reports
    /// the ambiguity rather than a coin flip.
    pub fn inbox_for(&self, chat_id: &str, projects_root: Option<&str>, now: i64) -> InboxLookup {
        let mut cached = self.cached.lock().unwrap();
        match Self::refresh(&mut cached, now) {
            Some(recs) => inbox_in(recs, chat_id, projects_root),
            None => InboxLookup::Unreadable,
        }
    }

    /// The live session that sent a `SendMessage`, named by the `from` inbox and
    /// the `from-name` its envelope carries. Shares the 5 s cache with every other
    /// reading. See [`sender_in`] for the order the two keys are tried in.
    pub fn sender_of(&self, inbox: Option<&str>, name: Option<&str>, anchored: &dyn Fn(&str) -> Option<String>, projects_root: Option<&str>, now: i64) -> SenderLookup {
        let mut cached = self.cached.lock().unwrap();
        match Self::refresh(&mut cached, now) {
            Some(recs) => sender_in(recs, inbox, name, anchored, projects_root),
            None => SenderLookup::Unreadable,
        }
    }

    /// The working directory of the live session that sent a `SendMessage`,
    /// matched as [`sender_of`](Self::sender_of) matches it, or `None` where that
    /// finds no single session.
    pub fn sender_cwd(&self, inbox: Option<&str>, name: Option<&str>, now: i64) -> Option<String> {
        let mut cached = self.cached.lock().unwrap();
        sender_record(Self::refresh(&mut cached, now)?, inbox, name).ok().map(|r| r.cwd.clone())
    }

    /// The process of the live session whose record carries `session_id`, of
    /// any kind: `Some(None)` where no live record carries it, `None` where the
    /// registry could not be read. What `session_control` ties a mark to, since
    /// the id moves on a `/clear` and the process does not.
    pub fn pid_of_session(&self, session_id: &str, now: i64) -> Option<Option<u32>> {
        let mut cached = self.cached.lock().unwrap();
        Self::refresh(&mut cached, now).map(|recs| recs.iter().find(|r| r.session_id.as_deref() == Some(session_id)).map(|r| r.pid))
    }

    /// The session whose Claude Code process is `pid`, for `caller` to name the
    /// local process that called the loopback server. See [`caller_in`].
    pub fn caller_session(&self, pid: u32, anchored: &dyn Fn(&str) -> Option<String>, projects_root: Option<&str>, now: i64) -> CallerLookup {
        let mut cached = self.cached.lock().unwrap();
        match Self::refresh(&mut cached, now) {
            Some(recs) => caller_in(recs, pid, anchored, projects_root),
            None => CallerLookup::Unreadable,
        }
    }

    /// The working directory and session id of the live record for `pid`,
    /// `None` where no live record is that pid's or the registry could not be
    /// read. What `leftovers` remembers a row's members by.
    pub fn record_of_pid(&self, pid: u32, now: i64) -> Option<(String, Option<String>)> {
        let mut cached = self.cached.lock().unwrap();
        Self::refresh(&mut cached, now)?.iter().find(|r| r.pid == pid).map(|r| (r.cwd.clone(), r.session_id.clone()))
    }

    /// Drop the cache, so the next read re-scans.
    ///
    /// Needed by exactly one caller: the poll that waits for a session
    /// `session_launcher` has just started. That poll is only reached *because*
    /// a lookup moments earlier answered `NotFound`, and that lookup is what
    /// filled the cache — so without this the poll would re-read its own stale
    /// snapshot for a full `CACHE_TTL_MS` and conclude the launch failed while
    /// the session was already registered. The TTL exists to keep the two
    /// hot read paths cheap; a launch happens rarely enough to pay full price.
    pub fn invalidate(&self) {
        *self.cached.lock().unwrap() = None;
    }

    /// The single place the directory and the process table are read, so both
    /// accessors share one snapshot rather than racing two. `None` propagates an
    /// unreadable registry; an unreadable one is not cached, so a directory that
    /// appears later is picked up on the next call rather than after the TTL.
    fn refresh(cached: &mut Option<(i64, Vec<Record>)>, now: i64) -> Option<&[Record]> {
        let fresh = cached.as_ref().is_some_and(|(at, _)| now - at < CACHE_TTL_MS);
        if !fresh {
            let records = read_records()?;
            *cached = Some((now, live(records, liveness::process_images())));
        }
        cached.as_ref().map(|(_, recs)| recs.as_slice())
    }
}

/// `<claude-config>/sessions`, resolved the same way the transcript scan
/// resolves its own root — `CLAUDE_CONFIG_DIR` when set, else `$HOME/.claude`.
pub(crate) fn sessions_dir() -> Option<std::path::PathBuf> {
    crate::token_scan::config_dir().map(|d| d.join("sessions"))
}

/// Every parseable record in the registry directory, or `None` when the
/// directory itself could not be read.
///
/// The distinction is the point. An empty `Vec` and an unreadable directory are
/// the same value to every caller that flattens them, and the roster publishes
/// the result — so "nothing is running" and "I could not look" become one
/// answer, which is exactly the failure mode where a check that never ran reads
/// as a check that passed. Reachable in ordinary use, not just in theory: the
/// directory is absent on a machine whose Claude Code predates it, and a
/// node-based install resolves no `claude` image so every record is filtered out
/// downstream. `token_scan` resolves the same root and logs its count each pass
/// for the same reason; this does the narrower version, distinguishing only the
/// case it can act on.
fn read_records() -> Option<Vec<Record>> {
    let dir = sessions_dir()?;
    let Ok(entries) = std::fs::read_dir(&dir) else {
        tracing::warn!(dir = %dir.display(), "session registry unreadable — roster reports no answer, not an empty machine");
        return None;
    };
    Some(entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|text| serde_json::from_str::<Record>(&text).ok())
        .collect())
}

/// The records every reading is built from: each pid confirmed to still be a
/// live Claude Code process, of any `kind`. The readings about terminals — the
/// title target, the roster, the inbox, the per-console list — keep only
/// [`is_interactive`] records; the sender lookup keeps them all, since a
/// background session sends messages as readily as one in a tab.
///
/// `images` is the process-table snapshot (`None` when it could not be taken,
/// which skips the liveness check rather than dropping every candidate — a
/// missing snapshot is our failure, not evidence the sessions are dead).
/// Pure so the rules are testable without a registry on disk.
fn live(records: Vec<Record>, images: Option<HashMap<u32, String>>) -> Vec<Record> {
    records
        .into_iter()
        .filter(|r| match &images {
            Some(images) => liveness::is_live_claude(images, r.pid),
            None => true,
        })
        .collect()
}

/// The title target for one row: a pid only when exactly one live interactive
/// session derives this `chat_id`. The ambiguity filter lives here, in the
/// *reading* that needs it, so the roster does not inherit a drop only titling
/// wants.
fn tab_pid_in(records: &[Record], chat_id: &str, projects_root: Option<&str>) -> Option<u32> {
    let mut found: Option<u32> = None;
    for r in records.iter().filter(|r| is_interactive(r)) {
        if derive_chat_id(Some(&r.cwd), projects_root) != chat_id {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(r.pid);
    }
    found
}

/// One roster row per cwd-derived `chat_id`. Where several sessions collapse
/// into one row, the record with the freshest status stamp speaks for it (ties
/// broken by the lowest pid, so the pick is deterministic) and `sessions`
/// reports the collapse instead of leaving it emergent. Ordered by `chat_id`
/// so one unchanged registry serializes identically on every poll.
fn live_rows(records: &[Record], projects_root: Option<&str>, now: i64) -> Vec<LiveSession> {
    let mut by_chat: BTreeMap<String, Vec<&Record>> = BTreeMap::new();
    for r in records.iter().filter(|r| is_interactive(r)) {
        by_chat.entry(derive_chat_id(Some(&r.cwd), projects_root)).or_default().push(r);
    }
    by_chat.into_iter().filter_map(|(chat_id, recs)| live_row(chat_id, &recs, now)).collect()
}

/// One [`LiveSession`] from the records sharing its `chat_id`, the freshest
/// speaking for them; `None` for an empty set.
fn live_row(chat_id: String, recs: &[&Record], now: i64) -> Option<LiveSession> {
    let speaker = recs.iter().copied().max_by_key(|r| (r.status_updated_at.unwrap_or(i64::MIN), std::cmp::Reverse(r.pid)))?;
    Some(LiveSession {
        chat_id,
        name: speaker.name.clone(),
        activity: Activity::parse(speaker.status.as_deref()),
        activity_age_ms: speaker.status_updated_at.map(|t| (now - t).max(0)),
        record_age_ms: speaker.updated_at.max(speaker.status_updated_at).map(|t| (now - t).max(0)),
        records: recs.iter().map(|r| RecordKey { pid: r.pid, session_id: r.session_id.clone() }).collect(),
        newest_start_ms: recs.iter().filter_map(|r| r.started_at).max(),
        cwd: speaker.cwd.clone(),
    })
}

/// The live session a calling process belongs to, as the registry places it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerSession {
    /// The dashboard row the session writes to, by the rule
    /// [`LiveSession::row_id`] applies.
    pub row: String,
    /// The session's own name, as Claude Code holds it.
    pub name: Option<String>,
    pub session_id: Option<String>,
}

/// What the registry says about the Claude Code process that called the
/// loopback server. Four answers, for [`InboxLookup`]'s reason: each refusal a
/// caller gets names a different wall.
#[derive(Debug, PartialEq, Eq)]
pub enum CallerLookup {
    Found(CallerSession),
    /// The process is a live Claude Code image with no record of its own. A
    /// headless `claude -p` writes none.
    Unregistered,
    /// More than one live record, of any kind, writes to the caller's row.
    Shared { sessions: usize },
    /// The registry directory could not be read at all.
    Unreadable,
}

/// Pure resolver behind [`SessionRegistry::caller_session`]: the record that is
/// `pid`'s, refused where any other live record writes to the same row.
///
/// The refusal is what makes the registry usable as evidence here. A record is
/// a file any process running as this user can write, and the liveness filter
/// checks only that its pid runs an image named `claude`, so a forged record
/// beside a real session would otherwise name that session's row for whoever
/// wrote it. Counting every record whatever its `kind`, and by row rather than
/// by the literal cwd, is what keeps a forgery from stepping round the count
/// with a `bg` kind or a subdirectory that derives the same id. The cost is a
/// genuine second session in one project, which the shared-row alert already
/// reports as a fault.
fn caller_in(records: &[Record], pid: u32, anchored: &dyn Fn(&str) -> Option<String>, projects_root: Option<&str>) -> CallerLookup {
    let Some(own) = records.iter().find(|r| r.pid == pid) else {
        return CallerLookup::Unregistered;
    };
    let row = record_row(own, anchored, projects_root);
    let sessions = records.iter().filter(|r| record_row(r, anchored, projects_root) == row).count();
    if sessions > 1 {
        return CallerLookup::Shared { sessions };
    }
    CallerLookup::Found(CallerSession { row, name: own.name.clone(), session_id: own.session_id.clone() })
}

/// Which live session sent a message, as far as the registry can say.
///
/// Four answers rather than an `Option`, for [`InboxLookup`]'s reason: the
/// caller logs which wall it hit, and "the sender has gone" is a different
/// finding from "two sessions share that name" and from "we could not look".
#[derive(Debug, PartialEq, Eq)]
pub enum SenderLookup {
    /// Exactly one live session matches; the dashboard row it writes to, by the
    /// rule [`LiveSession::row_id`] applies, so a sender that has `cd`-ed is
    /// placed on the row it actually writes to.
    Found(String),
    /// The envelope named no inbox and several sessions carry its name. Refused,
    /// never guessed: a guess would put another conversation's task on the row.
    Ambiguous,
    /// No live session publishes the envelope's inbox, or, for an envelope
    /// naming no inbox, carries its name.
    NotFound,
    /// The registry directory could not be read at all.
    Unreadable,
}

/// Pure resolver behind [`SessionRegistry::sender_of`]: by the inbox where the
/// envelope names one, by the name only where it names none. Every live record is a
/// candidate whatever its `kind`: a background session publishes an inbox and
/// has a row, and filtering it out would leave its messages resolvable only by
/// name, or not at all.
///
/// The inbox is compared verbatim, for the reason `messaging_socket_path` is
/// stored verbatim: it is Claude Code's string, and its fallback shapes are
/// exactly the ones a normalised comparison would get wrong. It is also the
/// stronger key — one inbox per session by construction, where a name is only
/// whatever the session was called, and two sessions in one project routinely
/// derive the same one.
///
/// So an inbox no live record publishes is [`SenderLookup::NotFound`], and the
/// name is not consulted: the inbox belonged to one process, which has gone, and
/// any live session carrying the name is by construction a different one. On
/// macOS a name is the bare project basename, which every later session in that
/// project — and every project sharing the basename — takes again, so a name
/// match there would report a namesake's task as the sender's.
fn sender_in(records: &[Record], inbox: Option<&str>, name: Option<&str>, anchored: &dyn Fn(&str) -> Option<String>, projects_root: Option<&str>) -> SenderLookup {
    match sender_record(records, inbox, name) {
        Ok(only) => SenderLookup::Found(record_row(only, anchored, projects_root)),
        Err(miss) => miss,
    }
}

/// The one record an envelope's `from` inbox, else its `from-name`, names, or
/// the [`SenderLookup`] miss saying why there is none. Shared by [`sender_in`]
/// and [`SessionRegistry::sender_cwd`], so the row a sender's task is read from
/// and the directory its holder session is looked up by come from one match.
fn sender_record<'a>(records: &'a [Record], inbox: Option<&str>, name: Option<&str>) -> Result<&'a Record, SenderLookup> {
    let matches: Vec<&Record> = match (inbox, name) {
        (Some(i), _) => records.iter().filter(|r| r.messaging_socket_path.as_deref() == Some(i)).collect(),
        (None, Some(n)) => records.iter().filter(|r| r.name.as_deref() == Some(n)).collect(),
        (None, None) => Vec::new(),
    };
    match matches.as_slice() {
        [] => Err(SenderLookup::NotFound),
        [only] => Ok(only),
        _ => Err(SenderLookup::Ambiguous),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pid: u32, cwd: &str, kind: Option<&str>) -> Record {
        Record { pid, cwd: cwd.to_string(), kind: kind.map(str::to_string), name: None, status: None, status_updated_at: None, updated_at: None, session_id: None, messaging_socket_path: None, started_at: None }
    }

    fn named(pid: u32, cwd: &str, name: &str, status: &str, status_updated_at: i64) -> Record {
        Record {
            pid,
            cwd: cwd.to_string(),
            kind: Some("interactive".to_string()),
            name: Some(name.to_string()),
            status: Some(status.to_string()),
            status_updated_at: Some(status_updated_at),
            updated_at: None,
            session_id: None,
            messaging_socket_path: None,
            started_at: None,
        }
    }

    /// Every pid is a live claude, so nothing is dropped for liveness.
    fn all_claude(pids: &[u32]) -> Option<HashMap<u32, String>> {
        Some(pids.iter().map(|p| (*p, "claude".to_string())).collect())
    }

    /// The title reading end to end, mirroring `tab_pid`'s body without a
    /// registry on disk.
    fn tab(records: Vec<Record>, chat_id: &str, projects_root: Option<&str>, images: Option<HashMap<u32, String>>) -> Option<u32> {
        tab_pid_in(&live(records, images), chat_id, projects_root)
    }

    /// The roster reading end to end, likewise.
    fn rows(records: Vec<Record>, projects_root: Option<&str>, images: Option<HashMap<u32, String>>, now: i64) -> Vec<LiveSession> {
        live_rows(&live(records, images), projects_root, now)
    }

    #[test]
    fn interactive_session_resolves_to_its_pid() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab", Some("interactive"))];
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), all_claude(&[93331])), Some(93331));
    }

    /// The case that motivated the module: a background agent shares the row's
    /// cwd but owns no terminal, so it must never become a title target. Here
    /// the interactive sibling is the one that resolves.
    #[test]
    fn background_agent_never_becomes_the_target() {
        let recs = vec![
            rec(4546, "/Users/x/Projects/printlab", Some("bg")),
            rec(93331, "/Users/x/Projects/printlab", Some("interactive")),
        ];
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), all_claude(&[4546, 93331])), Some(93331));
    }

    /// A bg agent with no interactive sibling leaves the row unresolved — it
    /// genuinely has no tab, and the caller writes nothing.
    #[test]
    fn lone_background_agent_resolves_to_nothing() {
        let recs = vec![rec(4546, "/Users/x/Projects/printlab", Some("bg"))];
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), all_claude(&[4546])), None);
    }

    /// Two interactive sessions in one directory (a fork migration) are two
    /// tabs with one row between them. Titling either would be a coin flip, so
    /// neither resolves. Pinned as a regression: the ambiguity filter moved out
    /// of the shared cache when the roster started reading it, and the roster
    /// deliberately does *not* drop this cwd.
    #[test]
    fn ambiguous_cwd_resolves_to_no_title_target() {
        let recs = vec![
            rec(100, "/Users/x/Projects/landlord", Some("interactive")),
            rec(200, "/Users/x/Projects/landlord", Some("interactive")),
        ];
        assert_eq!(tab(recs, "landlord", Some("/Users/x/Projects"), all_claude(&[100, 200])), None);
    }

    /// A recycled pid now running something else must not inherit the tab.
    #[test]
    fn stale_pid_reused_by_another_program_is_dropped() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab", Some("interactive"))];
        let images = Some(HashMap::from([(93331u32, "node".to_string())]));
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), images), None);
    }

    /// A pid absent from the snapshot has exited; the file just hasn't been
    /// swept yet.
    #[test]
    fn dead_pid_is_dropped() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab", Some("interactive"))];
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), Some(HashMap::new())), None);
    }

    /// Failing to read the process table is our problem, not evidence that
    /// every session died — resolve on the registry alone rather than going
    /// blank across the board.
    #[test]
    fn missing_process_snapshot_skips_the_liveness_check() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab", Some("interactive"))];
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), None), Some(93331));
    }

    /// An unrecognized record shape is not assumed to own a terminal.
    #[test]
    fn record_without_a_kind_is_not_interactive() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab", None)];
        assert_eq!(tab(recs, "printlab", Some("/Users/x/Projects"), all_claude(&[93331])), None);
    }

    /// Ids are the same derivation that names rows, so a nested cwd under
    /// `projects_root` matches the row it belongs to — in both readings.
    #[test]
    fn chat_id_matches_the_row_naming_derivation() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab/web", Some("interactive"))];
        assert_eq!(tab(recs, "printlab web", Some("/Users/x/Projects"), all_claude(&[93331])), Some(93331));
    }

    /// The roster reading carries the record's own words and an age off its own
    /// stamp — no dashboard status anywhere near it.
    #[test]
    fn a_live_session_reports_its_own_name_and_activity() {
        let recs = vec![named(93331, "/Users/x/Projects/printlab", "printlab", "busy", 900)];
        let rows = rows(recs, Some("/Users/x/Projects"), all_claude(&[93331]), 1_000);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].chat_id, "printlab");
        assert_eq!(rows[0].name.as_deref(), Some("printlab"));
        assert_eq!(rows[0].activity, Activity::Busy);
        assert_eq!(rows[0].activity_age_ms, Some(100));
        assert_eq!(rows[0].sessions(), 1);
    }

    /// A record with no `status`, and one carrying a value upstream may add
    /// later, both degrade to `Unknown` rather than being read as idle.
    #[test]
    fn an_unreadable_status_is_unknown_not_idle() {
        let recs = vec![rec(93331, "/Users/x/Projects/printlab", Some("interactive"))];
        assert_eq!(rows(recs, Some("/Users/x/Projects"), None, 1_000)[0].activity, Activity::Unknown);
        let mut future = rec(93331, "/Users/x/Projects/printlab", Some("interactive"));
        future.status = Some("compacting".to_string());
        assert_eq!(rows(vec![future], Some("/Users/x/Projects"), None, 1_000)[0].activity, Activity::Unknown);
    }

    /// The roster's answer to the fork migration: one row, the freshest record
    /// speaking for it, and the collapse stated. Dropping the cwd (what titling
    /// does) would hide both live sessions, which is the blindness this reading
    /// exists to remove.
    #[test]
    fn two_sessions_in_one_cwd_collapse_to_one_row() {
        let recs = vec![
            named(100, "/Users/x/Projects/landlord", "old tab", "idle", 500),
            named(200, "/Users/x/Projects/landlord", "new tab", "busy", 900),
        ];
        let rows = rows(recs, Some("/Users/x/Projects"), all_claude(&[100, 200]), 1_000);
        assert_eq!(rows.len(), 1, "the dashboard's row model is one row per cwd");
        assert_eq!(rows[0].sessions(), 2, "the collapse is reported, not hidden");
        assert_eq!(rows[0].name.as_deref(), Some("new tab"), "the freshest status stamp speaks for the row");
        assert_eq!(rows[0].activity, Activity::Busy);
    }

    /// The three non-interactive kinds own no terminal and are not sessions a
    /// caller can address, so none of them reaches the roster.
    #[test]
    fn only_interactive_sessions_reach_the_roster() {
        let recs = vec![
            rec(1, "/Users/x/Projects/a", Some("bg")),
            rec(2, "/Users/x/Projects/b", Some("daemon")),
            rec(3, "/Users/x/Projects/c", Some("daemon-worker")),
            rec(4, "/Users/x/Projects/d", Some("interactive")),
        ];
        let rows = rows(recs, Some("/Users/x/Projects"), all_claude(&[1, 2, 3, 4]), 1_000);
        assert_eq!(rows.iter().map(|r| r.chat_id.as_str()).collect::<Vec<_>>(), vec!["d"]);
    }

    /// The same liveness discipline the title reading has always had: an
    /// unswept record for an exited pid, and a recycled pid running something
    /// else, are both excluded from the roster.
    #[test]
    fn a_dead_or_reused_pid_is_excluded_from_the_roster() {
        let recs = vec![
            named(93331, "/Users/x/Projects/printlab", "printlab", "idle", 900),
            named(93332, "/Users/x/Projects/transcripts", "transcripts", "idle", 900),
        ];
        let images = Some(HashMap::from([(93332u32, "node".to_string())]));
        assert!(rows(recs, Some("/Users/x/Projects"), images, 1_000).is_empty());
    }

    /// A snapshot we failed to take must not empty the roster — that would turn
    /// our own failure into "nothing is running".
    #[test]
    fn a_missing_process_snapshot_still_yields_roster_rows() {
        let recs = vec![named(93331, "/Users/x/Projects/printlab", "printlab", "idle", 900)];
        assert_eq!(rows(recs, Some("/Users/x/Projects"), None, 1_000).len(), 1);
    }

    /// `statusUpdatedAt` is this machine's clock, but a record written a
    /// millisecond into our future (or by a peer's mounted config dir) must not
    /// read as a negative age.
    #[test]
    fn an_activity_age_is_clamped_at_zero() {
        let recs = vec![named(93331, "/Users/x/Projects/printlab", "printlab", "idle", 5_000)];
        assert_eq!(rows(recs, Some("/Users/x/Projects"), None, 1_000)[0].activity_age_ms, Some(0));
    }

    #[test]
    fn the_record_age_counts_from_the_later_of_its_two_stamps() {
        let mut r = named(7, "/p/web", "web", "idle", 100);
        r.updated_at = Some(900);
        let row = live_row("web".into(), &[&r], 1_000).unwrap();
        assert_eq!((row.activity_age_ms, row.record_age_ms), (Some(900), Some(100)));
        r.updated_at = None;
        let row = live_row("web".into(), &[&r], 1_000).unwrap();
        assert_eq!(row.record_age_ms, Some(900), "no updatedAt falls back to the status stamp");
    }

    // -------- inbox_for --------

    fn with_inbox(pid: u32, cwd: &str, sock: Option<&str>) -> Record {
        let mut r = rec(pid, cwd, Some("interactive"));
        r.messaging_socket_path = sock.map(str::to_string);
        r
    }

    fn inbox(records: Vec<Record>, chat_id: &str, images: Option<HashMap<u32, String>>) -> InboxLookup {
        inbox_in(&live(records, images), chat_id, Some("/Users/x/Projects"))
    }

    /// The path is the record's own string, carried through untouched — never
    /// rebuilt from `cc-socks/<pid>.sock`, which Claude Code itself abandons for
    /// a uid-suffixed directory or a moved-aside name in exactly the cases the
    /// fallbacks exist for.
    #[test]
    fn an_inbox_path_is_taken_verbatim_from_the_record() {
        let recs = vec![with_inbox(93331, "/Users/x/Projects/printlab", Some("/private/tmp/cc-socks-501/93331-a1b2c3d4.sock"))];
        assert_eq!(
            inbox(recs, "printlab", all_claude(&[93331])),
            InboxLookup::Found { pid: 93331, socket_path: "/private/tmp/cc-socks-501/93331-a1b2c3d4.sock".into(), cwd: "/Users/x/Projects/printlab".into(), session_id: None }
        );
    }

    /// Two interactive sessions in one directory are two inboxes. The roster's
    /// freshest-status tiebreak decides which tab gets a title; here it would
    /// decide which agent reads a stranger's message, so this reading refuses
    /// instead — and says how many it found, so the receipt can explain itself.
    #[test]
    fn two_sessions_in_one_cwd_refuse_rather_than_choose_an_inbox() {
        let recs = vec![
            with_inbox(100, "/Users/x/Projects/landlord", Some("/tmp/cc-socks/100.sock")),
            with_inbox(200, "/Users/x/Projects/landlord", Some("/tmp/cc-socks/200.sock")),
        ];
        assert_eq!(inbox(recs, "landlord", all_claude(&[100, 200])), InboxLookup::Ambiguous { sessions: 2 });
    }

    /// A live session with no published inbox and a project with no session are
    /// different answers: the first can be retried against the same machine, the
    /// second means the caller addressed the wrong one.
    #[test]
    fn a_session_without_an_inbox_is_not_the_same_as_no_session() {
        let recs = vec![with_inbox(93331, "/Users/x/Projects/printlab", None)];
        assert_eq!(inbox(recs, "printlab", all_claude(&[93331])), InboxLookup::NoInbox);
        assert_eq!(inbox(Vec::new(), "printlab", Some(HashMap::new())), InboxLookup::NotFound);
        let blank = vec![with_inbox(93331, "/Users/x/Projects/printlab", Some("  "))];
        assert_eq!(inbox(blank, "printlab", all_claude(&[93331])), InboxLookup::NoInbox, "a blank path is no path");
    }

    /// A background agent shares the row's cwd but is not a session a caller can
    /// address, so the addressable set stays equal to the roster's.
    #[test]
    fn only_an_interactive_session_can_be_messaged() {
        let mut bg = rec(4546, "/Users/x/Projects/printlab", Some("bg"));
        bg.messaging_socket_path = Some("/tmp/cc-socks/4546.sock".into());
        assert_eq!(inbox(vec![bg], "printlab", all_claude(&[4546])), InboxLookup::NotFound);
    }

    /// A recycled pid must not hand out an inbox — the same image test the
    /// roster and the reaper already run, reached through the shared cache.
    #[test]
    fn a_reused_pid_publishes_no_inbox() {
        let recs = vec![with_inbox(93331, "/Users/x/Projects/printlab", Some("/tmp/cc-socks/93331.sock"))];
        assert_eq!(inbox(recs, "printlab", Some(HashMap::from([(93331u32, "node".to_string())]))), InboxLookup::NotFound);
    }

    /// The field name is an undocumented Claude Code internal, so it is pinned
    /// against a real record's shape rather than against our own encoder. Held
    /// as a literal fixture, not read from the live registry, so the test says
    /// the same thing on a machine with no sessions running.
    #[test]
    fn messaging_socket_path_parses_out_of_a_real_record() {
        let fixture = r#"{
            "pid": 95256,
            "sessionId": "eeeb554e-d85c-43a7-bbaf-836d299eee4a",
            "cwd": "/Users/x/Projects/printlab",
            "kind": "interactive",
            "name": "printlab",
            "status": "idle",
            "statusUpdatedAt": 1780789975389,
            "messagingSocketPath": "/tmp/cc-socks/95256.sock",
            "peerProtocol": 1,
            "peerFeatures": ["notify_idle", "reply_across_default_dirs", "artifact_yield"],
            "pidDomain": "darwin",
            "version": "2.1.251"
        }"#;
        let record: Record = serde_json::from_str(fixture).expect("a real record must parse");
        assert_eq!(record.messaging_socket_path.as_deref(), Some("/tmp/cc-socks/95256.sock"));
        assert_eq!(record.pid, 95256);
        // The field is optional for the reason the struct doc gives: a rename
        // upstream must cost the inbox, never the whole registry.
        let without = serde_json::from_str::<Record>(r#"{"pid":1,"cwd":"/x","kind":"interactive"}"#).expect("still parses");
        assert_eq!(without.messaging_socket_path, None);
    }

    /// Both readings are computed from one record slice — the property that
    /// makes them share a directory read and a process snapshot — and they part
    /// company only on ambiguity, which is the one rule each answers its own
    /// way.
    #[test]
    fn both_readings_agree_off_one_record_set() {
        let live = live(
            vec![
                rec(100, "/Users/x/Projects/landlord", Some("interactive")),
                rec(200, "/Users/x/Projects/landlord", Some("interactive")),
                rec(300, "/Users/x/Projects/printlab", Some("interactive")),
            ],
            all_claude(&[100, 200, 300]),
        );
        let root = Some("/Users/x/Projects");
        assert_eq!(tab_pid_in(&live, "printlab", root), Some(300));
        assert_eq!(tab_pid_in(&live, "landlord", root), None, "titling stays silent on ambiguity");
        let roster = live_rows(&live, root, 1_000);
        assert_eq!(roster.iter().map(|r| r.chat_id.as_str()).collect::<Vec<_>>(), vec!["landlord", "printlab"], "the roster reports both cwds, sorted");
    }

    // -------- sender_of --------

    /// The Windows pipe shape exactly as a live record publishes it and as the
    /// `from` attribute of a `SendMessage` envelope carries it after `uds:`.
    const PIPE: &str = r"\\.\pipe\LOCAL\cc-msg-a4c1b938590ef77f87b579f87d833c4a";

    fn sender(pid: u32, cwd: &str, sock: Option<&str>, name: &str, sid: &str) -> Record {
        let mut r = with_inbox(pid, cwd, sock);
        r.name = Some(name.to_string());
        r.session_id = Some(sid.to_string());
        r
    }

    /// Nothing anchored: every session sits on its cwd-derived row.
    fn unanchored(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn a_sender_is_found_by_its_inbox_verbatim() {
        let recs = vec![sender(41948, r"D:\projects\tauri-dashboard", Some(PIPE), "tauri-dashboard-bf", "sid-a"), sender(9268, r"D:\projects\claude", Some(r"\\.\pipe\LOCAL\cc-msg-other"),"tauri-dashboard-bf", "sid-b")];
        let found = sender_in(&recs, Some(PIPE), Some("tauri-dashboard-bf"), &unanchored, None);
        assert_eq!(found, SenderLookup::Found("tauri-dashboard".into()), "the inbox decides even where the name is shared");
        assert_eq!(sender_in(&recs, Some(&PIPE.to_uppercase()), None, &unanchored, None), SenderLookup::NotFound, "compared verbatim, never normalised");
    }

    #[test]
    fn the_name_is_tried_only_when_the_envelope_names_no_inbox_and_a_shared_name_is_refused() {
        let recs = vec![sender(1, "/p/a", Some("/tmp/cc-socks/1.sock"), "alpha", "s1"), sender(2, "/p/b", Some("/tmp/cc-socks/2.sock"), "twin", "s2"), sender(3, "/p/c", None, "twin", "s3")];
        assert_eq!(sender_in(&recs, None, Some("alpha"), &unanchored, None), SenderLookup::Found("a".into()), "found by name");
        assert_eq!(sender_in(&recs, Some("/tmp/cc-socks/gone.sock"), Some("alpha"), &unanchored, None), SenderLookup::NotFound, "an inbox no record publishes is a sender that has gone; a live namesake is another process");
        assert_eq!(sender_in(&recs, None, Some("twin"), &unanchored, None), SenderLookup::Ambiguous);
        assert_eq!(sender_in(&recs, None, Some("nobody"), &unanchored, None), SenderLookup::NotFound);
        assert_eq!(sender_in(&recs, None, None, &unanchored, None), SenderLookup::NotFound, "an envelope naming neither finds nothing");
    }

    /// A message's sender need not own a terminal: a conversation moved into a
    /// background session still publishes an inbox and writes a row. Read
    /// through the same `live` + reading pair `sender_of` runs.
    #[test]
    fn a_background_session_is_found_as_a_sender() {
        let mut bg = sender(4546, "/Users/x/Projects/printlab", Some("/tmp/cc-socks/4546.sock"), "printlab", "sid-bg");
        bg.kind = Some("bg".into());
        let recs = live(vec![bg], all_claude(&[4546]));
        let found = sender_in(&recs, Some("/tmp/cc-socks/4546.sock"), None, &unanchored, Some("/Users/x/Projects"));
        assert_eq!(found, SenderLookup::Found("printlab".into()));
        assert_eq!(inbox_in(&recs, "printlab", Some("/Users/x/Projects")), InboxLookup::NotFound, "still not an address a message can be written to");
    }

    /// The row is the anchored one, so a sender that has `cd`-ed is placed on the
    /// row it writes to rather than the one its directory derives.
    #[test]
    fn a_sender_is_placed_on_its_anchored_row() {
        let recs = vec![sender(1, "/p/a", Some("/tmp/cc-socks/1.sock"), "a", "s1"), sender(2, "/p/a/sub", Some("/tmp/cc-socks/2.sock"), "a-sub", "s2")];
        let anchored = |sid: &str| (sid == "s2").then(|| "a".to_string());
        assert_eq!(sender_in(&recs, Some("/tmp/cc-socks/2.sock"), None, &anchored, Some("/p")), SenderLookup::Found("a".into()));
        assert_eq!(sender_in(&recs, Some("/tmp/cc-socks/2.sock"), None, &unanchored, Some("/p")), SenderLookup::Found("a sub".into()), "unanchored, its directory decides");
    }

    fn with_session(mut r: Record, sid: &str, name: &str) -> Record {
        r.session_id = Some(sid.into());
        r.name = Some(name.into());
        r
    }

    #[test]
    fn a_caller_with_one_record_on_its_row_is_found() {
        let recs = vec![with_session(rec(10, "/p/claude", Some("interactive")), "s1", "shepherd-4c"), rec(20, "/p/other", Some("interactive"))];
        let got = caller_in(&recs, 10, &unanchored, Some("/p"));
        assert_eq!(got, CallerLookup::Found(CallerSession { row: "claude".into(), name: Some("shepherd-4c".into()), session_id: Some("s1".into()) }));
    }

    #[test]
    fn a_caller_without_a_record_is_unregistered() {
        let recs = vec![rec(20, "/p/other", Some("interactive"))];
        assert_eq!(caller_in(&recs, 10, &unanchored, Some("/p")), CallerLookup::Unregistered);
    }

    /// The forged-record case: a second live record writing to the caller's
    /// row breaks the lookup, whatever kind it claims and even from a
    /// subdirectory that derives the same row.
    #[test]
    fn a_second_record_on_the_callers_row_refuses_whatever_its_kind() {
        let real = || with_session(rec(10, "/p/claude", Some("interactive")), "s1", "shepherd-4c");
        for forged in [rec(30, "/p/claude", Some("interactive")), rec(30, "/p/claude", Some("bg")), rec(30, "/p/claude", None)] {
            assert_eq!(caller_in(&[real(), forged], 10, &unanchored, Some("/p")), CallerLookup::Shared { sessions: 2 });
        }
        // With no projects root the id is the basename, so a subdirectory of
        // the same name elsewhere derives the same row.
        let elsewhere = rec(30, "/q/claude", Some("bg"));
        assert_eq!(caller_in(&[real(), elsewhere], 10, &unanchored, None), CallerLookup::Shared { sessions: 2 });
    }

    #[test]
    fn the_callers_row_is_its_anchored_one() {
        let recs = vec![with_session(rec(10, "/p/claude/sub", Some("interactive")), "s1", "n")];
        let anchored = |sid: &str| (sid == "s1").then(|| "claude".to_string());
        let CallerLookup::Found(s) = caller_in(&recs, 10, &anchored, Some("/p")) else { panic!("found") };
        assert_eq!(s.row, "claude");
    }
}
