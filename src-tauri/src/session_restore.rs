//! Giving a live session its row back after the dashboard restarts.
//!
//! A row is created by a hook event and by nothing else, so a session that was
//! running before this process started is invisible until it next *acts* — and a
//! session parked on a question cannot act, because it is waiting for the user.
//! Measured on this machine: nine live local sessions, one row, and a `✋` tab
//! sitting three hours unanswered with nothing in the widget to say so. Restarts
//! are routine (every deploy is one), so "empty until each agent speaks again"
//! is the resting state, not a transient.
//!
//! Two questions have to be answered to put a row back, and they have different
//! authorities. Asking either source the other's question is where this goes
//! wrong, so the split is the design:
//!
//! - **Is an agent alive in this directory?** Claude Code's own session registry
//!   ([`crate::session_registry`]), which is pid-backed and image-confirmed. Not
//!   the terminal: a tab *outlives* the agent in it — agterm's `launch` starts
//!   sessions as `zsh -ilc 'claude; exec zsh -i'` precisely so the tab survives —
//!   so a tab-driven restore resurrects rows for agents that have exited, frozen
//!   on the glyph they died on, and the row would then be immortal (see below).
//! - **What was it doing, and had the user read it?** The terminal tab title,
//!   through [`crate::terminals::TerminalAdapter`]. Not the registry, whose
//!   `Activity` is `idle`/`busy` only and is deliberately never mapped onto a
//!   [`Status`] — `busy → Working` is *false* for a session parked on an
//!   `AskUserQuestion`, and `idle` flattens Done, Blocked and Error alike. Live
//!   proof: `what-is-next` reads `idle` in the registry while its tab reads `✋`.
//!
//! **The tab title is the only durable copy of a row's status.** Nothing on disk
//! holds it — `prompt_history.json` persists the dialog, the prompt and the task
//! clock, and no status — so reading the glyph back is not inference from a
//! proxy; it is this dashboard reading its own last published record from the one
//! place that outlives the process. It carries a second fact for free: titles are
//! written from `commands::display_snapshot`, i.e. *after* `stamp_read`,
//! so `🟢` means finished-and-unread, `⚪` finished-and-read and `⚫` clean. That
//! is why nothing here persists `attended_at` — which is `#[serde(skip)]` by
//! deliberate design, this machine's observation of this keyboard: the glyph the
//! title is holding already answers it, so a `⚪` row comes back `Done` with its
//! `read` flag set and a `🟢` one comes back `Done`, still asking, while a `⚫`
//! one comes back `Idle` where the registry reports the session idle, or busy
//! with no prompt in its transcript since it went busy (a `!` command), so
//! `idle_close` can still close it, and a read `Done` otherwise. A tab with no
//! title we recognize is **skipped**, never guessed at (a missed start being
//! the one session that needs none), and that same rule is
//! what stops a removed row from being resurrected — the blank
//! `terminal_title::sync` writes on removal is exactly a title we do not
//! recognize.
//!
//! **Three glyphs are checked against the registry rather than taken at their
//! word**, and [`restored_status`] is where that is decided. `Working` and
//! `Waiting` assert a turn is in flight *right now*, and the glyph's staleness
//! is the dashboard's downtime, which is unbounded. So they are checked against
//! the registry's coarse reading and degrade to `Done` without it. That degrade
//! is not a nicety: a phantom `Working` row holds off macOS sleep through
//! `lid_awake` (a system-wide switch that also suppresses thermal-emergency
//! sleep), reads blue forever on this screen and on the peer's, and a phantom
//! `Waiting` can never be settled because `waiting_backstop_armed` does not
//! survive a restart either. `Idle` is checked the other way round, for a
//! different reason: it stands only where the registry reports the session
//! idle, or busy with no prompt in its transcript since the busy stamp (a `!`
//! shell command marks a session busy and fires no hook), since a prompt sent
//! while the dashboard was down leaves the glyph saying CLEAN.
//!
//! **A restored row is created outside every mechanism that exists to remove
//! one** — `membership::Members` (the reaper, the end-signal match) and
//! `waiting_backstop_armed` are both in-memory and hook-populated. The reaper is
//! the one that matters, since without it a row whose session exits without a
//! `SessionEnd` is immortal, so [`spawn`] seeds the row's members with every
//! record the registry collapsed into it. Only a single record is made main: with
//! two, the speaker is merely the freshest, so the row runs with no main (every
//! member drives it) until only one of them remains.
//!
//! **Two costs of the row being real, both accepted.** A restored row writes its
//! tab title like any other, and it has no `input_tokens` (those come from the
//! transcript watcher, which is started only from the hook path), so a tab that
//! read `✋ dash [87%]` becomes `✋ dash` — the context warning is erased and does
//! not return until the session's next turn. Not writing the title instead would
//! be worse: the row and the tab would then disagree about the same session, and
//! the tab's glyph is what the *next* restart reads. And the row has no watcher
//! at all until that turn, so no context percentage in the meantime; any user
//! action supplies it. An Esc-cancel needs no watcher, since the `Interrupt`
//! hook reverts the row in `http_server`.
//!
//! **This is a startup task, and it stops when it is done.** Not a reconcile on a
//! timer — that is what it was first written as, and the timer was defending a
//! recurring gap that does not exist: over ~90 days of `widget.jsonl` a row is
//! removed while its session still lives exactly never. The 162 `session_clear`s
//! are all `/clear`, which fires `SessionEnd` then `SessionStart` and recreates
//! the row immediately; the 4 `reap_exited`s are sessions that genuinely ended,
//! which this must not bring back; the 5 end signals refused for another
//! session's row removed nothing.
//!
//! What is real is the *startup* race: the dashboard and the terminal both start
//! at login in no fixed order, so a single pass at `Ready` routinely asks a
//! terminal that is not up yet. That calls for retrying until both oracles
//! answer, not for asking forever — so [`spawn`] retries every
//! [`RETRY_MS`] until one pass gets an answer from each, and then the thread
//! exits and the feature costs nothing at all for the life of the process.
//!
//! Stopping loses nothing, which is the test that makes it the right shape: after
//! one answered pass every live session either has a row or was skipped for a
//! reason no amount of waiting changes — no title we recognize (and a title
//! appears only when the dashboard writes one, which needs a row), or a session
//! this dashboard has never seen. A gate that only ever re-asks the same question
//! is a poll with extra steps, and it is not free: `gap_exists` is cheap, but it
//! sits downstream of `SessionRegistry::live_sessions`, whose 5s cache is always
//! stale at any sane tick — so every wake paid a directory read and a full
//! process enumeration to rediscover the same nothing.
//!
//! **A session that started while the dashboard was down needs no title.** Its
//! `SessionStart` was sent to nothing, so nothing could have removed its row and
//! the blank-title guard has nothing to guard. Where the registry's `startedAt`
//! is later than the previous run's last heartbeat ([`crate::alive_stamp`]), the
//! row is created as that event would have created it ([`replayed_status`]),
//! whatever the tab shows. This is the only restore that works after a Windows
//! reboot: the titles lived on console objects the reboot destroyed, and the
//! terminal reopens its tabs and starts their sessions before this app is up.
//!
//! Consequence, and it matches how this app treats its other start-only settings
//! (`sync.listen`, `listen_port`, `bind_scope`): turning `restore_sessions` or
//! `terminal_titles` on at runtime takes effect at the next start, not
//! immediately.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

use crate::commands::now_ms;
use crate::config::ConfigState;
use crate::session_registry::{Activity, LiveSession, RecordKey, SessionRegistry};
use crate::state::{AppState, SetInput, Status};
use crate::terminal_title::Glyph;
use crate::terminals::TerminalSession;

/// How long to wait between attempts while the terminal or the registry is still
/// coming up.
///
/// Short, because this is startup latency the user is watching — the widget is
/// blank until the first answered pass — and because it is paid at most
/// [`MAX_ATTEMPTS`] times, not forever.
const RETRY_MS: u64 = 3_000;

/// How many unanswered attempts before giving up for this run.
///
/// A bound rather than a deadline, and it has to exist: on a machine where the
/// terminal is simply never running, "retry until it answers" is the same
/// infinite poll this design removed. ~1 minute is far longer than a login takes
/// and still finite. Giving up is safe — it restores the behaviour this feature
/// replaced, where a session appears on its next hook event.
const MAX_ATTEMPTS: u32 = 20;

/// One session that should have a row and does not, with everything needed to
/// create it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restorable {
    /// The row id — the anchored id where `ChatIdRegistry` has one, so a session
    /// that has `cd`-ed rejoins its own row instead of forking a second one under
    /// its current directory's derivation.
    pub id: String,
    pub status: Status,
    /// Whether the user had already read this finished row: a ⚪ tab rather than
    /// 🟢, or a ⚫ tab degraded to `Done`, which held nothing unread. Restored because the tab is the only place it survives a
    /// restart — `attended_at` is never persisted — and dropping it would make
    /// every read row come back demanding attention after each deploy.
    pub read: bool,
    /// When that status began, from the registry's own `statusUpdatedAt`, or for
    /// an `Idle` row the later of that and `updatedAt`, since a `/clear` moves
    /// only `updatedAt`. An `Idle` row kept CLEAN through a running `!` command
    /// is dated from its last transcript entry before the command instead (see
    /// [`restored_status`]); for a session resumed CLEAN, whose resume usually
    /// writes no entry, that is the cleared conversation's last line, which can
    /// be days old and make `idle_close` close the session on its first tick.
    pub state_entered_at: i64,
    /// Every record the registry collapsed into this row, which become its
    /// members.
    pub members: Vec<RecordKey>,
    /// The speaker's working directory, for the row's `worker_of`.
    pub cwd: String,
    pub evidence: Evidence,
}

/// What a restore was decided from, for the log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// The status this dashboard last wrote onto the session's tab.
    TabTitle,
    /// The session started while the dashboard was down, so its `SessionStart`
    /// was missed and is replayed.
    MissedStart,
}

/// Whether `s` started after `down_since`, the previous run's last heartbeat.
/// Unknown on either side is `false`: a guessed instant would mint rows on a guess.
fn missed_start(s: &LiveSession, down_since: Option<i64>) -> bool {
    matches!((s.newest_start_ms, down_since), (Some(start), Some(since)) if start > since)
}

/// Whether any live session lacks a row — the whole gate on spending a
/// subprocess.
///
/// Pure, so the steady-state cost is pinned by a test rather than measured. The
/// common case is every live session already having a row, which is what the
/// machine looks like within moments of a restart and for the rest of the day.
pub fn gap_exists(live: &[LiveSession], rows: &[String], anchored: &dyn Fn(&str) -> Option<String>, down_since: Option<i64>) -> bool {
    live.iter().filter(|s| s.known_to(anchored) || missed_start(s, down_since)).any(|s| !rows.iter().any(|id| *id == s.row_id(anchored)))
}

/// The status to restore, given what the tab says and what the registry sees.
///
/// `Blocked`, `Done` and `Error` are settled states: they describe a turn that
/// has already ended, they do not expire while the dashboard is down, and the
/// registry cannot express them at all. The title is the only witness and it is
/// taken at its word.
///
/// `Working` and `Waiting` are claims about *now*. The glyph for either is as
/// stale as the downtime, and every way of being wrong about them is expensive —
/// `lid_awake` holds off system sleep for both, the row reads in-flight forever
/// on this dashboard and on every synced peer, and a `Waiting` restored without
/// `waiting_backstop_armed` (which no longer exists after a restart) can never be
/// settled by its backstop. So they survive only where the registry independently
/// reports a turn running, and otherwise degrade.
///
/// The degrade is to `Done`, the evidence-free sink, which claims nothing beyond
/// "a turn ended here" — whether the user has read it is carried separately by
/// `read`, which a degraded `Working` or `Waiting` leaves `false`. `Idle` would be the opposite: a
/// confirmed claim that there is nothing to come back to, which no stale glyph
/// can support. A `⚫` glyph is different: it is this dashboard's own record of
/// a CLEAN claim it made on positive evidence, and the row it restores is what
/// `idle_close` needs to see to close the session on schedule and what the
/// widget's clean-hide delay counts from. It is kept where the registry
/// independently reports the session idle, or reports it busy and
/// `clean_since` finds no prompt since the busy began: Claude Code marks
/// a session busy while a `!` shell command runs, and a `!deploy` that restarts
/// this dashboard is restored while that command is still running. It fires no
/// hook, so the hook path leaves such a row CLEAN, and the restore keeps it the
/// same, its clock dating from the instant `clean_since` answers, the
/// session's last transcript entry before the command, since a `!` command is
/// not agent work and would otherwise restart `idle_close`'s hour. That instant
/// is returned beside the status, `None` wherever the row is dated by the
/// registry's stamps instead, so the clock is decided with the status that
/// needs it.
/// Anything else — a turn running, or a `waiting` the registry writes for a
/// session parked on a question — means a prompt arrived that this dashboard
/// never saw, and the row degrades to `Done` rather than claim CLEAN, which
/// `idle_close` would act on. That row comes back read (`plan` sets `read`),
/// since a CLEAN tab held nothing unread when the glyph was written.
pub fn restored_status(from_title: Status, activity: Activity, clean_since: &dyn Fn() -> Option<i64>) -> Option<(Status, Option<i64>)> {
    if from_title == Status::Idle && activity == Activity::Busy {
        if let Some(since) = clean_since() {
            return Some((Status::Idle, Some(since)));
        }
    }
    match from_title {
        Status::Idle if activity != Activity::Idle => Some((Status::Done, None)),
        Status::Working | Status::Waiting if activity != Activity::Busy => Some((Status::Done, None)),
        s => Some((s, None)),
    }
}

/// The status a missed `SessionStart` would have left, given what the registry
/// has seen since.
///
/// The hook path settles a `startup` or a `/clear` CLEAN and a `resume` `Done`
/// unless its dialog ends at a `/clear` (`http_server::resume_is_clean`). Which
/// source fired is not recorded anywhere this can read, so `clean` stands in for
/// it: a resume is clean where its persisted dialog ends at a `/clear`, and only
/// a session with no anchor whose row has no persisted dialog either is taken for
/// a fresh conversation. The anchor alone cannot say so, because every
/// `SessionEnd` forgets it, so a `--continue` of a conversation that once exited
/// cleanly carries none. A
/// session the registry reports busy took a prompt since, and one reporting
/// anything else may be parked on a question, which a CLEAN claim would let
/// `idle_close` end.
pub fn replayed_status(activity: Activity, clean: bool) -> Status {
    match activity {
        Activity::Busy => Status::Working,
        Activity::Idle if clean => Status::Idle,
        _ => Status::Done,
    }
}

/// How far before the registry's busy stamp a prompt entry may be dated. A
/// typed prompt was measured stamped 86ms after its session's `statusUpdatedAt`,
/// and a `!` command's `<bash-input>` at the same millisecond, so the slack only
/// has to cover the two being taken by different calls.
const PROMPT_SKEW_MS: i64 = 2_000;

/// How much of a transcript's end is read. Every entry the question is about
/// is newer than the busy stamp, and so sits at the end of the file.
const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;

/// What Claude Code writes as a `user` entry for a `!` shell command and a
/// local slash command: neither is a prompt the agent answers.
const LOCAL_ENTRY_PREFIXES: [&str; 4] = ["<bash-input>", "<bash-stdout>", "<bash-stderr>", "<local-command-"];

/// When the sessions behind `s` were last clean, where every one went busy
/// without a prompt: no transcript entry dated since its busy stamp is anything
/// but a `!` command's or a local command's. The instant is the newest entry
/// dated before the busy stamp across them, else the busy stamp itself.
///
/// A prompt is written to the transcript as it is submitted, while a `!`
/// command's input is written only with its output, once it finishes. So a
/// session restored mid-command shows nothing at all since it went busy, and
/// one that took a prompt shows the prompt. Anything that cannot be read — no
/// stamp, no session id, no transcript — answers `None`, which leaves the row
/// `Done`.
///
/// Two rare cases answer `Some` for a session that did take a prompt, each
/// settled by the turn's own later hook. A prompt submitted while the dashboard
/// was down can be followed, before its first reply, by attachment and
/// api-request lines that fill the whole [`TRANSCRIPT_TAIL_BYTES`] tail, leaving
/// no `user` or `assistant` entry in it. And a prompt typed while a `!` command
/// runs is written only as a content-less `queue-operation` enqueue until the
/// command finishes, an entry kind this does not count.
fn busy_clean_since(s: &LiveSession, now_ms: i64) -> Option<i64> {
    let busy_at = now_ms - s.activity_age_ms?;
    let projects = crate::token_scan::projects_root()?;
    let since = busy_at - PROMPT_SKEW_MS;
    let mut last = None;
    for r in &s.records {
        let tail = read_tail(&find_transcript(&projects, r.session_id.as_deref()?)?)?;
        if prompted_since(&tail, since) {
            return None;
        }
        last = last.max(newest_before(&tail, since));
    }
    (!s.records.is_empty()).then(|| last.unwrap_or(busy_at))
}

/// The transcript of session `sid`, found by its file name rather than by
/// re-deriving Claude Code's project-directory name from the cwd.
fn find_transcript(projects: &Path, sid: &str) -> Option<PathBuf> {
    let file = format!("{sid}.jsonl");
    std::fs::read_dir(projects).ok()?.flatten().map(|d| d.path().join(&file)).find(|p| p.is_file())
}

/// The last `TRANSCRIPT_TAIL_BYTES` of `path`, cut to whole lines.
fn read_tail(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    Some(if start == 0 { text } else { text.split_once('\n').map_or(String::new(), |(_, rest)| rest.to_string()) })
}

/// Whether any `user` or `assistant` entry in `tail` dated at or after
/// `since_ms` is one the agent answers, or one of its answers.
fn prompted_since(tail: &str, since_ms: i64) -> bool {
    tail.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|e| {
        let kind = e.get("type").and_then(|t| t.as_str());
        if !matches!(kind, Some("user" | "assistant")) {
            return false;
        }
        let Some(ts) = e.get("timestamp").and_then(|t| t.as_str()).and_then(crate::token_scan::parse_rfc3339_ms) else { return false };
        if ts < since_ms {
            return false;
        }
        let content = e.pointer("/message/content");
        let text = content.and_then(|c| c.as_str()).or_else(|| content.and_then(|c| c.pointer("/0/text")).and_then(|t| t.as_str()));
        !(kind == Some("user") && text.is_some_and(|t| LOCAL_ENTRY_PREFIXES.iter().any(|p| t.starts_with(p))))
    })
}

/// The newest timestamp of any entry in `tail` dated before `since_ms`.
fn newest_before(tail: &str, since_ms: i64) -> Option<i64> {
    tail.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|e| e.get("timestamp").and_then(|t| t.as_str()).and_then(crate::token_scan::parse_rfc3339_ms))
        .filter(|&ts| ts < since_ms)
        .max()
}

/// Match each live session to the tab showing it, and decide what to restore.
///
/// Pure: the whole judgment, testable without a terminal, a registry or an
/// `AppHandle`. `derive` is the caller's `derive_chat_id` closure (it needs
/// `projects_root`), `anchored` its `ChatIdRegistry` lookup, `down_since` the
/// previous run's last heartbeat and `ends_clean` whether a row's persisted
/// dialog ends at a `/clear`, `None` where the row has none. `busy_clean_since`
/// answers when a busy session was last clean, where its transcript shows no
/// prompt since it went busy (see [`busy_clean_since`]); a CLEAN tab kept
/// through such a busy is dated from that instant.
///
/// A live session is skipped, rather than restored with a fallback, when its tab
/// carries no title this dashboard recognizes — a tab we blanked when the row was
/// removed, one running something other than an agent, one from before this
/// dashboard ever ran. Skipping is what keeps the removal paths and this one from
/// fighting: `terminal_title::sync` blanks the tab of a row that goes away, so the
/// blank is the record that it went. A session that started after `down_since`
/// is the exception: its `SessionStart` reached no listener, so no row of it was
/// ever removed, and it is replayed whatever its tab shows.
///
/// Two tabs deriving one session are only trusted when they agree. They normally
/// do — a split shows the same session twice — but a genuine disagreement means
/// two different conversations under one row id, and picking one of two statuses
/// would be arbitrary in the direction that shows work as attended-to.
pub fn plan(
    live: &[LiveSession],
    tabs: &[TerminalSession],
    rows: &[String],
    now_ms: i64,
    derive: &dyn Fn(&str) -> String,
    anchored: &dyn Fn(&str) -> Option<String>,
    down_since: Option<i64>,
    ends_clean: &dyn Fn(&str) -> Option<bool>,
    busy_clean_since: &dyn Fn(&LiveSession) -> Option<i64>,
) -> Vec<Restorable> {
    let mut out = Vec::new();
    for s in live {
        let id = s.row_id(anchored);
        if rows.contains(&id) {
            continue;
        }
        if missed_start(s, down_since) {
            let status = replayed_status(s.activity, ends_clean(&id).unwrap_or(!s.known_to(anchored)));
            out.push(Restorable {
                id,
                status,
                read: false,
                state_entered_at: entered_at(s, status, now_ms),
                members: s.records.clone(),
                cwd: s.cwd.clone(),
                evidence: Evidence::MissedStart,
            });
            continue;
        }
        // A session this dashboard has never processed an event for is one whose
        // tab it never titled, so the glyph sitting there describes some earlier
        // conversation. See `LiveSession::known_to`.
        if !s.known_to(anchored) {
            continue;
        }
        let Some((from_title, read)) = title_status(&s.chat_id, tabs, derive) else { continue };
        let Some((status, clean_since)) = restored_status(from_title, s.activity, &|| busy_clean_since(s)) else { continue };
        out.push(Restorable {
            id,
            status,
            // A CLEAN tab degraded to `Done` held nothing unread when the glyph
            // was written; claiming unread would raise attention after every
            // restart for a session the user had cleared.
            read: read || from_title == Status::Idle,
            state_entered_at: clean_since.unwrap_or_else(|| entered_at(s, status, now_ms)),
            members: s.records.clone(),
            cwd: s.cwd.clone(),
            evidence: Evidence::TabTitle,
        });
    }
    out
}

/// When the restored status began.
///
/// The registry stamps `statusUpdatedAt` when a turn settles, which is the
/// instant the status began. `now` would be a fabricated age, and age is read in
/// three places at once: the widget's elapsed clock, `/api/agents`'
/// `status_age_ms`, whose purpose is letting a caller weigh how old a reading
/// is, and the notifier's time-in-state. A CLEAN row is dated from the record's
/// last write instead: a `/clear` rewrites the record without moving
/// `statusUpdatedAt`, which would otherwise date it from the turn before the
/// clear and let `idle_close` count its hour from there.
fn entered_at(s: &LiveSession, status: Status, now_ms: i64) -> i64 {
    if status == Status::Idle { s.record_age_ms } else { s.activity_age_ms }.map_or(now_ms, |age| now_ms - age)
}

/// The status the tabs showing `chat_id` agree on, and whether they agree it was
/// read; `None` when they disagree or none of them answers.
///
/// Both halves must match for a reading to stand. A split that shows `🟢 dash`
/// beside `⚪ dash` is two tabs disagreeing about whether the row has been seen,
/// and the safe reading of a disagreement is neither — refusing leaves the row
/// out of the restore entirely, where taking the read one would hide work.
fn title_status(chat_id: &str, tabs: &[TerminalSession], derive: &dyn Fn(&str) -> String) -> Option<(Status, bool)> {
    let mut found: Option<(Status, bool)> = None;
    for tab in tabs {
        let Some(cwd) = tab.cwd.as_deref() else { continue };
        if derive(cwd) != chat_id {
            continue;
        }
        let Some(reading) = tab.title.as_deref().and_then(crate::terminal_title::parse_title) else { continue };
        // A tab wearing `terminal_title::REMOTE_BADGE` renders a session on
        // another machine, so the status it shows is that machine's and the row
        // behind it is a synced one, which arrives over sync rather than being
        // restored here. Restoring from it would mint a *local* row for an agent
        // this machine never ran — and with the same project checked out on both,
        // under an id a live local session may already hold.
        if reading.remote {
            continue;
        }
        let seen = match reading.glyph {
            Glyph::Status { status, read } => (status, read),
            // A controlled session's tab names no status. `Working` is the one
            // reading `restored_status` never takes at its word: it survives only
            // where the registry reports a turn running and otherwise settles to
            // `Done`, the sink that claims nothing, so the registry decides. The
            // row comes back controlled from the persisted mark either way.
            Glyph::Controlled => (Status::Working, false),
        };
        match found {
            Some(prev) if prev != seen => return None,
            _ => found = Some(seen),
        }
    }
    found
}

/// What one pass concluded, and therefore whether to run another.
///
/// The distinction is only ever *did both oracles answer*, never *did anything
/// get restored*: a pass that answers "nothing here is restorable" is a complete
/// answer and retrying it would ask the same question forever.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// Both sources answered. This run is over, whatever the answer was.
    Answered,
    /// The terminal or the registry could not be asked — the login race, most
    /// likely, since both start alongside the dashboard in no fixed order.
    Unanswered,
    /// The feature is off, or its state is not up yet. Nothing to wait for.
    Skip,
}

/// Restore what can be restored, retrying only while something has yet to answer.
///
/// A no-op where no terminal adapter exists — Linux, which means a row there
/// stays absent until its session next acts. That is the honest gap rather than a
/// guess: the registry alone would say a session is alive without being able to
/// say anything about what it is doing, and `Idle` for a blocked agent is a wrong
/// claim, not a missing one.
///
/// Its own adapter instance rather than sharing `attention`'s: listing tabs holds
/// no state, the two run on different threads, and sharing a
/// `&mut dyn TerminalAdapter` between them would buy a lock for nothing.
pub fn spawn(app: AppHandle) {
    let Some(adapter) = crate::terminals::for_platform(&app) else {
        tracing::info!("no terminal adapter on this platform; sessions are not restored after a restart");
        return;
    };
    std::thread::spawn(move || {
        for attempt in 1..=MAX_ATTEMPTS {
            match tick(&app, adapter.as_ref()) {
                Pass::Answered => return,
                Pass::Skip if attempt == 1 => return, // the feature is off; nothing will change it before the next start
                _ => std::thread::sleep(std::time::Duration::from_millis(RETRY_MS)),
            }
        }
        // Reported rather than dropped: a machine whose terminal never answered
        // still shows every session on its next hook event, but the *reason* the
        // widget came up blank is not otherwise recoverable from the log.
        tracing::warn!(
            terminal = adapter.name(),
            attempts = MAX_ATTEMPTS,
            "gave up restoring sessions; the terminal or the session registry never answered. Rows will appear as each session next acts"
        );
    });
}

/// One pass.
fn tick(app: &AppHandle, adapter: &dyn crate::terminals::TerminalAdapter) -> Pass {
    let terminal = adapter.name();
    let Some(cfg_state) = app.try_state::<ConfigState>() else { return Pass::Unanswered };
    let cfg = cfg_state.snapshot();
    if !cfg.restore_sessions {
        return Pass::Skip;
    }
    let (Some(state), Some(registry)) = (app.try_state::<AppState>(), app.try_state::<SessionRegistry>()) else { return Pass::Unanswered };
    let now = now_ms();
    let root = cfg.projects_root.clone();
    let anchor_store = app.try_state::<crate::chat_id_registry::ChatIdRegistry>();
    let anchored = |sid: &str| anchor_store.as_ref().and_then(|r| r.anchored(sid));
    let derive = |cwd: &str| crate::adapters::claude::derive_chat_id(Some(cwd), root.as_deref());
    let down_since = app.try_state::<crate::alive_stamp::AliveStamp>().and_then(|a| a.previous());
    let history = app.try_state::<crate::prompt_history::PromptHistoryStore>();
    let ends_clean = |id: &str| history.as_ref().and_then(|h| h.get(id)).map(|p| crate::state::ends_with_clear_boundary(&p.dialog));

    // Unreadable is not empty. `None` here means the registry directory could not
    // be read, which says nothing about what is running; treating it as "nothing
    // is alive" would be a check that never ran reading as one that passed.
    let Some(live) = registry.live_sessions(root.as_deref(), now) else {
        tracing::debug!(decision = "restore_scan", terminal, outcome = "registry_unreadable", "the session registry could not be read");
        return Pass::Unanswered;
    };
    let rows: Vec<String> = state.snapshot().into_iter().map(|s| s.id).collect();
    if !gap_exists(&live, &rows, &anchored, down_since) {
        // A complete answer, not a deferral: every live session this dashboard
        // knows already has a row, so there is nothing a later attempt could add.
        tracing::debug!(decision = "restore_scan", terminal, outcome = "no_gap", live = live.len(), rows = rows.len(), "every live session already has a row");
        return Pass::Answered;
    }
    // With titling off the tabs are not read at all, because the tab title is
    // where a row's status survives this process: nothing has been writing them
    // and, worse, nothing is *blanking* them either, since `terminal_title::sync`
    // returns before its removal sweep. The glyphs then freeze at whatever was
    // last written while it was on, and restoring from them would resurrect a
    // status that is arbitrarily old and a row that may have been deliberately
    // removed. A missed start needs no title, so it is restored either way, and
    // before the terminal answers, which a retry then waits for.
    let tabs = if cfg.terminal_titles { adapter.sessions() } else { Some(Vec::new()) };
    if tabs.is_none() {
        tracing::debug!(decision = "restore_scan", terminal, outcome = "no_answer", live = live.len(), rows = rows.len(), "the terminal could not be asked what it is showing");
    }

    let plan = plan(&live, tabs.as_deref().unwrap_or_default(), &rows, now, &derive, &anchored, down_since, &ends_clean, &|s| busy_clean_since(s, now));
    let mut restored = 0;
    for r in &plan {
        let input = SetInput {
            id: r.id.clone(),
            status: r.status,
            // No label: one was never observed, and `label_policy` has nothing to
            // select from. `AgentSession::row_line` already falls back to the last
            // task in the restored dialog, which is a thing that was actually said.
            label: None,
            source: None,
            model: None,
            input_tokens: None,
            reported_window: None,
            dialog_entry: None,
            waiting_backstop_armed: false,
            turn_begun_by: None,
            delegated_task: None,
            message_line: None,
            message_is_reply: None,
        };
        // Whatever was persisted for this row: its dialog, its originating prompt
        // and its task clock. Nothing here is a guess — it is what the row held
        // when it was last written out, and `apply_set`'s separator rule applies
        // to it exactly as it does on the hook path.
        let persisted = history.as_ref().and_then(|h| h.get(&r.id));
        let dialog_entries = persisted.as_ref().map_or(0, |p| p.dialog.len());
        // The row and its members land as a unit against a hook event for it.
        let row_lock = app.try_state::<crate::commands::RowLocks>().map(|locks| locks.row(&r.id));
        let _row_guard = row_lock.as_deref().map(crate::commands::RowLocks::hold);
        if !state.restore_row(input, r.read, r.state_entered_at, now, persisted) {
            continue; // a hook event created it between the snapshot and here
        }
        // Whose worker the row is, as a hook event would have stamped it, so a
        // worktree's restored row is drawn under its main checkout's at once.
        state.set_worker_of(&r.id, crate::worktrees::worker_of(&r.cwd, &r.id, root.as_deref()));
        // Give the reaper the pids it would otherwise never learn for this row.
        // Without them a restored row is the one thing the reaper exists to
        // prevent: a session that exits without a `SessionEnd`, stranded forever.
        if let Some(members) = app.try_state::<crate::membership::Members>() {
            members.seed(&r.id, &r.members, now);
        }
        // And give `terminal_title` a console candidate, so the blank it writes
        // when a row goes away can still reach the tab. Its own resolver prefers
        // the registry and only falls back to this chain, which is exactly the
        // case that matters here: once the process is gone the registry has no
        // answer, and without a candidate the tab would keep the last glyph this
        // dashboard wrote — the stale-title state this whole module exists to
        // read, left behind by it. Only for a row with one session behind it,
        // since with two this pid's tab may be the other conversation's.
        if let [only] = r.members.as_slice() {
            if let Some(titles) = app.try_state::<crate::terminal_title::TerminalTitles>() {
                titles.register(&r.id, &[only.pid]);
            }
        }
        restored += 1;
        tracing::debug!(
            chat_id = %r.id,
            decision = "restore_row",
            terminal,
            status = ?r.status,
            age_ms = now - r.state_entered_at,
            members = r.members.len(),
            dialog_entries,
            reason = match r.evidence {
                Evidence::TabTitle => "a live session with no row; status read back from the tab title this dashboard last wrote",
                Evidence::MissedStart => "a live session with no row that started while the dashboard was down; its SessionStart is replayed",
            },
            "decision"
        );
    }
    // Logged on every pass that got as far as asking, including the ones
    // restoring nothing: a sensor whose success and whose total failure are both
    // silent cannot be told apart from one that never ran.
    tracing::debug!(
        decision = "restore_scan",
        terminal,
        outcome = if restored > 0 { "restored" } else { "nothing_restorable" },
        live = live.len(),
        rows = rows.len(),
        tabs = tabs.as_ref().map_or(0, Vec::len),
        planned = plan.len(),
        restored,
        "session restore pass"
    );
    if restored > 0 {
        crate::commands::emit_sessions_updated(app);
    }
    if tabs.is_none() {
        return Pass::Unanswered;
    }
    // Both sources answered, so this run is over even when nothing was
    // restorable: the reasons a session is skipped — no title we recognize, never
    // seen by this dashboard — are not ones another attempt would change.
    Pass::Answered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(chat_id: &str, activity: Activity, age_ms: Option<i64>) -> LiveSession {
        LiveSession {
            chat_id: chat_id.into(),
            name: Some(chat_id.into()),
            activity,
            activity_age_ms: age_ms,
            record_age_ms: age_ms,
            records: vec![RecordKey { pid: 4_242, session_id: Some(format!("sid-{chat_id}")) }],
            newest_start_ms: Some(1_000),
            cwd: String::new(),
        }
    }

    fn tab(cwd: &str, title: Option<&str>) -> TerminalSession {
        TerminalSession { cwd: Some(cwd.into()), title: title.map(str::to_string) }
    }

    fn derive(cwd: &str) -> String {
        cwd.rsplit('/').next().unwrap_or(cwd).to_string()
    }

    /// Every session in these tests is one this dashboard has seen — the ordinary
    /// case, and what `known_to` is checking. `sid-<chat_id>` matches the id
    /// [`live`] puts on each fixture.
    fn seen(sid: &str) -> Option<String> {
        sid.strip_prefix("sid-").map(str::to_string)
    }

    fn no_anchor(_: &str) -> Option<String> {
        None
    }

    /// The previous run's last heartbeat. Later than every fixture's start, so
    /// only a test that moves a start past it exercises the missed-start path.
    const STAMP: i64 = 5_000;

    /// No row has a persisted dialog.
    fn never_clean(_: &str) -> Option<bool> {
        None
    }

    fn never() -> Option<i64> {
        None
    }

    /// A session whose process started after [`STAMP`], while the dashboard was down.
    fn started_while_down(chat_id: &str, activity: Activity) -> LiveSession {
        LiveSession { newest_start_ms: Some(STAMP + 1), ..live(chat_id, activity, Some(10)) }
    }

    fn planned(live: &[LiveSession], tabs: &[TerminalSession], rows: &[String]) -> Vec<Restorable> {
        plan(live, tabs, rows, 10_000, &derive, &seen, Some(STAMP), &never_clean, &|_| None)
    }

    #[test]
    fn a_live_session_with_no_row_is_restored_at_the_status_its_tab_holds() {
        // The motivating case: an agent parked on a question, invisible in the
        // widget because a row is only ever created by a hook event.
        let out = planned(&[live("what-is-next", Activity::Idle, Some(3_000))], &[tab("/p/what-is-next", Some("✋ what-is-next"))], &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "what-is-next");
        assert_eq!(out[0].status, Status::Blocked);
        assert_eq!(out[0].state_entered_at, 7_000, "the registry's own stamp, not now");
        assert_eq!(out[0].members, vec![RecordKey { pid: 4_242, session_id: Some("sid-what-is-next".into()) }]);
    }

    #[test]
    fn a_session_that_already_has_a_row_is_left_alone() {
        let out = planned(&[live("dash", Activity::Busy, Some(10))], &[tab("/p/dash", Some("🔵 dash"))], &["dash".to_string()]);
        assert!(out.is_empty());
    }

    #[test]
    fn a_tab_with_no_title_we_wrote_is_skipped_rather_than_guessed_at() {
        // This is also the anti-resurrection guard: `terminal_title::sync` blanks
        // the tab of a row that was removed, so the blank *is* the record that it
        // went, and a restore that fell back to a default status would undo every
        // `/clear` and every reap.
        for title in [None, Some(""), Some("~/p/dash — zsh"), Some("dash")] {
            assert!(planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", title)], &[]).is_empty(), "{title:?}");
        }
    }

    #[test]
    fn a_live_session_with_no_tab_at_all_is_skipped() {
        // Verified live: one interactive session had no agterm tab. Nothing about
        // it is known beyond "alive", and `Idle` for an agent that may be blocked
        // is a wrong claim rather than a missing one.
        assert!(planned(&[live("headless", Activity::Idle, Some(10))], &[], &[]).is_empty());
    }

    #[test]
    fn working_survives_only_while_the_registry_agrees_a_turn_is_running() {
        // The glyph is as stale as the downtime, which is unbounded. A phantom
        // `Working` row holds off system sleep via `lid_awake` and reads blue
        // forever here and on every synced peer.
        assert_eq!(restored_status(Status::Working, Activity::Busy, &never), Some((Status::Working, None)));
        assert_eq!(restored_status(Status::Working, Activity::Idle, &never), Some((Status::Done, None)), "a stale WORK degrades to the neutral sink, never to a clean claim");
        assert_eq!(restored_status(Status::Working, Activity::Unknown, &never), Some((Status::Done, None)));
        assert_eq!(restored_status(Status::Waiting, Activity::Busy, &never), Some((Status::Waiting, None)));
        assert_eq!(restored_status(Status::Waiting, Activity::Idle, &never), Some((Status::Done, None)));
    }

    #[test]
    fn a_settled_status_is_taken_from_the_tab_whatever_the_registry_says() {
        // `Activity` is idle/busy only and is deliberately never mapped onto a
        // `Status`: it cannot express any of these, so it gets no vote on them.
        for status in [Status::Blocked, Status::Done, Status::Error] {
            for activity in [Activity::Idle, Activity::Busy, Activity::Unknown] {
                assert_eq!(restored_status(status, activity, &never), Some((status, None)), "{status:?} / {activity:?}");
            }
        }
    }

    #[test]
    fn a_clean_row_is_dated_from_the_records_last_write_not_its_last_status_change() {
        // A `/clear` an hour after the turn ended rewrites the record and leaves
        // `statusUpdatedAt` at the turn's end; dating from that would let
        // `idle_close` close a session cleared minutes ago.
        let mut cleared = live("scratch", Activity::Idle, Some(3_600_000));
        cleared.record_age_ms = Some(120_000);
        let out = planned(&[cleared], &[tab("/p/scratch", Some("⚫ scratch"))], &[]);
        assert_eq!(out[0].state_entered_at, 10_000 - 120_000);
        // Every other status keeps the status stamp, which is when it began.
        let mut done = live("web", Activity::Idle, Some(3_600_000));
        done.record_age_ms = Some(120_000);
        let out = planned(&[done], &[tab("/p/web", Some("⚪ web"))], &[]);
        assert_eq!(out[0].state_entered_at, 10_000 - 3_600_000);
    }

    #[test]
    fn a_clean_tab_comes_back_clean_only_where_the_registry_says_idle() {
        // The row is what `idle_close` acts on, so a session left CLEAN across a
        // restart must come back as one, or it would never be closed.
        assert_eq!(restored_status(Status::Idle, Activity::Idle, &never), Some((Status::Idle, None)));
        // A prompt submitted while the dashboard was down — running, or parked on
        // a question (`waiting`, which parses as Unknown): claiming CLEAN would let
        // `idle_close` end it.
        for activity in [Activity::Busy, Activity::Unknown] {
            assert_eq!(restored_status(Status::Idle, activity, &never), Some((Status::Done, None)), "{activity:?}");
        }
        let out = planned(&[live("scratch", Activity::Busy, Some(10))], &[tab("/p/scratch", Some("⚫ scratch"))], &[]);
        assert!(out[0].status == Status::Done && out[0].read, "a cleared session comes back read, not asking for attention");
        assert_eq!(planned(&[live("scratch", Activity::Idle, Some(10))], &[tab("/p/scratch", Some("⚫ scratch"))], &[]).len(), 1);
    }

    #[test]
    fn a_clean_tab_stays_clean_through_a_shell_command_that_took_no_prompt() {
        // `!deploy` restarts the dashboard while the command still holds the
        // session busy; no prompt arrived, so the CLEAN claim still holds.
        assert_eq!(restored_status(Status::Idle, Activity::Busy, &|| Some(4_000)), Some((Status::Idle, Some(4_000))));
        // Only a busy session is asked: a `waiting` one may be parked on a question.
        assert_eq!(restored_status(Status::Idle, Activity::Unknown, &|| Some(4_000)), Some((Status::Done, None)));
        // And no other glyph is changed by it.
        assert_eq!(restored_status(Status::Done, Activity::Busy, &|| Some(4_000)), Some((Status::Done, None)));
        let out = plan(&[live("scratch", Activity::Busy, Some(10))], &[tab("/p/scratch", Some("⚫ scratch"))], &[], 10_000, &derive, &seen, Some(STAMP), &never_clean, &|_| Some(4_000));
        assert_eq!(out[0].status, Status::Idle);
        assert_eq!(out[0].state_entered_at, 4_000, "dated from when it was last clean, not from the command's start");
    }

    #[test]
    fn a_transcript_counts_prompts_since_the_busy_stamp_and_not_shell_commands() {
        let entry = |kind: &str, ts: &str, content: &str| format!(r#"{{"type":"{kind}","timestamp":"{ts}","message":{{"role":"{kind}","content":{content}}}}}"#);
        let since = crate::token_scan::parse_rfc3339_ms("2026-11-11T22:22:09.000Z").unwrap();
        let clear = entry("user", "2026-11-11T22:09:49.036Z", r#""<command-name>/clear</command-name>""#);
        let bash = entry("user", "2026-11-11T22:22:09.945Z", r#""<bash-input>deploy</bash-input>""#);
        let stdout = entry("user", "2026-11-11T22:23:23.965Z", r#""<bash-stdout>Done.</bash-stdout><bash-stderr></bash-stderr>""#);
        let caveat = entry("user", "2026-11-11T22:23:23.965Z", r#""<local-command-caveat>The command below</local-command-caveat>""#);
        let prompt = entry("user", "2026-11-11T22:22:10.033Z", r#""fix the restore""#);
        let block_prompt = entry("user", "2026-11-11T22:22:10.033Z", r#"[{"type":"text","text":"fix the restore"}]"#);
        let reply = entry("assistant", "2026-11-11T22:22:12.000Z", r#"[{"type":"text","text":"On it."}]"#);
        let meta = r#"{"type":"file-history-snapshot","timestamp":"2026-11-11T22:22:11.000Z"}"#.to_string();
        let lines = |ls: &[&String]| ls.iter().map(|l| l.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!prompted_since(&lines(&[&clear, &meta]), since), "nothing written since the session went busy");
        assert!(!prompted_since(&lines(&[&clear, &caveat, &bash, &stdout]), since), "a finished shell command is no prompt");
        assert!(prompted_since(&lines(&[&clear, &prompt]), since));
        assert!(prompted_since(&lines(&[&clear, &block_prompt]), since));
        assert!(prompted_since(&lines(&[&clear, &reply]), since), "a reply means a prompt was taken");
        assert!(!prompted_since(&lines(&[&prompt]), since + 60_000), "a prompt older than the busy stamp is the turn before it");
        let cleared_at = crate::token_scan::parse_rfc3339_ms("2026-11-11T22:09:49.036Z");
        assert_eq!(newest_before(&lines(&[&clear, &meta, &bash, &stdout]), since), cleared_at, "the last entry before the command is when it was last clean");
        assert_eq!(newest_before(&lines(&[&bash, &stdout]), since), None);
    }

    #[test]
    fn a_read_finished_row_comes_back_read_and_an_unread_one_comes_back_asking() {
        // The round-trip that makes `attended_at` not need persisting: titles are
        // written from `display_snapshot`, i.e. after `stamp_read`, so which of
        // the two glyphs the tab is holding already answers it.
        let out = planned(&[live("agterm", Activity::Idle, Some(10))], &[tab("/p/agterm", Some("🟢 agterm"))], &[]);
        assert_eq!((out[0].status, out[0].read), (Status::Done, false), "unread");
        let out = planned(&[live("printlab", Activity::Idle, Some(10))], &[tab("/p/printlab", Some("⚪ printlab"))], &[]);
        assert_eq!((out[0].status, out[0].read), (Status::Done, true), "read before the restart");
    }

    #[test]
    fn two_tabs_disagreeing_about_read_restore_nothing() {
        // A split showing one session twice can disagree about the read half just
        // as it can about the status. Taking the read one would hide work, so a
        // disagreement is refused exactly as a status disagreement is.
        let split = |a, b| planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", Some(a)), tab("/p/dash", Some(b))], &[]);
        assert!(split("🟢 dash", "⚪ dash").is_empty());
    }

    #[test]
    fn a_tab_rendering_another_machines_session_restores_nothing() {
        // A tab wearing the remote badge is an SSH or tmux attach: the status on
        // it is the far machine's, and the row behind it arrives over sync.
        // Restoring from it would mint a *local* row for an agent this machine
        // never ran — under an id a live local session may already hold, since
        // the same project is routinely checked out on both.
        let badged = format!("{} 🟢 dash", crate::terminal_title::REMOTE_BADGE);
        assert!(planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", Some(&badged))], &[]).is_empty());
        // And it cannot be rescued by a sibling tab that *is* ours: the badged
        // reading is dropped, so the local tab answers alone.
        let out = planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", Some(&badged)), tab("/p/dash", Some("⚪ dash"))], &[]);
        assert_eq!(out.len(), 1);
        assert!(out[0].read, "the local tab is the only reading, and it stands");
    }

    #[test]
    fn a_controlled_tab_restores_from_what_the_registry_reports() {
        // The tab names no status, so the registry decides: a turn running stays
        // `Working`, anything else settles to the claim-free `Done`, unread.
        let title = format!("{} dash", crate::terminal_title::CONTROLLED_GLYPH);
        let busy = planned(&[live("dash", Activity::Busy, Some(10))], &[tab("/p/dash", Some(&title))], &[]);
        assert_eq!((busy[0].status, busy[0].read), (Status::Working, false));
        let idle = planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", Some(&title))], &[]);
        assert_eq!((idle[0].status, idle[0].read), (Status::Done, false));
    }

    #[test]
    fn a_title_carrying_context_and_drift_suffixes_still_reads_its_status() {
        let out = planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", Some("✋ dash [62%] ⚠"))], &[]);
        assert_eq!(out[0].status, Status::Blocked);
    }

    #[test]
    fn a_collapsed_row_is_restored_with_every_record_as_a_member() {
        // Two sessions in one directory (a `--fork-session --resume` migration).
        // Both become members, so either one's death is judged on its own; which
        // of them is main is `membership::RowMembers::seed`'s to decide (none).
        let mut s = live("what-is-next", Activity::Idle, Some(10));
        s.records.push(RecordKey { pid: 5_151, session_id: Some("sid-fork".into()) });
        let out = planned(&[s], &[tab("/p/what-is-next", Some("✋ what-is-next"))], &[]);
        assert_eq!(out[0].members.iter().map(|r| r.pid).collect::<Vec<_>>(), vec![4_242, 5_151]);
    }

    #[test]
    fn two_tabs_on_one_session_are_trusted_only_when_they_agree() {
        let both = |a, b| planned(&[live("dash", Activity::Idle, Some(10))], &[tab("/p/dash", Some(a)), tab("/p/dash", Some(b))], &[]);
        assert_eq!(both("🟢 dash", "🟢 dash")[0].status, Status::Done, "a split shows one session twice");
        assert!(both("🟢 dash", "✋ dash").is_empty(), "two statuses, and picking one would be arbitrary");
    }

    #[test]
    fn an_anchored_session_rejoins_its_own_row_rather_than_forking_a_second() {
        // A session that has `cd`-ed derives another row's id from its cwd. Under
        // the raw derivation this would create a second row for the conversation
        // and seed the session's pid there, and its next hook event would follow
        // that pid, splitting the conversation across two rows.
        let anchored = |sid: &str| (sid == "sid-src-tauri").then(|| "dash".to_string());
        let out = plan(&[live("src-tauri", Activity::Idle, Some(10))], &[tab("/p/src-tauri", Some("🟢 dash"))], &[], 10_000, &derive, &anchored, Some(STAMP), &never_clean, &|_| None);
        assert_eq!(out[0].id, "dash");
        let none = plan(&[live("src-tauri", Activity::Idle, Some(10))], &[tab("/p/src-tauri", Some("🟢 dash"))], &["dash".to_string()], 10_000, &derive, &anchored, Some(STAMP), &never_clean, &|_| None);
        assert!(none.is_empty(), "and it is then seen to already have one");
    }

    #[test]
    fn a_session_with_no_status_stamp_is_credited_to_now() {
        // Not backdated to the epoch, which would read as an infinitely old
        // status and trip every age-based reader at once.
        let out = planned(&[live("dash", Activity::Idle, None)], &[tab("/p/dash", Some("🟢 dash"))], &[]);
        assert_eq!(out[0].state_entered_at, 10_000);
    }

    #[test]
    fn nothing_is_asked_of_the_terminal_while_every_live_session_has_a_row() {
        // The steady state, and what the machine looks like for most of the day.
        let live = vec![live("a", Activity::Idle, Some(10)), live("b", Activity::Busy, Some(10))];
        assert!(!gap_exists(&live, &["a".to_string(), "b".to_string()], &seen, Some(STAMP)));
        assert!(gap_exists(&live, &["a".to_string()], &seen, Some(STAMP)));
        assert!(!gap_exists(&[], &[], &seen, Some(STAMP)), "nothing running");
        assert!(!gap_exists(&[], &["stale".to_string()], &seen, Some(STAMP)), "a row with no live session is not this module's business");
    }

    #[test]
    fn only_an_unanswered_pass_is_worth_retrying() {
        // The rule the whole shape rests on: retry while something has yet to
        // answer, stop once both have. `Answered` must not be conditioned on
        // anything having been *restored*, or a machine with a permanently
        // unrestorable session would retry forever — which is the poll this
        // replaced, wearing a bound.
        assert_eq!(Pass::Answered, Pass::Answered);
        assert_ne!(Pass::Answered, Pass::Unanswered);
        assert_ne!(Pass::Skip, Pass::Unanswered);
    }

    #[test]
    fn nothing_restorable_is_still_a_complete_answer() {
        // Both sources answered and the plan is empty, because the only live
        // session has no title we wrote. Waiting cannot change that: a title
        // appears only when the dashboard writes one, and writing one needs a row.
        let live = [live("dash", Activity::Idle, Some(10))];
        assert!(planned(&live, &[tab("/p/dash", None)], &[]).is_empty());
        // And the gap is still open, so a design that retried "until the gap
        // closes" rather than "until both answered" would never stop here.
        assert!(gap_exists(&live, &[], &seen, Some(STAMP)));
    }

    #[test]
    fn a_session_this_dashboard_has_never_seen_is_neither_restored_nor_polled_for() {
        // Nothing rewrites a tab title while the dashboard is down, so a tab can
        // carry a `✋` from a conversation that ended days ago while a brand-new
        // session runs in it. Restoring that glyph would assert a question nobody
        // asked — and it is the *only* case where the tab's status and the live
        // session are unrelated, because a session we have seen is one we titled
        // that tab for.
        let live = [live("dash", Activity::Idle, Some(10))];
        let tabs = [tab("/p/dash", Some("✋ dash"))];
        assert!(plan(&live, &tabs, &[], 10_000, &derive, &no_anchor, Some(STAMP), &never_clean, &|_| None).is_empty());
        // And the gate agrees, so an unknown session does not keep the terminal
        // being asked every tick for something that will never be restored.
        assert!(!gap_exists(&live, &[], &no_anchor, Some(STAMP)));
        // The same session, once seen, restores normally.
        assert_eq!(planned(&live, &tabs, &[])[0].status, Status::Blocked);
        assert!(gap_exists(&live, &[], &seen, Some(STAMP)));
    }

    #[test]
    fn one_anchored_session_id_vouches_for_a_collapsed_row() {
        // Measured live: a fork migration left two sessions in one directory, one
        // of them never seen by this dashboard. The row is still ours.
        let only_second = |sid: &str| (sid == "sid-b").then(|| "what-is-next".to_string());
        let mut s = live("what-is-next", Activity::Idle, Some(10));
        s.records = vec![RecordKey { pid: 1, session_id: Some("sid-unknown".into()) }, RecordKey { pid: 2, session_id: Some("sid-b".into()) }];
        assert!(s.known_to(&only_second));
        assert_eq!(plan(&[s], &[tab("/p/what-is-next", Some("✋ what-is-next"))], &[], 10_000, &derive, &only_second, Some(STAMP), &never_clean, &|_| None).len(), 1);
    }

    #[test]
    fn a_session_started_while_the_dashboard_was_down_is_restored_without_a_title() {
        // Measured after a Windows reboot: every console, and every title on it,
        // was gone, and the terminal started four sessions a minute before the
        // dashboard came up.
        let out = planned(&[started_while_down("toolbox", Activity::Idle)], &[tab("/p/toolbox", None)], &[]);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].status, out[0].read, out[0].evidence), (Status::Done, false, Evidence::MissedStart), "a resume settles Done, as the hook path does");
        // No tab at all is the same: the title is not the evidence here.
        assert_eq!(planned(&[started_while_down("toolbox", Activity::Idle)], &[], &[]).len(), 1);
    }

    #[test]
    fn a_missed_start_outranks_the_glyph_an_earlier_process_left() {
        // The glyph describes the process that ran before the downtime; the
        // missed `SessionStart` would have replaced it.
        let out = planned(&[started_while_down("dash", Activity::Idle)], &[tab("/p/dash", Some("✋ dash"))], &[]);
        assert_eq!(out[0].status, Status::Done);
    }

    #[test]
    fn a_replayed_start_is_clean_only_where_the_hook_path_would_say_so() {
        assert_eq!(replayed_status(Activity::Idle, true), Status::Idle);
        assert_eq!(replayed_status(Activity::Idle, false), Status::Done);
        assert_eq!(replayed_status(Activity::Busy, true), Status::Working, "a prompt arrived since");
        assert_eq!(replayed_status(Activity::Unknown, true), Status::Done, "possibly parked on a question");
        // A seen session whose dialog ends at a `/clear` resumes clean.
        let out = plan(&[started_while_down("dash", Activity::Idle)], &[], &[], 10_000, &derive, &seen, Some(STAMP), &|id| Some(id == "dash"), &|_| None);
        assert_eq!(out[0].status, Status::Idle);
        // An unanchored id whose row has no dialog is a fresh conversation, which `startup` settles clean.
        let out = plan(&[started_while_down("dash", Activity::Idle)], &[], &[], 10_000, &derive, &no_anchor, Some(STAMP), &never_clean, &|_| None);
        assert_eq!(out[0].status, Status::Idle);
        // An unanchored id whose row has a dialog is a `--continue` after a
        // `SessionEnd` forgot the anchor, and resumes `Done` like any resume.
        let out = plan(&[started_while_down("dash", Activity::Idle)], &[], &[], 10_000, &derive, &no_anchor, Some(STAMP), &|_| Some(false), &|_| None);
        assert_eq!(out[0].status, Status::Done);
    }

    #[test]
    fn a_missed_start_needs_both_instants() {
        // Without the previous run's stamp, or without the record's start, the
        // downtime cannot be placed, and the title rule alone applies.
        let s = started_while_down("dash", Activity::Idle);
        assert!(plan(std::slice::from_ref(&s), &[], &[], 10_000, &derive, &seen, None, &never_clean, &|_| None).is_empty());
        let unstamped = LiveSession { newest_start_ms: None, ..s };
        assert!(planned(&[unstamped], &[], &[]).is_empty());
    }

    #[test]
    fn a_missed_start_opens_the_gap_even_for_a_session_never_seen() {
        let s = [started_while_down("fresh", Activity::Idle)];
        assert!(gap_exists(&s, &[], &no_anchor, Some(STAMP)));
        assert!(!gap_exists(&s, &["fresh".to_string()], &no_anchor, Some(STAMP)), "and closes once it has a row");
        assert!(planned(&s, &[], &["fresh".to_string()]).is_empty());
    }

    #[test]
    fn the_gap_check_resolves_anchors_too() {
        // Otherwise a `cd`-ed session with a perfectly good row would look missing
        // on every tick, and the terminal would be asked forever.
        let anchored = |sid: &str| (sid == "sid-src-tauri").then(|| "dash".to_string());
        assert!(!gap_exists(&[live("src-tauri", Activity::Idle, Some(10))], &["dash".to_string()], &anchored, Some(STAMP)));
    }
}
