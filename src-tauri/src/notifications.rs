use async_trait::async_trait;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager};

use crate::config::{ConfigState, StateNotify};
use crate::custom_names::CustomNamesStore;
use crate::membership::Members;
use crate::state::{AgentSession, AppState, Attention, DialogRole, Status};
use crate::telegram::{SyncOutcome, TelegramNotifier};
use crate::usage_limits::{UsageLimitsState, UsageStatus};

/// Upper bound on the reading-time delay [`reading_time_ms`] can add to a
/// notification window, so an enormous message can't defer an actionable ping
/// indefinitely. Sits comfortably above a realistic full-page answer (~3.5k
/// chars at the default pace) so it bounds runaway walls of text without
/// clipping the very case the reading delay exists to cover.
const READING_CAP_MS: u64 = 360_000;

#[derive(Clone, Debug)]
pub struct Outstanding {
    pub handle: String,
    pub for_status: Status,
}

/// A failed notification send, tagged with whether the message might already
/// have reached the channel — the signal [`reconcile`]'s retry backoff keys on
/// to keep a network outage from multiplying duplicate pings.
#[derive(Debug)]
pub struct SendError {
    /// A post-connect read timeout: the channel may have received the message
    /// and only the ACK was lost, so retrying immediately risks a duplicate the
    /// channel gives no way to dedupe. `false` for a connect error / API
    /// rejection / disabled, where the message definitely didn't land and a
    /// prompt retry is duplicate-free.
    pub maybe_delivered: bool,
    pub source: anyhow::Error,
}

/// After a send that *might* already have been delivered (a read timeout — see
/// [`SendError::maybe_delivered`]), how long to hold before retrying that
/// session's ping. Immediately retrying an ambiguous timeout is what turned a
/// ~4-min Telegram outage into six duplicate pings: each attempt reached
/// Telegram and delivered, but the lost ACK read as failure and the next tick
/// resent. Holding collapses a sustained outage to ~1 retry while staying
/// at-least-once (a genuinely-undelivered ping still lands, just later). The
/// value is generous because a maybe-delivered ping most likely already
/// arrived, so waiting costs nothing in the common case — only a true loss
/// pays it, and even then a `done` ping tolerates the delay.
const UNCERTAIN_RETRY_BACKOFF_MS: i64 = 5 * 60 * 1000;

/// A per-session retry hold set after a maybe-delivered send failure: don't
/// retry this session's ping before `until_ms`. `for_status` scopes the hold to
/// the state that failed, so a *new* actionable state (e.g. Done→Blocked) pings
/// promptly instead of inheriting the previous state's backoff.
#[derive(Clone, Debug)]
pub struct RetryHold {
    pub until_ms: i64,
    pub for_status: Status,
}

#[async_trait]
pub trait Notifier: Send + Sync {
    fn channel_name(&self) -> &'static str;
    fn is_enabled(&self) -> bool;
    fn state_rules(&self) -> HashMap<String, StateNotify>;
    async fn send(&self, session: &AgentSession) -> Result<String, SendError>;
    async fn dismiss(&self, handle: &str) -> anyhow::Result<()>;
}

pub fn status_key(s: Status) -> &'static str {
    match s {
        Status::Idle => "idle",
        Status::Working => "working",
        // `Waiting` (background agents) is passive, so it carries no rule in the
        // shipped defaults and stays silent there — as `working` and `idle` do.
        // Silent by default is not the same as unreachable: `states` is a free
        // map and `settings.md` documents all six keys, so a user who configures
        // one of these gets it. `reconcile`'s read verdict depends on that being
        // true of `idle` — it is why a read row is judged rather than restated as
        // `Idle`, which would hand a configured `idle` rule a row to fire on.
        Status::Waiting => "waiting",
        Status::Blocked => "blocked",
        Status::Done => "done",
        Status::Error => "error",
    }
}

/// The bracketed tag every per-session Telegram message carries: the row's
/// name, then this machine's `sync.device_name` lowercased, as `[claude:air]`,
/// so a ping says which machine it came from. A bare `[claude]` where no device
/// name is set.
pub fn session_tag(session: &AgentSession, device: &str) -> String {
    let device = device.trim();
    if device.is_empty() {
        format!("[{}]", session.display_label())
    } else {
        format!("[{}:{}]", session.display_label(), device.to_lowercase())
    }
}

pub fn build_message_text(session: &AgentSession, device: &str) -> String {
    let status = status_key(session.status);
    let name = session_tag(session, device);
    let text = session.primary_text();
    if text.trim().is_empty() {
        format!("{} {}", name, status)
    } else {
        format!("{} {}\n{}", name, status, text)
    }
}

/// Resolve a model's context window: exact key first, then the longest key
/// that is a prefix of the model name — so "claude-opus" covers every future
/// opus release without a config update.
pub fn window_for(model: &str, window_tokens: &HashMap<String, u64>) -> Option<u64> {
    if let Some(max) = window_tokens.get(model).copied().filter(|m| *m > 0) {
        return Some(max);
    }
    window_tokens.iter().filter(|(k, v)| model.starts_with(k.as_str()) && **v > 0).max_by_key(|(k, _)| k.len()).map(|(_, v)| *v)
}

/// A session's context window: the one its own `Stop` reported for the model it
/// runs now, else the configured one for that model. The widget reads it off
/// `AgentSession::context_window`, which `commands::display_snapshot` stamps
/// from here.
pub fn session_window(session: &AgentSession, window_tokens: &HashMap<String, u64>) -> Option<u64> {
    let model = session.model.as_deref()?;
    match &session.reported_window {
        Some(w) if w.model == model && w.tokens > 0 => Some(w.tokens),
        _ => window_for(model, window_tokens),
    }
}

/// A session's context usage as a percent of its window, mirroring the
/// frontend's `tokenColor` math. `None` when the session has no token count,
/// no model, or no known window for that model.
pub fn context_percent(session: &AgentSession, window_tokens: &HashMap<String, u64>) -> Option<f32> {
    let tokens = session.input_tokens?;
    let max = session_window(session, window_tokens)?;
    Some(tokens as f32 / max as f32 * 100.0)
}

fn tokens_k(n: u64) -> String {
    format!("{}k", n.div_ceil(1000))
}

/// Telegram text for a context-usage alert, e.g. `[proj] context 72% (144k/200k)`.
/// `None` when the percent can't be computed (same conditions as [`context_percent`]).
pub fn build_context_message(session: &AgentSession, device: &str, window_tokens: &HashMap<String, u64>) -> Option<String> {
    let pct = context_percent(session, window_tokens)?;
    let tokens = session.input_tokens?;
    let max = session_window(session, window_tokens)?;
    Some(format!("{} context {}% ({}/{})", session_tag(session, device), pct.round() as u32, tokens_k(tokens), tokens_k(max)))
}

/// Telegram text for an instruction-drift alert, e.g.
/// `⚠ [proj] instruction drift — the last reply dropped its adherence marker; treat its output with caution.`
pub fn build_drift_message(session: &AgentSession, device: &str) -> String {
    format!(
        "⚠ {} instruction drift — the last reply dropped its adherence marker; treat its output with caution.",
        session_tag(session, device)
    )
}

/// Reconcile stale-terminal-tab alerts, mirroring [`drift_reconcile`] exactly: an
/// alert is *sent* once a session's `terminal_stale_at` stamp is old enough, and
/// *dismissed* once it clears — the tab started following again, the session
/// vanished, or the option was turned off (`enabled == false` dismisses
/// everything outstanding). Returns `(to_dismiss, to_send)`.
///
/// It is a separate reconciler rather than a second reason folded into
/// `drift_reconcile` because the two flags are independent: a row can be drifting
/// and stale at once, and one alert clearing must not delete the other's message.
/// `delay_ms` is how long the tab must have been stale before the message goes
/// out, `null` or `0` disabling the alert outright — the same "the value is also
/// the switch" shape as `context_alert_percent` and `limit_reset_percent`. The
/// delay is the point, not a rate limit: the row's badge appears the moment the
/// tab is caught, so the wait is a chance to notice it on screen and reset the tab
/// before a phone buzzes about it. It is `reaction_window_ms`'s idea applied to a
/// condition rather than a status.
pub fn stale_reconcile<'a>(delay_ms: Option<u64>, sessions: &'a [AgentSession], outstanding: &HashMap<String, String>, now: i64) -> (Vec<String>, Vec<&'a AgentSession>) {
    let is_flagged = |s: &AgentSession| delay_elapsed(delay_ms, s.terminal_stale_at, now);
    let flagged_ids: HashSet<&str> = sessions.iter().filter(|s| is_flagged(s)).map(|s| s.id.as_str()).collect();
    let to_dismiss: Vec<String> = outstanding.keys().filter(|id| !flagged_ids.contains(id.as_str())).cloned().collect();
    let to_send: Vec<&AgentSession> = sessions.iter().filter(|s| is_flagged(s) && !outstanding.contains_key(&s.id)).collect();
    (to_dismiss, to_send)
}

/// The stale-tab alert's text.
///
/// The observation is this module's; the `remedy` is the terminal's, and comes
/// from
/// [`TerminalAdapter::stale_remedy`](crate::terminals::TerminalAdapter::stale_remedy).
/// Naming a fix is as terminal-specific as the fault, so a remedy written here
/// would go on quoting Windows Terminal's wording at whoever runs something else.
///
/// The split is also why this text no longer claims to report no cause: the
/// dashboard still cannot tell a renamed tab from a leftover one, but the
/// adapter may name both possibilities in its own vocabulary, and today's does.
/// The remedy leads with what to do and gives the reason after, per
/// `feedback_warning_leads_with_instruction`, and the seam requires it to read as
/// a mid-sentence clause — see
/// [`stale_remedy`](crate::terminals::TerminalAdapter::stale_remedy)'s contract.
pub fn build_stale_tab_message(session: &AgentSession, device: &str, remedy: &str) -> String {
    format!("⚠ {} its terminal tab is showing a stale status: {}.", session_tag(session, device), remedy)
}

/// Reconcile shared-row alerts, mirroring [`stale_reconcile`]: an alert is *sent*
/// once a row has had two or more Claude Code sessions in its folder for
/// `delay_ms`, and *dismissed* once it is back to one, its members leave, or the
/// option is turned off (`null` or `0`, which dismisses everything outstanding).
/// `shared_since` is `membership::Members::shared_since`, the one record of when
/// each row became shared. Returns `(to_dismiss, to_send)`.
///
/// Whether an alert should exist is read from `shared_since` alone, never from
/// whether the row is present: a `/clear` removes the row until its start while
/// its members stay, and a tick landing in that gap would otherwise delete the
/// message and send it again a second later for a fault that never cleared. A
/// row that is really gone has its members forgotten, which drops it from
/// `shared_since`. Sending still needs the row, for the message text.
///
/// A separate reconciler with its own outstanding map, for the reason
/// `stale_reconcile` is one: the conditions are independent, and one clearing
/// must not delete another's message. The delay is what lets a short-lived second
/// session, a probe or a quick check run in the folder, come and go unreported.
pub fn shared_reconcile<'a>(delay_ms: Option<u64>, sessions: &'a [AgentSession], shared_since: &HashMap<String, i64>, outstanding: &HashMap<String, String>, now: i64) -> (Vec<String>, Vec<&'a AgentSession>) {
    let flagged = |id: &str| shared_flagged(delay_ms, shared_since, id, now);
    let to_dismiss: Vec<String> = outstanding.keys().filter(|id| !flagged(id.as_str())).cloned().collect();
    let to_send: Vec<&AgentSession> = sessions.iter().filter(|s| flagged(s.id.as_str()) && !outstanding.contains_key(&s.id)).collect();
    (to_dismiss, to_send)
}

/// Whether row `id` has been shared for longer than the alert delay.
fn shared_flagged(delay_ms: Option<u64>, shared_since: &HashMap<String, i64>, id: &str, now: i64) -> bool {
    delay_elapsed(delay_ms, shared_since.get(id).copied(), now)
}

/// A delayed alert's delay, `None` where it is off: `null` and `0` both disable
/// it, the value doubling as the switch.
fn alert_delay(delay_ms: Option<u64>) -> Option<u64> {
    delay_ms.filter(|d| *d > 0)
}

/// Whether a delayed alert's condition, holding since `since`, has outlasted
/// `delay_ms`. Shared by the stale-tab and shared-row alerts.
fn delay_elapsed(delay_ms: Option<u64>, since: Option<i64>, now: i64) -> bool {
    match (alert_delay(delay_ms), since) {
        (Some(delay), Some(at)) => now - at >= delay as i64,
        _ => false,
    }
}

/// The shared-row alert's text.
pub fn build_shared_row_message(session: &AgentSession, device: &str) -> String {
    format!("⚠ {} two or more Claude Code sessions are running in its folder; close the ones you are not using, since the row can follow only one of them.", session_tag(session, device))
}

/// Whether a maybe-delivered hold (see [`UNCERTAIN_RETRY_BACKOFF_MS`]) still
/// blocks re-sending one alert.
fn on_hold(holds: &HashMap<String, i64>, id: &str, now: i64) -> bool {
    holds.get(id).is_some_and(|until| now < *until)
}

/// Drop the holds that have expired or whose alert condition no longer holds
/// (`live`), so a condition that clears and re-arms inside the window alerts
/// again instead of being suppressed by the hold it left behind. Shared by every
/// per-session raw-send alert, which differ only in `live`.
fn prune_holds(holds: &mut HashMap<String, i64>, now: i64, live: impl Fn(&str) -> bool) {
    holds.retain(|id, until| now < *until && live(id));
}

/// Send one per-session raw alert unless a maybe-delivered hold blocks it, and
/// record the outcome: the handle in `outstanding` on success, a hold in `holds`
/// on a maybe-delivered failure, and neither on a definite failure, so the next
/// tick retries. `text` is built only once the hold has been checked. Returns
/// whether the alert went out; the success log is the caller's, since its fields
/// differ per alert and tracing field names must be static.
async fn send_tracked_alert(telegram: &TelegramNotifier, outstanding: &mut HashMap<String, String>, holds: &mut HashMap<String, i64>, id: &str, now: i64, decision: &'static str, what: &str, text: impl FnOnce() -> String) -> bool {
    if on_hold(holds, id, now) {
        return false;
    }
    match telegram.send_raw_tracked(&text()).await {
        Ok(handle) => {
            outstanding.insert(id.to_string(), handle);
            holds.remove(id);
            true
        }
        Err(SendError { maybe_delivered: true, source }) => {
            holds.insert(id.to_string(), now + UNCERTAIN_RETRY_BACKOFF_MS);
            tracing::warn!(channel = "telegram", id = %id, decision, backoff_ms = UNCERTAIN_RETRY_BACKOFF_MS, error = %source, "{what} may have been delivered; backing off retry");
            false
        }
        Err(SendError { maybe_delivered: false, source }) => {
            holds.remove(id);
            tracing::warn!(channel = "telegram", id = %id, decision, error = %source, "{what} send failed; will retry");
            false
        }
    }
}

/// Reconcile context-usage alerts against the currently-over set, mirroring the
/// per-state notification lifecycle: an alert is *sent* when a session first
/// crosses `threshold_percent` of its context window, and *dismissed* (the
/// Telegram message deleted) once it's no longer over — because usage dropped
/// back below (a new task / `/clear`), the session vanished, or its window/model
/// became unknown. `outstanding` maps a session id to the handle of its live
/// alert message. Returns `(to_dismiss, to_send)`: ids whose message should be
/// deleted (still present in `outstanding` — the caller removes them), and
/// sessions a fresh alert should be sent for. `threshold_percent <= 0` disables
/// the feature, so everything outstanding is dismissed.
pub fn context_reconcile<'a>(
    threshold_percent: f32,
    sessions: &'a [AgentSession],
    window_tokens: &HashMap<String, u64>,
    outstanding: &HashMap<String, String>,
) -> (Vec<String>, Vec<&'a AgentSession>) {
    let is_over = |s: &AgentSession| context_over(s, threshold_percent, window_tokens);
    let over_ids: HashSet<&str> = sessions.iter().filter(|s| is_over(s)).map(|s| s.id.as_str()).collect();
    let to_dismiss: Vec<String> = outstanding.keys().filter(|id| !over_ids.contains(id.as_str())).cloned().collect();
    let to_send: Vec<&AgentSession> = sessions.iter().filter(|s| is_over(s) && !outstanding.contains_key(&s.id)).collect();
    (to_dismiss, to_send)
}

/// Whether a session's context usage is at or past `threshold_percent` of its
/// window, the condition a context alert exists for. `<= 0` is off.
fn context_over(s: &AgentSession, threshold_percent: f32, window_tokens: &HashMap<String, u64>) -> bool {
    threshold_percent > 0.0 && context_percent(s, window_tokens).is_some_and(|p| p >= threshold_percent)
}

/// Reconcile instruction-drift alerts, mirroring [`context_reconcile`]: an alert
/// is *sent* when a session's `instruction_drift` flag is first set, and
/// *dismissed* (the Telegram message deleted) once the flag clears — the agent
/// resumed emitting its marker, the session vanished, or the feature was turned
/// off (`enabled == false` dismisses everything outstanding). `outstanding` maps a
/// session id to its live alert's handle. Returns `(to_dismiss, to_send)`.
pub fn drift_reconcile<'a>(
    enabled: bool,
    sessions: &'a [AgentSession],
    outstanding: &HashMap<String, String>,
) -> (Vec<String>, Vec<&'a AgentSession>) {
    let is_flagged = |s: &AgentSession| drift_flagged(enabled, s);
    let flagged_ids: HashSet<&str> = sessions.iter().filter(|s| is_flagged(s)).map(|s| s.id.as_str()).collect();
    let to_dismiss: Vec<String> = outstanding.keys().filter(|id| !flagged_ids.contains(id.as_str())).cloned().collect();
    let to_send: Vec<&AgentSession> = sessions.iter().filter(|s| is_flagged(s) && !outstanding.contains_key(&s.id)).collect();
    (to_dismiss, to_send)
}

/// Whether a session warrants an instruction-drift alert.
fn drift_flagged(enabled: bool, s: &AgentSession) -> bool {
    enabled && s.instruction_drift
}

/// The on-screen text whose length sets how long the user needs to *read* before
/// they could react — the basis for the reading-time delay ([`reading_time_ms`]).
///
/// - `blocked` / `done`: the full final assistant turn (the multi-paragraph
///   answer or completion summary the user actually reads), taken from the last
///   `Assistant` dialog entry. Falls back to the row's
///   [`primary_text`](AgentSession::primary_text) — the text the ping itself
///   carries — only when there is no assistant entry yet: a `PreToolUse` /
///   permission `blocked` row, where that *is* the question, or a row an agent
///   message began whose reply is not flushed yet, where it is the task
///   `prompt_origin` settled rather than the message's whole envelope. (A
///   `Stop`→`Blocked` `label` is the fixed string `"has a question"`, so the
///   dialog text is preferred over it.)
/// - `error`: `primary_text`, which for an error row is its `label` (the short
///   failure kind). A `StopFailure` turn emits no assistant text, so the last
///   dialog entry is the *prior* successful turn — scaling off that would delay
///   an actionable error ping by an irrelevant length, so `error` reads its own
///   short label and stays snappy.
fn read_burden_text(session: &AgentSession) -> Cow<'_, str> {
    if session.status == Status::Error {
        return session.primary_text();
    }
    session
        .dialog
        .iter()
        .rev()
        .find(|e| e.role == DialogRole::Assistant)
        .map(|e| e.text.as_str())
        .filter(|t| !t.trim().is_empty())
        .map(Cow::Borrowed)
        .unwrap_or_else(|| session.primary_text())
}

/// Milliseconds to allow for *reading* `text` before a notification is due, at
/// `speed_cps` characters/second, clamped to `cap_ms`. Added to both the AFK and
/// reaction windows (see [`fire_reason`]) so a present user isn't pinged while
/// still reading a long message. `speed_cps == 0` disables the scaling and an
/// empty message reads as `0` — both reproduce the fixed-window behavior.
pub fn reading_time_ms(text: &str, speed_cps: u64, cap_ms: u64) -> u64 {
    if speed_cps == 0 {
        return 0;
    }
    let chars = text.trim().chars().count() as u64;
    (chars.saturating_mul(1000) / speed_cps).min(cap_ms)
}

/// Decide whether a state in `rule` is due to fire, given how long it has been
/// in that state, the system-wide input-idle time, and the reading-time budget
/// for its message ([`reading_time_ms`]). Returns the reason it fired (for
/// logging), or `None` if neither criterion is met.
///
/// - **AFK** (`afk_window_ms`): the user is idle past the window *plus* the
///   reading budget *and* has not touched the machine since the state began
///   (`idle >= time_in_state`, the "saw it" guard). Skipped when idle is unknown
///   (presence can't be proven). Adding `reading_ms` is what stops a present,
///   silently-*reading* user — whose idle climbs in lockstep with time-in-state
///   and so always satisfies the guard — from being pinged mid-read.
/// - **Reaction** (`reaction_window_ms`): the state has outlasted the backstop
///   *plus* the reading budget, regardless of presence.
///
/// Whichever trips first wins; AFK lets a notification fire sooner once the
/// user has stepped away. `reading_ms` is *added* (not a floor): the base window
/// is the length-independent notice/decide/act budget, `reading_ms` the
/// length-dependent time to consume the content, and they run in sequence. The
/// `afk > 0` / `r > 0` gates run before the addition, so a disabled window is
/// never resurrected by a long message.
/// Whether a state rule is configured to notify at all — at least one of its
/// two windows is set to a positive duration. A rule with both windows unset or
/// zeroed never fires (the user's way to silence a state), so high alert honors
/// it too. Mirrors the `afk > 0` / `r > 0` gates inside [`fire_reason`].
pub fn rule_notifies(rule: &StateNotify) -> bool {
    rule.afk_window_ms.unwrap_or(0) > 0 || rule.reaction_window_ms.unwrap_or(0) > 0
}

/// Whether a row's current state is one this process ever saw begin.
///
/// A row restored by `session_restore` carries the status its terminal tab was
/// holding and the instant that status began — both from before this process
/// started, which is the point: the age is what makes the widget's clock and
/// `/api/agents` honest. But it also means every restored `Blocked` and `Error`
/// row arrives already past its reaction backstop, so without this the first tick
/// after a restart would ping for each of them — announcing states that the
/// dashboard which *wrote* those glyphs already had its own chance to announce,
/// and whose earlier messages this process can no longer revoke (`outstanding` is
/// in-memory). A deploy would ping the whole board.
///
/// No flag distinguishes a restored row, and none is needed: `apply_set` stamps
/// `state_entered_at = now` on every status change, so a state beginning before
/// this process started could only have been restored. The suppression is
/// therefore exact, and it lifts the moment the agent does anything at all.
pub fn state_observed_here(state_entered_at: i64, process_started_at: i64) -> bool {
    state_entered_at >= process_started_at
}

pub fn fire_reason(rule: &StateNotify, time_in_state_ms: u64, idle_ms: Option<u64>, reading_ms: u64) -> Option<&'static str> {
    let afk_due = matches!((rule.afk_window_ms, idle_ms), (Some(afk), Some(idle)) if afk > 0 && idle >= afk.saturating_add(reading_ms) && idle >= time_in_state_ms);
    if afk_due {
        return Some("afk");
    }
    let reaction_due = matches!(rule.reaction_window_ms, Some(r) if r > 0 && time_in_state_ms >= r.saturating_add(reading_ms));
    reaction_due.then_some("reaction")
}

/// Revoke a batch of outstanding notifications and forget them: for each id,
/// delete its message via `Notifier::dismiss` (logging but tolerating failure)
/// and drop it from `outstanding`. Shared by both reconcilers — the per-state
/// one ([`reconcile`]) and the context-usage one ([`context_reconcile`]) — which
/// differ only in *which* entries go stale and in how the handle is stored
/// (hence the `handle_of` accessor over a generic value type).
pub async fn dismiss_and_forget<V>(
    notifier: &dyn Notifier,
    outstanding: &mut HashMap<String, V>,
    ids: impl IntoIterator<Item = String>,
    handle_of: impl Fn(&V) -> &str,
) {
    for id in ids {
        let Some(entry) = outstanding.remove(&id) else { continue };
        let handle = handle_of(&entry).to_string();
        if let Err(e) = notifier.dismiss(&handle).await {
            tracing::debug!(channel = notifier.channel_name(), id = %id, handle = %handle, ?e, "dismiss failed");
        }
    }
}

// ---- usage-limit reset detection --------------------------------------------

/// Which usage window reset. `label` is the terse Telegram wording; `key` is the
/// greppable `bucket` field in the decision log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LimitWindow {
    FiveHour,
    SevenDay,
}

impl LimitWindow {
    fn label(self) -> &'static str {
        match self {
            Self::FiveHour => "5h",
            Self::SevenDay => "7d",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::FiveHour => "five_hour",
            Self::SevenDay => "seven_day",
        }
    }
}

/// A detected reset of one usage window, carrying the peak percent the
/// just-ended window reached (its high-water mark).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LimitReset {
    pub window: LimitWindow,
    pub peak_pct: f32,
}

/// A reset is only registered when `resets_at` jumps forward by more than this.
/// It sits far above the ±1min jitter the fixed 5h window's `resets_at` shows
/// between polls (see the `usage_five_hour_resets_at_jitter` memory) and far
/// below any real reset jump — the smallest is a full window minus how early it
/// fired, ≥ ~3h for 5h and days for 7d — so it cleanly separates jitter from a
/// genuine window turnover.
pub const RESET_JUMP_MARGIN_MS: i64 = 10 * 60 * 1000;

/// Slack around a window's scheduled `resets_at` within which the reset counts as
/// *arrived*. On a scheduled reset the reset poll lands right at (or just after)
/// the scheduled time, while a zeroing that comes with this window's `resets_at`
/// still hours or days ahead is something else — so a couple of minutes of slack
/// (covering poll cadence + the ±1min `resets_at` jitter) separates the two.
pub const RESET_ARRIVAL_SLACK_MS: i64 = 2 * 60 * 1000;

/// Per-window reset tracker. A reset is credited on the earlier of two signals:
/// the prompt path — this window's `resets_at` clears to null with its percentage
/// at 0 *and its scheduled reset time has arrived* — and the fallback path —
/// `resets_at` jumping forward past the just-ended window (for coarse polls that
/// skip the null transient, or early rollovers the arrival gate declines). The
/// arrival gate is what makes the prompt path safe: after a 7d reset, scheduled
/// or mid-window, the endpoint has at times nulled the 7d `resets_at` and often
/// the 5h one with it (observed in real data), so a bare null-drop can't tell
/// which window reached its scheduled reset. One whose scheduled
/// reset is still far in the future fails the gate and falls through to the
/// forward-jump path. That knowingly includes a real mid-window 7d reset, which
/// keeps its `resets_at` and so is never reported here (see
/// `usage_history::seven_day_resets`, which does count it).
/// `peak_pct` is a running max, so the reported "was N%" is the window's
/// high-water mark. Across such a mid-window reset it holds the spent window's
/// peak, so the next scheduled reset can report that rather than its own.
#[derive(Default)]
struct WindowReset {
    /// Last non-null `resets_at` seen (this window's scheduled boundary); `None`
    /// until the first observation (seeded silently, so a fresh tracker never
    /// fires on its very first poll).
    resets_at: Option<i64>,
    peak_pct: f32,
    /// Set once we've prompt-fired a reset off the `resets_at`→null transient and
    /// are waiting for `resets_at` to recover to its new value; the recovery poll
    /// (a forward jump) is then consumed silently so the reset isn't reported
    /// twice.
    awaiting_recovery: bool,
}

impl WindowReset {
    /// Fold a poll's percentage into the running high-water mark.
    fn track_peak(&mut self, pct: f32) {
        self.peak_pct = self.peak_pct.max(pct);
    }

    /// Fold one poll's `(percent, resets_at)` for this window into the tracker,
    /// with `now_ms` the poll's wall-clock (the usage snapshot's `updated`).
    /// Returns `Some(peak)` — the just-ended window's high-water mark — exactly
    /// when a reset is detected, else `None`.
    fn observe(
        &mut self,
        pct: f32,
        resets_at: Option<i64>,
        now_ms: i64,
        margin_ms: i64,
    ) -> Option<f32> {
        match resets_at {
            // `resets_at` cleared: this bucket is in a reset transient — either its
            // own scheduled reset, or a zeroing that arrived with the sibling's.
            None => {
                if self.awaiting_recovery {
                    // Already reported this reset; keep tracking the new window.
                    self.track_peak(pct);
                    return None;
                }
                // Prompt path: a cleared `resets_at` with the percentage at 0, at or
                // after this window's *own* scheduled reset, is the reset marker
                // (the endpoint answers 0 with a null `resets_at` in the
                // transient). The arrival gate rejects a zeroing whose scheduled
                // reset is still far ahead (including a real
                // mid-window 7d reset) and early rollovers (deferred to the
                // forward-jump path). Only a concrete
                // *positive* percentage contradicts a reset — fall through on that.
                let arrived = self
                    .resets_at
                    .is_some_and(|sched| now_ms + RESET_ARRIVAL_SLACK_MS >= sched);
                if arrived && pct <= 0.0 {
                    let peak = self.peak_pct; // the ended window's high-water mark
                    self.awaiting_recovery = true;
                    self.peak_pct = 0.0; // new window starts here
                    return Some(peak);
                }
                // Unscheduled / early / pre-seed null: just fold the percentage in.
                self.track_peak(pct);
                None
            }
            Some(r) => {
                if self.awaiting_recovery {
                    // Recovery poll after a prompt-fired reset: adopt the new
                    // window's scheduled time and consume the jump silently.
                    self.resets_at = Some(r);
                    self.awaiting_recovery = false;
                    self.track_peak(pct);
                    return None;
                }
                // Forward-jump fallback: a coarse poll skipped the `(0, null)`
                // transient, or an early rollover didn't pass the arrival gate,
                // landing directly on the jumped `resets_at`. Its percentage
                // belongs to the new window, so it must not inflate the ended
                // window's peak.
                if let Some(prev) = self.resets_at {
                    if r > prev + margin_ms {
                        let peak = self.peak_pct;
                        self.resets_at = Some(r);
                        self.peak_pct = pct; // new window starts here
                        return Some(peak);
                    }
                }
                // First observation seeds silently; jitter keeps the same window.
                self.resets_at = Some(r);
                self.track_peak(pct);
                None
            }
        }
    }
}

/// Tracks 5h + 7d window resets across polls. Loop-local state in the
/// notification manager; the detection is pure so it unit-tests without a poll
/// loop.
#[derive(Default)]
pub struct ResetTracker {
    five_hour: WindowReset,
    seven_day: WindowReset,
}

impl ResetTracker {
    /// Fold one usage poll (each bucket's `(percent, resets_at)`, `None` where
    /// the reading carries no such bucket) into the tracker, returning any
    /// windows that just reset with their peak percent.
    ///
    /// An absent bucket clears its window's tracker. It is not a reset
    /// transient, which keeps the bucket at 0% with a null `resets_at`: across
    /// every reading both machines recorded from June to 2026-11-01 a bucket went
    /// missing only when the plan stopped having that limit. Read as a transient,
    /// that plan change would credit a reset of the last window, and ping for it;
    /// and a tracker kept through it would read the limit's return, days later, as
    /// a forward jump and report that long-gone window's peak. Cleared, the
    /// returning bucket seeds silently like a first poll.
    pub fn observe(
        &mut self,
        five_hour: Option<(f32, Option<i64>)>,
        seven_day: Option<(f32, Option<i64>)>,
        now_ms: i64,
        margin_ms: i64,
    ) -> Vec<LimitReset> {
        let mut out = Vec::new();
        for (tracker, bucket, window) in [
            (&mut self.five_hour, five_hour, LimitWindow::FiveHour),
            (&mut self.seven_day, seven_day, LimitWindow::SevenDay),
        ] {
            let Some((pct, resets_at)) = bucket else {
                *tracker = WindowReset::default();
                continue;
            };
            if let Some(peak) = tracker.observe(pct, resets_at, now_ms, margin_ms) {
                out.push(LimitReset { window, peak_pct: peak });
            }
        }
        out
    }
}

/// Terse Telegram text for a window reset, e.g. `5h limit reset (was 96%)`.
/// Account-wide, so unlike the per-session messages it carries no `[name]`.
pub fn build_limit_reset_message(reset: LimitReset) -> String {
    format!("{} limit reset (was {}%)", reset.window.label(), reset.peak_pct.round() as i64)
}

pub async fn reconcile(
    notifier: &dyn Notifier,
    sessions: &[AgentSession],
    outstanding: &mut HashMap<String, Outstanding>,
    retry_backoff: &mut HashMap<String, RetryHold>,
    now_ms: i64,
    idle_ms: Option<u64>,
    reading_speed_cps: u64,
    high_alert: bool,
    process_started_at: i64,
    attention_tracking: bool,
) {
    let rules = notifier.state_rules();

    // A finished row the user has demonstrably read has nothing left to announce,
    // so it neither fires nor keeps a ping.
    //
    // Judged here rather than read off the row. `commands::stamp_read` stamps
    // the same verdict for the widget and the tab titles, but only onto the
    // display copy — this reconciler reads the raw `AppState` snapshot, where
    // the flag is always `false`, so it has to compute the verdict itself.
    // Keeping it a verdict rather than a status is the other half: `done` and
    // `idle` are both user-settable rule keys (`status_key`, and `settings.md`
    // documents them), so folding read-ness into either would let a configured
    // rule fire *because* the row was read, turning the suppression into its
    // opposite. Nothing about the row is restated; only this decision is taken.
    //
    // "Read" is stricter here than on the display, and deliberately. It also
    // requires the final reply to be on the row (`AgentSession::reply_arrived`):
    // `Stop` can settle a row `Done` before Claude Code flushes the reply, so a
    // read landing in that gap is undone the moment the text arrives. The widget
    // can afford that, correcting itself on the next emit — but a dismissal here
    // has already deleted a message from the user's phone, and the re-raise would
    // send a second one, so a read of nothing must not act.
    let read = |s: &AgentSession| attention_tracking && s.attention() == Attention::Seen && s.reply_arrived();

    let stale: Vec<String> = outstanding
        .iter()
        .filter(|(id, o)| {
            sessions
                .iter()
                .find(|s| &s.id == *id)
                .is_none_or(|s| s.status != o.for_status || read(s) || s.controlled)
        })
        .map(|(k, _)| k.clone())
        .collect();
    dismiss_and_forget(notifier, outstanding, stale, |o| o.handle.as_str()).await;

    // Drop retry holds whose session vanished or changed state: a hold only
    // scopes the state that failed to send, so a new state (or a resolved one)
    // must be free to ping without waiting out the old state's backoff.
    retry_backoff.retain(|id, h| sessions.iter().any(|s| &s.id == id && s.status == h.for_status));

    for s in sessions {
        if outstanding.contains_key(&s.id) {
            continue;
        }
        if read(s) {
            continue;
        }
        // Another agent runs this session and reads its results, so none of its
        // turns is the user's to hear about (`session_control`). The stamp is
        // `ControlMarks::apply` on this copy, made where the names are applied.
        if s.controlled {
            continue;
        }
        let key = status_key(s.status);
        let Some(rule) = rules.get(key) else { continue };
        // A state this process never saw begin was restored from a tab title, and
        // the dashboard that wrote that title already had its turn to announce it.
        if !state_observed_here(s.state_entered_at, process_started_at) {
            continue;
        }
        let time_in_state = (now_ms - s.state_entered_at).max(0) as u64;
        // High alert short-circuits the windows entirely: any state that's
        // configured to notify at all (at least one positive window) fires the
        // instant it's entered, with no reading-time budget. A state disabled by
        // zeroing both windows still stays silent — high alert doesn't resurrect
        // it. Otherwise fall through to the normal AFK/reaction decision.
        let (reason, reading_ms) = if high_alert && rule_notifies(rule) {
            (Some("high_alert"), 0)
        } else {
            let reading_ms = reading_time_ms(&read_burden_text(s), reading_speed_cps, READING_CAP_MS);
            (fire_reason(rule, time_in_state, idle_ms, reading_ms), reading_ms)
        };
        let Some(reason) = reason else { continue };
        // Hold off retrying a ping whose prior send may already have landed (a
        // read timeout). The `retain` above guarantees any surviving hold is for
        // this same status, so a bare deadline check is enough.
        if retry_backoff.get(&s.id).is_some_and(|h| now_ms < h.until_ms) {
            continue;
        }
        match notifier.send(s).await {
            Ok(handle) => {
                tracing::debug!(
                    channel = notifier.channel_name(),
                    id = %s.id,
                    status = key,
                    reason,
                    reading_ms,
                    "notification fired"
                );
                outstanding.insert(
                    s.id.clone(),
                    Outstanding { handle, for_status: s.status },
                );
                retry_backoff.remove(&s.id);
            }
            // A maybe-delivered failure (read timeout) backs off before the next
            // attempt so a sustained outage can't multiply duplicate pings; a
            // definitely-not-delivered failure (connect error / API rejection)
            // clears any hold and lets the next tick retry promptly.
            Err(SendError { maybe_delivered: true, source }) => {
                retry_backoff.insert(s.id.clone(), RetryHold { until_ms: now_ms + UNCERTAIN_RETRY_BACKOFF_MS, for_status: s.status });
                tracing::warn!(
                    channel = notifier.channel_name(),
                    id = %s.id,
                    status = key,
                    backoff_ms = UNCERTAIN_RETRY_BACKOFF_MS,
                    error = %source,
                    "send may have been delivered; backing off retry"
                );
            }
            Err(SendError { maybe_delivered: false, source }) => {
                retry_backoff.remove(&s.id);
                tracing::warn!(
                    channel = notifier.channel_name(),
                    id = %s.id,
                    error = %source,
                    "send failed"
                );
            }
        }
    }
}

pub struct NotificationManager;

impl NotificationManager {
    pub fn spawn(app: AppHandle) {
        tauri::async_runtime::spawn(async move {
            let telegram = Arc::new(TelegramNotifier::new());
            let mut outstanding: HashMap<String, Outstanding> = HashMap::new();
            // Per-session retry holds after a maybe-delivered send failure, so a
            // network outage backs off instead of resending the same ping each
            // tick (see [`RetryHold`] / [`UNCERTAIN_RETRY_BACKOFF_MS`]).
            let mut retry_backoff: HashMap<String, RetryHold> = HashMap::new();
            // Live context-usage alerts: session id -> Telegram message handle,
            // so the message can be deleted once usage drops back below.
            let mut context_outstanding: HashMap<String, String> = HashMap::new();
            // Live instruction-drift alerts: session id -> Telegram message handle,
            // deleted once the agent resumes emitting its adherence marker.
            let mut drift_outstanding: HashMap<String, String> = HashMap::new();
            // Live stale-terminal-tab alerts: session id -> Telegram message
            // handle, deleted once the tab starts following the row again.
            let mut stale_outstanding: HashMap<String, String> = HashMap::new();
            let mut stale_backoff: HashMap<String, i64> = HashMap::new();
            // Live shared-row alerts: session id -> Telegram message handle,
            // deleted once the row is back to one session in its folder.
            let mut shared_outstanding: HashMap<String, String> = HashMap::new();
            let mut shared_backoff: HashMap<String, i64> = HashMap::new();
            // Maybe-delivered (read-timeout) backoff for the raw-send alerts, so a
            // sustained outage can't re-send a possibly-delivered alert every tick
            // (mirrors `retry_backoff` for the per-state pings). Per-session for the
            // context / drift reconcilers (id -> until_ms, pruned once expired);
            // account-wide for the point-event limit-reset ping.
            let mut context_backoff: HashMap<String, i64> = HashMap::new();
            let mut drift_backoff: HashMap<String, i64> = HashMap::new();
            // Per-window (not account-wide) so a maybe-delivered hold on one bucket
            // isn't clobbered by the other bucket's send when both drain together.
            let mut reset_backoff: HashMap<LimitWindow, i64> = HashMap::new();
            // Usage-limit reset detector + the last usage-poll `updated` we
            // processed, so each poll is folded in exactly once. `observe` fuses
            // detection with state advance (the jump can't be re-detected), so a
            // fired reset that fails to send is buffered here and retried each
            // tick rather than lost — mirroring how the other reconcilers recover
            // from a transient send failure (they simply don't record success).
            let mut reset_tracker = ResetTracker::default();
            let mut last_usage_updated: i64 = 0;
            let mut pending_limit_resets: Vec<LimitReset> = Vec::new();
            // When this process started, so a state it never saw begin — one
            // `session_restore` read back off a tab title — is not re-announced.
            // See `state_observed_here`.
            let started_at = now_ms();
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            // First tick fires immediately; skip it so startup doesn't see
            // stale state before AppState is populated.
            ticker.tick().await;

            tracing::info!("notification manager started");

            loop {
                ticker.tick().await;

                let Some(cfg_state) = app.try_state::<ConfigState>() else { continue };
                let Some(app_state) = app.try_state::<AppState>() else { continue };
                let cfg = cfg_state.snapshot();
                // Local sessions only (notifications stay remote-blind), with the
                // custom-name overlay applied so a renamed agent's notification
                // text matches the dashboard. Same resolution as the emit-time
                // `resolved_snapshot`.
                let mut sessions = app_state.snapshot();
                if let Some(names) = app.try_state::<CustomNamesStore>() {
                    names.apply(&mut sessions);
                }
                if let Some(marks) = app.try_state::<crate::session_control::ControlMarks>() {
                    marks.apply(&mut sessions);
                }
                // The read/unread verdict rides along as a flag rather than by
                // rewriting each row's `status`; see `reconcile`.

                let tg_cfg = cfg
                    .notifications
                    .as_ref()
                    .and_then(|n| n.telegram.as_ref());

                let outcome = telegram.sync_config(tg_cfg, &cfg.sync.device_name);
                if matches!(outcome, SyncOutcome::CredsChanged | SyncOutcome::Disabled) {
                    if !outstanding.is_empty() || !context_outstanding.is_empty() || !drift_outstanding.is_empty() || !stale_outstanding.is_empty() || !shared_outstanding.is_empty() {
                        tracing::warn!(
                            channel = "telegram",
                            reason = ?outcome,
                            count = outstanding.len(),
                            context_count = context_outstanding.len(),
                            drift_count = drift_outstanding.len(),
                            stale_count = stale_outstanding.len(),
                            shared_count = shared_outstanding.len(),
                            "credentials changed or disabled; dropping outstanding maps without deleting"
                        );
                        outstanding.clear();
                        context_outstanding.clear();
                        drift_outstanding.clear();
                        stale_outstanding.clear();
                        shared_outstanding.clear();
                    }
                    // Retry holds are handle-free (nothing to delete), but they
                    // predate the new credentials, so drop them too — a ping held
                    // under the old bot must re-evaluate under the new one.
                    retry_backoff.clear();
                    context_backoff.clear();
                    drift_backoff.clear();
                    stale_backoff.clear();
                    shared_backoff.clear();
                    reset_backoff.clear();
                    // Re-seed the reset detector so a window that reset while
                    // creds were absent doesn't fire a stale / frozen-peak ping
                    // on re-enable: `observe` is gated on `is_enabled()` below, so
                    // it can't stay seeded across a creds-cleared gap. A fresh
                    // tracker seeds the next poll silently (mirrors app restart).
                    // Drop buffered-but-unsent resets too — they predate the new
                    // credentials and mustn't be delivered under them.
                    reset_tracker = ResetTracker::default();
                    last_usage_updated = 0;
                    pending_limit_resets.clear();
                }

                if telegram.is_enabled() {
                    reconcile(
                        telegram.as_ref() as &dyn Notifier,
                        &sessions,
                        &mut outstanding,
                        &mut retry_backoff,
                        now_ms(),
                        crate::idle::idle_ms(),
                        tg_cfg.and_then(|c| c.reading_speed_cps).unwrap_or(0),
                        cfg.high_alert,
                        started_at,
                        cfg.attention_tracking,
                    )
                    .await;

                    // One tick clock for the raw-send backoffs. Prune holds that have
                    // expired OR whose alert condition no longer holds, so a
                    // genuinely-new alert after the condition clears and re-arms isn't
                    // suppressed by a stale hold (mirrors the per-state retry_backoff's
                    // `for_status` scoping).
                    let now = now_ms();
                    let threshold = tg_cfg.and_then(|c| c.context_alert_percent).unwrap_or(0.0);
                    prune_holds(&mut context_backoff, now, |id| sessions.iter().any(|s| s.id == id && context_over(s, threshold, &cfg.context_window_tokens)));
                    prune_holds(&mut drift_backoff, now, |id| sessions.iter().any(|s| s.id == id && drift_flagged(cfg.instruction_canary_enabled, s)));
                    reset_backoff.retain(|_, until| now < *until);
                    let (to_dismiss, to_send) = context_reconcile(threshold, &sessions, &cfg.context_window_tokens, &context_outstanding);
                    // Delete alerts whose session dropped back below the threshold
                    // (or vanished) — same revoke path as per-state notifications.
                    // Logged per id (greppable `decision`) so the alert lifecycle is
                    // reconstructable from widget.jsonl like every other state
                    // decision; the reason distinguishes a usage drop (session still
                    // present) from a clear/end (session gone).
                    for id in &to_dismiss {
                        tracing::debug!(
                            channel = "telegram",
                            id = %id,
                            decision = "context_dismiss",
                            reason = if sessions.iter().any(|s| &s.id == id) {
                                "context dropped below threshold"
                            } else {
                                "session cleared or ended"
                            },
                            "context alert dismissed"
                        );
                    }
                    dismiss_and_forget(telegram.as_ref() as &dyn Notifier, &mut context_outstanding, to_dismiss, |h| h.as_str()).await;
                    for s in to_send {
                        let Some(text) = build_context_message(s, &cfg.sync.device_name, &cfg.context_window_tokens) else { continue };
                        if send_tracked_alert(&telegram, &mut context_outstanding, &mut context_backoff, &s.id, now, "context_alert", "context alert", || text).await {
                            tracing::debug!(
                                channel = "telegram",
                                id = %s.id,
                                decision = "context_alert",
                                percent = context_percent(s, &cfg.context_window_tokens).unwrap_or(0.0),
                                threshold,
                                reason = "context usage crossed alert threshold",
                                "context alert sent"
                            );
                        }
                    }

                    // The tab stopped showing this row's status. Reported and
                    // never repaired: nothing outside the terminal can undo a tab
                    // rename, so the alert's whole job is to say what only the
                    // user can do about it.
                    let (stale_dismiss, stale_send) = stale_reconcile(tg_cfg.and_then(|c| c.stale_tab_alert_ms), &sessions, &stale_outstanding, now);
                    for id in &stale_dismiss {
                        tracing::debug!(
                            channel = "telegram",
                            id = %id,
                            decision = "stale_tab_dismiss",
                            reason = if sessions.iter().any(|s| &s.id == id) { "the tab is following this row again (or the option was turned off)" } else { "session cleared or ended" },
                            "stale-tab alert dismissed"
                        );
                    }
                    dismiss_and_forget(telegram.as_ref() as &dyn Notifier, &mut stale_outstanding, stale_dismiss, |h| h.as_str()).await;
                    for s in stale_send {
                        // The remedy is resolved inside the send, after the hold
                        // check, rather than once per tick. This loop is empty on
                        // all but a handful of ticks in a process's life, and
                        // hoisting the lookup above it built an adapter every
                        // second, forever, to fetch a string that depends only on
                        // the platform. Every other caller builds one adapter and
                        // keeps it; nothing in the trait promises a constructor
                        // stays free.
                        let text = || build_stale_tab_message(s, &cfg.sync.device_name, crate::terminals::for_platform(&app).map_or(crate::terminals::FALLBACK_STALE_REMEDY, |a| a.stale_remedy()));
                        if send_tracked_alert(&telegram, &mut stale_outstanding, &mut stale_backoff, &s.id, now, "stale_tab_alert", "stale-tab alert", text).await {
                            tracing::debug!(channel = "telegram", id = %s.id, decision = "stale_tab_alert", reason = "the terminal tab stopped following this row", "stale-tab alert sent");
                        }
                    }
                    prune_holds(&mut stale_backoff, now, |id| sessions.iter().any(|s| s.id == id && s.terminal_stale_at.is_some()));

                    // Two or more Claude Code sessions in one row's folder. The
                    // row can follow only one, and one per folder is the norm, so
                    // a second that outlasts the delay is reported as a fault.
                    let shared_delay = tg_cfg.and_then(|c| c.shared_row_alert_ms);
                    let shared_since = app.try_state::<Members>().map(|m| m.shared_since()).unwrap_or_default();
                    let (shared_dismiss, shared_send) = shared_reconcile(shared_delay, &sessions, &shared_since, &shared_outstanding, now);
                    for id in &shared_dismiss {
                        tracing::debug!(
                            channel = "telegram",
                            id = %id,
                            decision = "shared_row_dismiss",
                            reason = if alert_delay(shared_delay).is_some() { "the row is back to one session in its folder, or its sessions ended" } else { "the option was turned off" },
                            "shared-row alert dismissed"
                        );
                    }
                    dismiss_and_forget(telegram.as_ref() as &dyn Notifier, &mut shared_outstanding, shared_dismiss, |h| h.as_str()).await;
                    for s in shared_send {
                        if send_tracked_alert(&telegram, &mut shared_outstanding, &mut shared_backoff, &s.id, now, "shared_row_alert", "shared-row alert", || build_shared_row_message(s, &cfg.sync.device_name)).await {
                            tracing::debug!(channel = "telegram", id = %s.id, decision = "shared_row_alert", shared_since = shared_since.get(&s.id).copied(), reason = "two or more Claude Code sessions have been running in this row's folder past the alert delay", "shared-row alert sent");
                        }
                    }
                    prune_holds(&mut shared_backoff, now, |id| alert_delay(shared_delay).is_some() && shared_since.contains_key(id));

                    // Instruction-drift alerts (the adherence canary) — same
                    // send / track / dismiss lifecycle as the context-usage alert,
                    // driven by the orthogonal `instruction_drift` flag instead of a
                    // token threshold. Gated on the feature toggle, so disabling it
                    // dismisses everything outstanding.
                    let (drift_dismiss, drift_send) = drift_reconcile(cfg.instruction_canary_enabled, &sessions, &drift_outstanding);
                    for id in &drift_dismiss {
                        tracing::debug!(
                            channel = "telegram",
                            id = %id,
                            decision = "drift_dismiss",
                            reason = if sessions.iter().any(|s| &s.id == id) {
                                "agent resumed emitting the adherence marker (or feature disabled)"
                            } else {
                                "session cleared or ended"
                            },
                            "instruction-drift alert dismissed"
                        );
                    }
                    dismiss_and_forget(telegram.as_ref() as &dyn Notifier, &mut drift_outstanding, drift_dismiss, |h| h.as_str()).await;
                    for s in drift_send {
                        if send_tracked_alert(&telegram, &mut drift_outstanding, &mut drift_backoff, &s.id, now, "drift_alert", "instruction-drift alert", || build_drift_message(s, &cfg.sync.device_name)).await {
                            tracing::debug!(
                                channel = "telegram",
                                id = %s.id,
                                decision = "drift_alert",
                                reason = "final message dropped the session adherence marker",
                                "instruction-drift alert sent"
                            );
                        }
                    }

                    // Usage-limit reset pings. When the account-wide 5h/7d
                    // window resets after heavy use, fire a one-shot message —
                    // detected the instant the window's percentage drops to zero at
                    // its scheduled reset time, with a forward-`resets_at`-jump
                    // fallback for coarse polls / early rollovers (see
                    // `ResetTracker`). Processed once per poll (gated on `updated`
                    // advancing), with `updated` doubling as the poll's wall-clock
                    // for the reset-arrival check. A point event: buffered and
                    // retried until sent, never tracked for deletion. `observe`
                    // runs whenever creds are set (even with the feature off) so
                    // the tracker stays seeded and turning the threshold on
                    // mid-window can't false-fire on a stale window.
                    // Only a SUCCESSFUL reading is evidence about a reset. The
                    // snapshot can now also carry a sample replayed from disk at
                    // startup (`usage_cache`), whose `updated` is from a previous
                    // run -- and an unguarded seed from one is worse than no seed:
                    // it hands the tracker a `resets_at` and a `peak_pct` from
                    // before the downtime, so the first real poll sees the window
                    // jump forward and fires a `limit_reset` ping for a reset that
                    // happened while the app was closed. Before the replay existed
                    // a restart could not do this, because the post-restart
                    // snapshot held no buckets and `observe` no-opped on `None`;
                    // the `status` gate is what restores that.
                    if let Some(usage) = app.try_state::<UsageLimitsState>().map(|s| s.snapshot()) {
                        if usage.status == UsageStatus::Ok
                            && usage.updated != 0
                            && usage.updated != last_usage_updated
                        {
                            last_usage_updated = usage.updated;
                            let five = usage.five_hour.as_ref().map(|b| (b.utilization * 100.0, b.resets_at));
                            let seven = usage.seven_day.as_ref().map(|b| (b.utilization * 100.0, b.resets_at));
                            let threshold = tg_cfg.and_then(|c| c.limit_reset_percent).unwrap_or(0.0);
                            for reset in reset_tracker.observe(five, seven, usage.updated, RESET_JUMP_MARGIN_MS) {
                                let fired = threshold > 0.0 && reset.peak_pct >= threshold;
                                tracing::debug!(
                                    channel = "telegram",
                                    decision = "limit_reset",
                                    bucket = reset.window.key(),
                                    peak_pct = reset.peak_pct,
                                    threshold,
                                    fired,
                                    reason = "usage window reset detected",
                                    "limit reset detected"
                                );
                                // Buffer rather than send inline: `observe` has
                                // already consumed the reset, so a failed send
                                // must be retried below, not dropped.
                                if fired {
                                    pending_limit_resets.push(reset);
                                }
                            }
                        }
                    }

                    // Deliver (and retry) buffered reset pings every tick,
                    // independent of the poll gate, until Telegram accepts them — but
                    // a maybe-delivered read timeout backs off (account-wide, since
                    // this is a point event) so a sustained outage can't re-send a
                    // possibly-delivered reset every tick.
                    let mut still_pending = Vec::new();
                    for reset in pending_limit_resets.drain(..) {
                        // Per-window hold: a maybe-delivered read timeout on one bucket
                        // must neither release nor be released by the other's send.
                        if reset_backoff.get(&reset.window).is_some_and(|until| now < *until) {
                            still_pending.push(reset);
                            continue;
                        }
                        match telegram.send_raw_tracked(&build_limit_reset_message(reset)).await {
                            Ok(_) => { reset_backoff.remove(&reset.window); }
                            Err(SendError { maybe_delivered, source }) => {
                                tracing::warn!(channel = "telegram", bucket = reset.window.key(), maybe_delivered, error = %source, "limit reset send failed; will retry");
                                if maybe_delivered {
                                    reset_backoff.insert(reset.window, now + UNCERTAIN_RETRY_BACKOFF_MS);
                                } else {
                                    reset_backoff.remove(&reset.window);
                                }
                                still_pending.push(reset);
                            }
                        }
                    }
                    pending_limit_resets = still_pending;
                }
            }
        });
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AgentSession, DialogEntry, DialogRole, Status};
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq)]
    enum Event {
        Send { id: String, for_status: Status, handle: String },
        Dismiss { handle: String },
    }

    struct Mock {
        rules: HashMap<String, StateNotify>,
        events: Mutex<Vec<Event>>,
        handle_counter: Mutex<u64>,
        /// `None` = sends succeed; `Some(maybe_delivered)` = every send fails,
        /// with that delivery certainty (drives the retry-backoff branch).
        send_err: Mutex<Option<bool>>,
    }

    impl Mock {
        /// Reaction-window-only rules, matching the pre-AFK threshold behavior.
        fn with(thresholds: &[(&str, u64)]) -> Arc<Self> {
            Self::with_rules(&thresholds.iter().map(|(k, v)| (*k, StateNotify { afk_window_ms: None, reaction_window_ms: Some(*v) })).collect::<Vec<_>>())
        }
        fn with_rules(rules: &[(&str, StateNotify)]) -> Arc<Self> {
            Arc::new(Self {
                rules: rules.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
                events: Mutex::new(vec![]),
                handle_counter: Mutex::new(0),
                send_err: Mutex::new(None),
            })
        }
        fn events(&self) -> Vec<Event> {
            self.events.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Notifier for Mock {
        fn channel_name(&self) -> &'static str { "mock" }
        fn is_enabled(&self) -> bool { true }
        fn state_rules(&self) -> HashMap<String, StateNotify> { self.rules.clone() }
        async fn send(&self, session: &AgentSession) -> Result<String, SendError> {
            if let Some(maybe_delivered) = *self.send_err.lock().unwrap() {
                return Err(SendError { maybe_delivered, source: anyhow::anyhow!("boom") });
            }
            let mut c = self.handle_counter.lock().unwrap();
            *c += 1;
            let handle = format!("h{}", *c);
            self.events.lock().unwrap().push(Event::Send {
                id: session.id.clone(),
                for_status: session.status,
                handle: handle.clone(),
            });
            Ok(handle)
        }
        async fn dismiss(&self, handle: &str) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(Event::Dismiss { handle: handle.to_string() });
            Ok(())
        }
    }

    fn session(id: &str, status: Status, state_entered_at: i64) -> AgentSession {
        AgentSession {
            id: id.to_string(),
            status,
            status_before_working: Status::Idle,
            label: String::new(),
            original_prompt: None,
            task_started_at: 0,
            dialog: Vec::new(),
            source: "test".to_string(),
            model: None,
            input_tokens: None,
            reported_window: None,
            updated: state_entered_at,
            state_entered_at,
            working_accumulated_ms: 0,
            waiting_backstop_armed: false,
            display_name: None,
            origin: None,
            instruction_drift: false,
            canary: crate::state::Canary::Off,
            attended_at: None,
            reply_complete: false,
            content_seen_at: None,
            origin_label: None,
            relay_exchange_from: None,
            held_question: None,
            delegated_task: None,
            message_line: None,
            clean_claim_at: None,
            read: false,
            name_shared_by: None,
            controlled: false,
            worker_of: None,
            workers_waiting: None,
            nested: false,
            row_line: None,
            context_window: None,
            task_lines: Vec::new(),
            dialog_rev: 0,
            shown_name: String::new(),
            subagent_gate: None,
            terminal_stale_at: None,
        }
    }

    /// A session carrying a final assistant message of `assistant_text` — the
    /// text `read_burden_text` measures for the reading-time delay.
    fn session_with_message(id: &str, status: Status, state_entered_at: i64, assistant_text: &str) -> AgentSession {
        let mut s = session(id, status, state_entered_at);
        s.dialog.push(DialogEntry {
            role: DialogRole::Assistant,
            text: assistant_text.to_string(),
            timestamp: state_entered_at,
            status,
            task_start: false,
            boundary: None,
        });
        s
    }

    #[tokio::test]
    async fn sends_when_threshold_elapsed_and_no_outstanding() {
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        let sessions = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 60_000, None, 0, false, 0, true).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out["s1"].for_status, Status::Blocked);
        assert_eq!(out["s1"].handle, "h1");
        assert!(matches!(m.events()[0], Event::Send { .. }));
    }

    #[tokio::test]
    async fn does_not_send_before_threshold() {
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        let sessions = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 59_999, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert!(m.events().is_empty());
    }

    #[tokio::test]
    async fn a_controlled_row_neither_fires_nor_keeps_a_ping() {
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        let mut held = session("s1", Status::Blocked, 0);
        held.controlled = true;
        reconcile(m.as_ref(), &[held.clone()], &mut out, &mut HashMap::new(), 600_000, None, 0, true, 0, true).await;
        assert!(out.is_empty() && m.events().is_empty(), "not even under high alert");

        // A ping sent before the controller took the session over is withdrawn.
        out.insert("s1".to_string(), Outstanding { handle: "h1".into(), for_status: Status::Blocked });
        reconcile(m.as_ref(), &[held.clone()], &mut out, &mut HashMap::new(), 600_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert_eq!(m.events(), vec![Event::Dismiss { handle: "h1".into() }]);

        // Released still blocked on a question, the row asks the user again.
        held.controlled = false;
        reconcile(m.as_ref(), &[held], &mut out, &mut HashMap::new(), 600_000, None, 0, false, 0, true).await;
        assert_eq!(out["s1"].for_status, Status::Blocked);
    }

    #[tokio::test]
    async fn noop_when_outstanding_matches_current_state() {
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        out.insert(
            "s1".to_string(),
            Outstanding { handle: "h1".into(), for_status: Status::Blocked, },
        );
        let sessions = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 120_000, None, 0, false, 0, true).await;
        assert_eq!(out.len(), 1);
        assert!(m.events().is_empty(), "no events when nothing changes");
    }

    #[tokio::test]
    async fn dismisses_when_session_transitions_to_different_state() {
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        out.insert(
            "s1".to_string(),
            Outstanding { handle: "h9".into(), for_status: Status::Blocked, },
        );
        let sessions = vec![session("s1", Status::Working, 100_000)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 120_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert_eq!(m.events(), vec![Event::Dismiss { handle: "h9".into() }]);
    }

    #[tokio::test]
    async fn dismisses_when_session_vanishes_from_snapshot() {
        // This is the "user clicked × on the widget row" path — session
        // disappears entirely from AppState::snapshot().
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        out.insert(
            "s1".to_string(),
            Outstanding { handle: "h7".into(), for_status: Status::Blocked, },
        );
        let sessions: Vec<AgentSession> = vec![];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 120_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert_eq!(m.events(), vec![Event::Dismiss { handle: "h7".into() }]);
    }

    #[tokio::test]
    async fn session_vanishes_mid_threshold_is_noop() {
        // User clicks × 30s into a 60s threshold; no outstanding exists yet.
        let m = Mock::with(&[("blocked", 60_000)]);
        let mut out = HashMap::new();
        let sessions: Vec<AgentSession> = vec![];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 30_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert!(m.events().is_empty());
    }

    #[tokio::test]
    async fn threshold_zero_means_silent() {
        let m = Mock::with(&[("blocked", 0)]);
        let mut out = HashMap::new();
        let sessions = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 1_000_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert!(m.events().is_empty());
    }

    #[tokio::test]
    async fn missing_threshold_key_means_silent() {
        let m = Mock::with(&[("error", 60_000)]);
        let mut out = HashMap::new();
        let sessions = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 1_000_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert!(m.events().is_empty());
    }

    #[tokio::test]
    async fn send_failure_leaves_no_outstanding_so_next_tick_retries() {
        // A definitely-not-delivered failure (connect error / API rejection).
        let m = Mock::with(&[("blocked", 60_000)]);
        *m.send_err.lock().unwrap() = Some(false);
        let mut out = HashMap::new();
        let mut backoff = HashMap::new();
        let sessions = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut backoff, 60_000, None, 0, false, 0, true).await;
        assert!(out.is_empty(), "failed send must not populate outstanding");
        assert!(backoff.is_empty(), "not-delivered failure sets no hold → next tick retries promptly");
    }

    #[tokio::test]
    async fn maybe_delivered_failure_backs_off_then_retries_after_window() {
        // A read timeout: the ping may already have landed, so the next tick must
        // NOT resend immediately — it holds for the backoff window, then retries.
        let m = Mock::with(&[("done", 60_000)]);
        *m.send_err.lock().unwrap() = Some(true);
        let mut out = HashMap::new();
        let mut backoff = HashMap::new();
        let sessions = vec![session("s1", Status::Done, 0)];
        // Window elapsed → attempt; the send times out (maybe delivered).
        reconcile(m.as_ref(), &sessions, &mut out, &mut backoff, 60_000, None, 0, false, 0, true).await;
        assert!(out.is_empty());
        assert!(m.events().is_empty(), "a failed send emits no Send event");
        assert!(matches!(backoff.get("s1"), Some(h) if h.for_status == Status::Done), "maybe-delivered failure sets a retry hold");
        // Channel recovers, but we're still inside the hold → no retry.
        *m.send_err.lock().unwrap() = None;
        reconcile(m.as_ref(), &sessions, &mut out, &mut backoff, 60_000 + 1_000, None, 0, false, 0, true).await;
        assert!(m.events().is_empty(), "no retry while the hold is active");
        assert!(out.is_empty());
        // Past the hold → retries and succeeds, clearing the hold.
        reconcile(m.as_ref(), &sessions, &mut out, &mut backoff, 60_000 + UNCERTAIN_RETRY_BACKOFF_MS + 1, None, 0, false, 0, true).await;
        assert_eq!(out.len(), 1, "retries once the backoff window elapses");
        assert!(!backoff.contains_key("s1"), "a successful send clears the hold");
    }

    #[tokio::test]
    async fn retry_hold_cleared_when_state_changes_so_new_state_pings_promptly() {
        // A hold is scoped to the state that failed; a *new* actionable state
        // must ping at once rather than inheriting the old state's backoff.
        let m = Mock::with(&[("done", 60_000), ("blocked", 60_000)]);
        *m.send_err.lock().unwrap() = Some(true);
        let mut out = HashMap::new();
        let mut backoff = HashMap::new();
        let done = vec![session("s1", Status::Done, 0)];
        reconcile(m.as_ref(), &done, &mut out, &mut backoff, 60_000, None, 0, false, 0, true).await;
        assert!(matches!(backoff.get("s1"), Some(h) if h.for_status == Status::Done));
        // Same session is now Blocked; channel recovered.
        *m.send_err.lock().unwrap() = None;
        let blocked = vec![session("s1", Status::Blocked, 0)];
        reconcile(m.as_ref(), &blocked, &mut out, &mut backoff, 60_000, None, 0, false, 0, true).await;
        assert_eq!(out.len(), 1, "the new Blocked state pings promptly");
        assert_eq!(out["s1"].for_status, Status::Blocked);
    }

    // -------- fire_reason (per-state AFK + reaction rule) --------
    // These pass reading_ms = 0 (scaling disabled), so they pin the base-window
    // behavior; the reading-time cases live in the section further below.

    const AFK_ONLY: StateNotify = StateNotify { afk_window_ms: Some(60_000), reaction_window_ms: None };
    const BOTH: StateNotify = StateNotify { afk_window_ms: Some(60_000), reaction_window_ms: Some(120_000) };

    #[test]
    fn afk_fires_when_idle_past_window_and_no_input_since_state_began() {
        // 10s into the state, user idle 70s — away the whole time, fires.
        assert_eq!(fire_reason(&AFK_ONLY, 10_000, Some(70_000), 0), Some("afk"));
    }

    #[test]
    fn afk_suppressed_when_user_active_since_state_began() {
        // Idle 30s but the state has lasted 50s → there was input 30s ago,
        // i.e. after the state began → "saw it", never fire via AFK.
        assert_eq!(fire_reason(&AFK_ONLY, 50_000, Some(30_000), 0), None);
    }

    #[test]
    fn afk_credits_idle_accrued_before_state_began() {
        // Discussion example: idle X/3 at T_state, X=60s. Fires at 2X/3 in,
        // when total idle first reaches X — not after a full X wait.
        // At 40s in, idle = 20s(before) + 40s = 60s → fires.
        assert_eq!(fire_reason(&AFK_ONLY, 40_000, Some(60_000), 0), Some("afk"));
        // At 39s in, idle = 59s < 60s → not yet.
        assert_eq!(fire_reason(&AFK_ONLY, 39_000, Some(59_000), 0), None);
    }

    #[test]
    fn afk_skipped_when_idle_unknown() {
        assert_eq!(fire_reason(&AFK_ONLY, 999_999, None, 0), None);
    }

    #[test]
    fn reaction_backstop_fires_regardless_of_presence() {
        // User active (idle 0), but the reaction window has elapsed → fire.
        assert_eq!(fire_reason(&BOTH, 120_000, Some(0), 0), Some("reaction"));
        // Before the backstop and not AFK → nothing.
        assert_eq!(fire_reason(&BOTH, 119_999, Some(0), 0), None);
    }

    #[test]
    fn afk_wins_when_both_could_fire() {
        // AFK trips well before the 120s backstop.
        assert_eq!(fire_reason(&BOTH, 65_000, Some(65_000), 0), Some("afk"));
    }

    #[test]
    fn no_windows_set_never_fires() {
        let none = StateNotify { afk_window_ms: None, reaction_window_ms: None };
        assert_eq!(fire_reason(&none, 1_000_000, Some(1_000_000), 0), None);
        // Zero is treated as unset for both windows.
        let zeros = StateNotify { afk_window_ms: Some(0), reaction_window_ms: Some(0) };
        assert_eq!(fire_reason(&zeros, 1_000_000, Some(1_000_000), 0), None);
    }

    // -------- reading-time scaling (reading_time_ms / read_burden_text / fire_reason) --------

    #[test]
    fn reading_time_ms_scales_by_char_count_and_caps() {
        // 300 chars at 15 cps → 20s.
        assert_eq!(reading_time_ms(&"x".repeat(300), 15, READING_CAP_MS), 20_000);
        // Empty / whitespace-only → 0 (behaves as today).
        assert_eq!(reading_time_ms("", 15, READING_CAP_MS), 0);
        assert_eq!(reading_time_ms("   \n\t ", 15, READING_CAP_MS), 0);
        // A wall of text saturates at the cap, never deferring a ping forever.
        assert_eq!(reading_time_ms(&"x".repeat(1_000_000), 15, READING_CAP_MS), READING_CAP_MS);
        // speed 0 disables the scaling regardless of length.
        assert_eq!(reading_time_ms(&"x".repeat(9_000), 0, READING_CAP_MS), 0);
    }

    #[test]
    fn read_burden_text_prefers_last_assistant_then_falls_back_to_label() {
        // blocked/done: the full final assistant turn drives the burden.
        let s = session_with_message("s", Status::Done, 0, "the full multi-paragraph answer");
        assert_eq!(read_burden_text(&s), "the full multi-paragraph answer");
        // No assistant entry (a PreToolUse/permission blocked row) → the label,
        // which there IS the question.
        let mut q = session("s", Status::Blocked, 0);
        q.label = "Can I run bash: pytest?".into();
        assert_eq!(read_burden_text(&q), "Can I run bash: pytest?");
        // A whitespace-only assistant entry also falls back to the label.
        let mut w = session_with_message("s", Status::Blocked, 0, "   ");
        w.label = "has a question".into();
        assert_eq!(read_burden_text(&w), "has a question");
    }

    #[test]
    fn read_burden_text_error_uses_label_not_prior_turn() {
        // A StopFailure Error row still holds the PRIOR successful turn's (long)
        // assistant text, but the actionable content is the short failure kind in
        // `label` — so error reads its label and isn't delayed by the old turn.
        let mut s = session_with_message("s", Status::Error, 0, &"x".repeat(5_000));
        s.label = "api error".into();
        assert_eq!(read_burden_text(&s), "api error");
    }

    /// A row an agent message began, settled before its reply is flushed: the
    /// budget is the settled task the ping shows, not the envelope in `label`.
    #[test]
    fn read_burden_text_never_measures_an_envelope() {
        let envelope = "<cross-session-message from=\"uds:/tmp/cc-socks/1.sock\" from-name=\"a\" from-mode=\"prompting\"> placeholder message </cross-session-message>";
        let mut s = session("s", Status::Done, 0);
        s.label = envelope.into();
        s.original_prompt = Some(envelope.into());
        s.delegated_task = Some("add a caption".into());
        assert_eq!(read_burden_text(&s), "add a caption");
    }

    #[test]
    fn fire_reason_afk_deferred_by_reading_budget() {
        // 100s reading budget on top of the 60s AFK window → a present silent
        // reader (idle == time_in_state) can't trip AFK until idle >= 160s.
        assert_eq!(fire_reason(&AFK_ONLY, 90_000, Some(90_000), 100_000), None);
        assert_eq!(fire_reason(&AFK_ONLY, 160_000, Some(160_000), 100_000), Some("afk"));
    }

    #[test]
    fn fire_reason_reaction_backstop_deferred_by_reading_budget() {
        // 60s reading budget pushes the 120s backstop out to 180s.
        assert_eq!(fire_reason(&BOTH, 120_000, Some(0), 60_000), None);
        assert_eq!(fire_reason(&BOTH, 180_000, Some(0), 60_000), Some("reaction"));
    }

    #[test]
    fn fire_reason_reading_budget_never_resurrects_a_disabled_window() {
        // AFK-only rule: no reaction window, so no length of message makes the
        // backstop fire — the r > 0 gate runs before the reading_ms addition.
        assert_eq!(fire_reason(&AFK_ONLY, 10_000_000, Some(0), 100_000), None);
    }

    #[tokio::test]
    async fn reconcile_defers_afk_ping_while_reading_long_message() {
        // done, AFK-only 60s. A 1500-char answer at 15 cps adds a 100s reading
        // budget, so the AFK ping holds until idle >= 160s even though the "saw
        // it" guard is satisfied the whole time (present, silent reader).
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let text = "x".repeat(1_500);
        let sessions = vec![session_with_message("s1", Status::Done, 0, &text)];
        let mut out = HashMap::new();
        // 90s in, idle 90s: today this fires (idle > 60s); now suppressed mid-read.
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 90_000, Some(90_000), 15, false, 0, true).await;
        assert!(out.is_empty(), "present reader of a long message isn't pinged mid-read");
        // 170s in, idle 170s: past the 60s + 100s budget → fires.
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 170_000, Some(170_000), 15, false, 0, true).await;
        assert_eq!(out.len(), 1, "fires once the reading budget elapses");
    }

    #[tokio::test]
    async fn reconcile_error_ping_not_deferred_by_prior_long_turn() {
        // Error row whose dialog still holds a 5000-char prior turn. Because error
        // reads its short label, the reading budget is ~0 and the actionable
        // backstop (60s) still fires promptly — not delayed toward the cap.
        let m = Mock::with_rules(&[("error", StateNotify { afk_window_ms: Some(60_000), reaction_window_ms: Some(60_000) })]);
        let mut s = session_with_message("s1", Status::Error, 0, &"x".repeat(5_000));
        s.label = "api error".into();
        let sessions = vec![s];
        let mut out = HashMap::new();
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 61_000, Some(0), 15, false, 0, true).await;
        assert_eq!(out.len(), 1, "error backstop fires off its short label, not the stale long turn");
    }

    #[test]
    fn a_state_that_began_before_this_process_did_was_restored_not_observed() {
        // No flag marks a restored row and none is needed: `apply_set` stamps
        // `state_entered_at = now` on every status change, so only a restore can
        // produce a state older than the process.
        assert!(!state_observed_here(9_999, 10_000));
        assert!(state_observed_here(10_000, 10_000), "created at the instant we started");
        assert!(state_observed_here(20_000, 10_000));
    }

    #[tokio::test]
    async fn a_restored_row_is_not_re_announced_but_its_next_real_state_is() {
        // A `Blocked` row restored off a tab title arrives hours past its
        // reaction backstop, so without the guard the first tick after every
        // deploy would ping the whole board — re-announcing states the dashboard
        // that wrote those glyphs already had its own chance to announce, and
        // whose earlier messages this process can no longer revoke.
        let m = Mock::with_rules(&[("blocked", StateNotify { afk_window_ms: Some(60_000), reaction_window_ms: Some(120_000) })]);
        let restored = vec![session("s1", Status::Blocked, 1_000)];
        let mut out = HashMap::new();
        reconcile(m.as_ref(), &restored, &mut out, &mut HashMap::new(), 5_000_000, Some(0), 0, false, 900_000, true).await;
        assert!(out.is_empty(), "a state this process never saw begin is not announced");

        // The suppression is scoped to that state, not to the row: the moment the
        // agent does anything, `state_entered_at` moves and the guard lifts.
        let acted = vec![session("s1", Status::Blocked, 1_000_000)];
        reconcile(m.as_ref(), &acted, &mut out, &mut HashMap::new(), 5_000_000, Some(0), 0, false, 900_000, true).await;
        assert_eq!(out.len(), 1, "a state entered while we were running still fires");
    }

    #[tokio::test]
    async fn reconcile_fires_done_via_afk_when_user_away() {
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();
        // Done for 10s, user idle 70s (away since before it finished).
        let sessions = vec![session("s1", Status::Done, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 10_000, Some(70_000), 0, false, 0, true).await;
        assert_eq!(out.len(), 1, "AFK path fires done");
        assert_eq!(out["s1"].for_status, Status::Done);
    }

    /// A `Done` row whose final reply flushed at `flushed_at` and which the user
    /// read at `read_at`. Both timestamps matter: `attention` compares the read
    /// against the newest assistant entry, not against the status change.
    fn read_done(id: &str, flushed_at: i64, read_at: i64) -> AgentSession {
        let mut s = session(id, Status::Done, 0);
        s.dialog.push(DialogEntry { role: DialogRole::Assistant, text: String::new(), timestamp: flushed_at, status: Status::Done, task_start: false, boundary: None });
        s.attended_at = Some(read_at);
        s
    }

    #[tokio::test]
    async fn reading_a_finished_row_revokes_the_ping_already_sent_for_it() {
        // The reachable half under the shipped defaults. `done` is AFK-only, and
        // the AFK path already declines a *read* row on its own (see the test
        // below), so what the read verdict adds here is revocation: a ping that
        // fired while the user was away is deleted once they come back and read
        // the session, rather than sitting on the phone until the agent moves on.
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();

        // Away since before it finished: the ping fires.
        let unread = {
            let mut s = read_done("s1", 2_000, 0);
            s.attended_at = None;
            vec![s]
        };
        reconcile(m.as_ref(), &unread, &mut out, &mut HashMap::new(), 61_000, Some(161_000), 0, false, 0, true).await;
        assert_eq!(out.len(), 1, "an unread finished row still pings when the user was away");

        // They come back and read it. The message goes.
        let read = vec![read_done("s1", 2_000, 210_000)];
        reconcile(m.as_ref(), &read, &mut out, &mut HashMap::new(), 211_000, Some(1_000), 0, false, 0, true).await;
        assert!(out.is_empty(), "the outstanding done ping is dismissed once read");
        assert!(m.events().iter().any(|e| matches!(e, Event::Dismiss { handle } if handle == "h1")), "dismiss reached the notifier");
    }

    #[tokio::test]
    async fn reading_a_row_whose_reply_flushed_before_stop_revokes_its_ping() {
        // The order Claude Code usually writes in: the reply is on the row before
        // `Stop` settles it, so `content_at` never passes the state's start and
        // only `reply_complete` says the reply is there.
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();
        out.insert("s1".to_string(), Outstanding { handle: "h1".into(), for_status: Status::Done });
        let mut s = read_done("s1", -50, 30_000);
        s.reply_complete = true;
        reconcile(m.as_ref(), &[s], &mut out, &mut HashMap::new(), 31_000, Some(1_000), 0, false, 0, true).await;
        assert!(out.is_empty(), "the read covers the reply, so the ping goes");
        assert_eq!(m.events(), vec![Event::Dismiss { handle: "h1".into() }]);
    }

    #[tokio::test]
    async fn the_afk_window_already_declines_a_read_row_without_the_verdict() {
        // Why the paragraph above says "revocation" and not "suppression". AFK
        // needs `idle >= time_in_state`, and a read stamp trails real input at or
        // after the row entered `Done`, so idle can never overtake time-in-state
        // for a row that was read. Pinned so the claim in `reconcile`'s comment
        // stays true if either term is ever loosened.
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();
        // Done at 0, read at 60s, now 180s → idle 120s: past the 60s window, but
        // short of the 180s the row has been sitting there.
        let sessions = vec![read_done("s1", 2_000, 60_000)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 180_000, Some(120_000), 0, false, 0, false).await;
        assert!(out.is_empty(), "AFK declines it even with the read verdict switched off");
    }

    #[tokio::test]
    async fn a_read_row_is_not_restated_as_idle_so_an_idle_rule_cannot_fire_for_it() {
        // The reason this is a verdict rather than the display path's `read`
        // rewrite. `idle` is a documented, user-settable rule key, so flipping a
        // read row's status here would let a configured `states.idle` fire
        // *because* the user read it — the opposite of what the feature promises.
        let m = Mock::with_rules(&[
            ("done", AFK_ONLY),
            ("idle", StateNotify { afk_window_ms: None, reaction_window_ms: Some(300_000) }),
        ]);
        let mut out = HashMap::new();
        let sessions = vec![read_done("s1", 2_000, 30_000)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 400_000, Some(1_000), 0, false, 0, true).await;
        assert!(out.is_empty(), "reading a session must not produce a ping");
        assert!(m.events().is_empty());
    }

    #[tokio::test]
    async fn a_read_landing_before_the_reply_flushed_neither_suppresses_nor_revokes() {
        // `Stop` settled the row `Done` before Claude Code wrote the final reply,
        // so a read in that gap saw nothing. The widget lets such a read stand and
        // corrects itself when the text arrives; here it must not, because the
        // correction would delete a delivered message and then send a second one.
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();
        // Read at 1.5s, nothing flushed yet: `content_at` is still the status change.
        let mut s = session("s1", Status::Done, 0);
        s.attended_at = Some(1_500);
        assert_eq!(s.attention(), Attention::Seen, "the display would call this read");
        reconcile(m.as_ref(), &[s], &mut out, &mut HashMap::new(), 61_000, Some(161_000), 0, false, 0, true).await;
        assert_eq!(out.len(), 1, "a read of text that had not arrived does not suppress the ping");
    }

    #[tokio::test]
    async fn reconcile_suppresses_done_when_user_present() {
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();
        // Done for 10s but user touched the machine 2s ago → saw it.
        let sessions = vec![session("s1", Status::Done, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 10_000, Some(2_000), 0, false, 0, true).await;
        assert!(out.is_empty(), "present user => no done ping");
        assert!(m.events().is_empty());
    }

    #[tokio::test]
    async fn high_alert_fires_instantly_ignoring_windows_and_reading_budget() {
        // done is AFK-only 60s; a present user (idle 0) with a long unread
        // message would never ping normally. High alert fires it the instant the
        // state is entered, regardless of presence or reading budget.
        let m = Mock::with_rules(&[("done", AFK_ONLY)]);
        let mut out = HashMap::new();
        let sessions = vec![session_with_message("s1", Status::Done, 0, &"x".repeat(5_000))];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 0, Some(0), 15, true, 0, true).await;
        assert_eq!(out.len(), 1, "high alert pings immediately");
        assert_eq!(out["s1"].for_status, Status::Done);
    }

    #[tokio::test]
    async fn high_alert_does_not_resurrect_a_disabled_state() {
        // A state silenced by zeroing both windows stays silent even under high
        // alert — high alert only accelerates pings that are already configured.
        let m = Mock::with_rules(&[("done", StateNotify { afk_window_ms: Some(0), reaction_window_ms: Some(0) })]);
        let mut out = HashMap::new();
        let sessions = vec![session("s1", Status::Done, 0)];
        reconcile(m.as_ref(), &sessions, &mut out, &mut HashMap::new(), 0, Some(0), 0, true, 0, true).await;
        assert!(out.is_empty(), "disabled state stays silent under high alert");
        assert!(m.events().is_empty());
    }

    #[test]
    fn rule_notifies_reflects_any_positive_window() {
        assert!(rule_notifies(&StateNotify { afk_window_ms: Some(1), reaction_window_ms: None }));
        assert!(rule_notifies(&StateNotify { afk_window_ms: None, reaction_window_ms: Some(1) }));
        assert!(!rule_notifies(&StateNotify { afk_window_ms: Some(0), reaction_window_ms: Some(0) }));
        assert!(!rule_notifies(&StateNotify { afk_window_ms: None, reaction_window_ms: None }));
    }

    #[test]
    fn status_key_is_exhaustive() {
        assert_eq!(status_key(Status::Idle), "idle");
        assert_eq!(status_key(Status::Working), "working");
        assert_eq!(status_key(Status::Blocked), "blocked");
        assert_eq!(status_key(Status::Done), "done");
        assert_eq!(status_key(Status::Error), "error");
    }

    #[test]
    fn every_message_tags_the_machine_lowercased() {
        let s = session("proj", Status::Done, 0);
        assert_eq!(build_message_text(&s, "AIR"), "[proj:air] done");
        assert_eq!(build_message_text(&s, "  "), "[proj] done");
        assert!(build_drift_message(&s, "AIR").starts_with("⚠ [proj:air] instruction drift"));
        assert!(build_stale_tab_message(&s, "AIR", "x").starts_with("⚠ [proj:air] its terminal tab"));
        assert!(build_shared_row_message(&s, "AIR").starts_with("⚠ [proj:air] two or more Claude Code sessions"));
        let w = windows();
        assert_eq!(build_context_message(&ctx_session("proj", "m", 144_000), "AIR", &w).as_deref(), Some("[proj:air] context 72% (144k/200k)"));
    }

    #[test]
    fn message_text_omits_label_line_when_empty() {
        let s = session("proj", Status::Blocked, 0);
        assert_eq!(build_message_text(&s, ""), "[proj] blocked");
    }

    #[test]
    fn message_text_includes_label_when_present() {
        let mut s = session("proj", Status::Blocked, 0);
        s.label = "Can I run bash: pytest?".into();
        assert_eq!(
            build_message_text(&s, ""),
            "[proj] blocked\nCan I run bash: pytest?"
        );
    }

    #[test]
    fn message_text_uses_custom_display_name_when_set() {
        let mut s = session("proj", Status::Blocked, 0);
        s.display_name = Some("printlab".into());
        assert_eq!(build_message_text(&s, ""), "[printlab] blocked");
    }

    #[test]
    fn message_text_treats_whitespace_only_label_as_empty() {
        let mut s = session("proj", Status::Done, 0);
        s.label = "   ".into();
        assert_eq!(build_message_text(&s, ""), "[proj] done");
    }

    #[test]
    fn message_text_done_shows_task_not_stale_blocked_label() {
        // A row that was Blocked ("needs approval: tool") then settled Done keeps
        // that label (the Stop event carried none), but the done message must
        // show the original task, mirroring the dashboard row — not the stale
        // approval text that made the ping read "done\nneeds approval: tool".
        let mut s = session("printlab", Status::Done, 0);
        s.label = "needs approval: tool".into();
        s.original_prompt = Some("add the print queue page".into());
        assert_eq!(build_message_text(&s, ""), "[printlab] done\nadd the print queue page");
    }

    #[test]
    fn message_text_done_falls_back_to_label_without_original_prompt() {
        // No original_prompt captured → fall back to the label so the line isn't lost.
        let mut s = session("proj", Status::Done, 0);
        s.label = "wrapped up the refactor".into();
        assert_eq!(build_message_text(&s, ""), "[proj] done\nwrapped up the refactor");
    }

    #[test]
    fn message_text_blocked_still_shows_label_over_original_prompt() {
        // For an actionable state the user wants the current question, not the task.
        let mut s = session("proj", Status::Blocked, 0);
        s.label = "Can I run bash: pytest?".into();
        s.original_prompt = Some("add pytest coverage".into());
        assert_eq!(build_message_text(&s, ""), "[proj] blocked\nCan I run bash: pytest?");
    }

    fn ctx_session(id: &str, model: &str, tokens: u64) -> AgentSession {
        let mut s = session(id, Status::Working, 0);
        s.model = Some(model.to_string());
        s.input_tokens = Some(tokens);
        s
    }

    fn windows() -> HashMap<String, u64> {
        [("m".to_string(), 200_000u64)].into_iter().collect()
    }

    #[test]
    fn a_reported_window_outranks_the_configured_one_for_its_model_only() {
        let mut s = ctx_session("s", "m", 100_000);
        s.reported_window = Some(crate::state::ReportedWindow { model: "m".into(), tokens: 1_000_000 });
        assert_eq!(context_percent(&s, &windows()), Some(10.0));
        // After a switch the reported window is another model's.
        s.model = Some("m-2".into());
        assert_eq!(session_window(&s, &windows()), Some(200_000), "falls back to the configured prefix match");
    }

    #[test]
    fn context_percent_mirrors_frontend_math() {
        let w = windows();
        assert_eq!(context_percent(&ctx_session("s", "m", 100_000), &w), Some(50.0));
        // No tokens, unknown model, or unknown window all yield None.
        assert_eq!(context_percent(&session("s", Status::Working, 0), &w), None);
        assert_eq!(context_percent(&ctx_session("s", "other", 100_000), &w), None);
    }

    #[test]
    fn window_for_matches_longest_prefix() {
        let w: HashMap<String, u64> = [
            ("claude-opus".to_string(), 1_000_000u64),
            ("claude".to_string(), 200_000),
            ("claude-sonnet-4-6".to_string(), 500_000),
        ]
        .into_iter()
        .collect();
        // Family prefixes cover unlisted releases.
        assert_eq!(window_for("claude-opus-4-8", &w), Some(1_000_000));
        assert_eq!(window_for("claude-haiku-4-5", &w), Some(200_000));
        // Exact id beats its family prefix.
        assert_eq!(window_for("claude-sonnet-4-6", &w), Some(500_000));
        // No prefix match at all.
        assert_eq!(window_for("gpt-5", &w), None);
        // Zero-valued entries are skipped, falling through to shorter prefixes.
        let z: HashMap<String, u64> = [("claude-opus".to_string(), 0u64), ("claude".to_string(), 200_000)].into_iter().collect();
        assert_eq!(window_for("claude-opus-4-8", &z), Some(200_000));
    }

    #[test]
    fn default_window_map_reflects_1m_default_on_the_claude_5_family_only() {
        // Regression: claude-sonnet-5's 1M window is the default (not a beta
        // opt-in like 4.x), so a real session's tokens/window ratio was
        // landing over 200% before "claude-sonnet-5"/"claude-fable" were added.
        let w = crate::config::Config::default().context_window_tokens;
        assert_eq!(window_for("claude-opus-5", &w), Some(1_000_000));
        assert_eq!(window_for("claude-sonnet-5", &w), Some(1_000_000));
        assert_eq!(window_for("claude-sonnet-5-20260630", &w), Some(1_000_000));
        assert_eq!(window_for("claude-fable-5", &w), Some(1_000_000));
        // 4.x sonnet's 1M window is a beta opt-in over its 200k default —
        // the dashboard has no signal the beta header was used, so it must
        // keep assuming the smaller default rather than over-crediting it.
        assert_eq!(window_for("claude-sonnet-4-5-20250929", &w), Some(200_000));
        assert_eq!(window_for("claude-haiku-4-5", &w), Some(200_000));
    }

    /// Apply a reconcile result to the outstanding map the way the manager loop
    /// does: drop dismissed ids, register a fake handle for each sent session.
    fn apply(outstanding: &mut HashMap<String, String>, to_dismiss: Vec<String>, to_send: Vec<&AgentSession>) {
        for id in to_dismiss {
            outstanding.remove(&id);
        }
        for s in to_send {
            outstanding.insert(s.id.clone(), format!("h-{}", s.id));
        }
    }

    fn sent_ids(to_send: &[&AgentSession]) -> Vec<String> {
        to_send.iter().map(|s| s.id.clone()).collect()
    }

    #[test]
    fn context_alert_fires_once_then_dismisses_on_drop() {
        let w = windows();
        let mut out = HashMap::new();
        // 80% threshold, session at 90% — sends, no dismissals.
        let over = vec![ctx_session("s", "m", 180_000)];
        let (dismiss, send) = context_reconcile(80.0, &over, &w, &out);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
        assert!(dismiss.is_empty());
        apply(&mut out, dismiss, send);
        // Still over next tick — no re-send, no dismiss.
        let (dismiss, send) = context_reconcile(80.0, &over, &w, &out);
        assert!(send.is_empty() && dismiss.is_empty());
        // Drops below (new task / clear) — the live alert is dismissed.
        let under = vec![ctx_session("s", "m", 20_000)];
        let (dismiss, send) = context_reconcile(80.0, &under, &w, &out);
        assert_eq!(dismiss, vec!["s".to_string()], "drop below threshold deletes the message");
        assert!(send.is_empty());
        apply(&mut out, dismiss, send);
        assert!(out.is_empty(), "re-armed");
        // Crosses again — sends again.
        let (_, send) = context_reconcile(80.0, &over, &w, &out);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
    }

    #[test]
    fn context_alert_fires_at_exact_threshold() {
        let w = windows();
        let out = HashMap::new();
        let s = vec![ctx_session("s", "m", 160_000)]; // exactly 80%
        let (_, send) = context_reconcile(80.0, &s, &w, &out);
        assert_eq!(send.len(), 1);
    }

    #[test]
    fn context_alert_below_threshold_is_silent() {
        let w = windows();
        let out = HashMap::new();
        let s = vec![ctx_session("s", "m", 100_000)]; // 50%
        let (dismiss, send) = context_reconcile(80.0, &s, &w, &out);
        assert!(send.is_empty() && dismiss.is_empty());
    }

    #[test]
    fn context_alert_disabled_dismisses_outstanding() {
        let w = windows();
        let out: HashMap<String, String> = [("s".to_string(), "h-s".to_string())].into_iter().collect();
        let s = vec![ctx_session("s", "m", 180_000)];
        // Threshold 0 disables: the live alert is dismissed even though usage
        // is still high, and nothing new is sent.
        let (dismiss, send) = context_reconcile(0.0, &s, &w, &out);
        assert_eq!(dismiss, vec!["s".to_string()]);
        assert!(send.is_empty());
    }

    #[test]
    fn context_alert_dismisses_when_session_vanishes() {
        let w = windows();
        let mut out = HashMap::new();
        let over = vec![ctx_session("s", "m", 180_000)];
        let (dismiss, send) = context_reconcile(80.0, &over, &w, &out);
        apply(&mut out, dismiss, send);
        // Session gone from snapshot — its alert is dismissed.
        let none: Vec<AgentSession> = vec![];
        let (dismiss, send) = context_reconcile(80.0, &none, &w, &out);
        assert_eq!(dismiss, vec!["s".to_string()]);
        assert!(send.is_empty());
    }

    #[test]
    fn context_alert_ignores_uncomputable_sessions() {
        let w = windows();
        let out = HashMap::new();
        // No model and no tokens — never alerts, never tracked.
        let s = vec![session("s", Status::Working, 0)];
        let (dismiss, send) = context_reconcile(80.0, &s, &w, &out);
        assert!(send.is_empty() && dismiss.is_empty());
    }

    #[test]
    fn drift_alert_fires_once_then_dismisses_when_cleared() {
        let mut out = HashMap::new();
        let mut s = session("s", Status::Done, 0);
        s.instruction_drift = true;
        let flagged = vec![s];
        // Flagged + enabled → sends once.
        let (dismiss, send) = drift_reconcile(true, &flagged, &out);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
        assert!(dismiss.is_empty());
        apply(&mut out, dismiss, send);
        // Still flagged next tick → no re-send.
        let (dismiss, send) = drift_reconcile(true, &flagged, &out);
        assert!(send.is_empty() && dismiss.is_empty());
        // Marker returns (flag cleared) → the live alert is dismissed, re-arming.
        let cleared = vec![session("s", Status::Done, 0)];
        let (dismiss, send) = drift_reconcile(true, &cleared, &out);
        assert_eq!(dismiss, vec!["s".to_string()]);
        assert!(send.is_empty());
    }

    #[test]
    fn drift_alert_disabled_sends_nothing_and_dismisses_outstanding() {
        let out: HashMap<String, String> = [("s".to_string(), "h-s".to_string())].into_iter().collect();
        let mut s = session("s", Status::Done, 0);
        s.instruction_drift = true;
        let flagged = vec![s];
        // Feature off: nothing sent, and any outstanding alert is dismissed.
        let (dismiss, send) = drift_reconcile(false, &flagged, &out);
        assert_eq!(dismiss, vec!["s".to_string()]);
        assert!(send.is_empty());
    }

    const STALE_DELAY: u64 = 600_000;

    fn stale_row(id: &str, since: i64) -> AgentSession {
        let mut s = session(id, Status::Working, 0);
        s.terminal_stale_at = Some(since);
        s
    }

    #[test]
    fn a_stale_tab_is_not_alerted_until_the_delay_has_run() {
        // The badge is on the row the moment the tab is caught; this window is the
        // chance to see it there and reset the tab before a phone buzzes.
        let out = HashMap::new();
        let rows = vec![stale_row("s", 0)];
        let (_, send) = stale_reconcile(Some(STALE_DELAY), &rows, &out, STALE_DELAY as i64 - 1);
        assert!(send.is_empty(), "still inside the window");
        let (_, send) = stale_reconcile(Some(STALE_DELAY), &rows, &out, STALE_DELAY as i64);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
    }

    #[test]
    fn stale_tab_alert_fires_once_then_dismisses_when_the_tab_recovers() {
        let mut out = HashMap::new();
        let flagged = vec![stale_row("s", 0)];
        let now = STALE_DELAY as i64;
        let (dismiss, send) = stale_reconcile(Some(STALE_DELAY), &flagged, &out, now);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
        assert!(dismiss.is_empty());
        apply(&mut out, dismiss, send);
        // Still stale next tick → no second buzz for one condition.
        let (dismiss, send) = stale_reconcile(Some(STALE_DELAY), &flagged, &out, now + 1_000);
        assert!(send.is_empty() && dismiss.is_empty());
        // The user resets the tab title → the stamp clears → the message is deleted.
        let recovered = vec![session("s", Status::Working, 0)];
        let (dismiss, send) = stale_reconcile(Some(STALE_DELAY), &recovered, &out, now + 2_000);
        assert_eq!(dismiss, vec!["s".to_string()]);
        assert!(send.is_empty());
    }

    #[test]
    fn a_null_or_zero_delay_turns_the_alert_off_and_dismisses_outstanding() {
        // The value is the switch, like `context_alert_percent`. Turning it off
        // must take a standing message with it rather than strand it in the chat.
        let out: HashMap<String, String> = [("s".to_string(), "h-s".to_string())].into_iter().collect();
        let flagged = vec![stale_row("s", 0)];
        for off in [None, Some(0)] {
            let (dismiss, send) = stale_reconcile(off, &flagged, &out, 10_000_000);
            assert_eq!(dismiss, vec!["s".to_string()], "{off:?}");
            assert!(send.is_empty(), "{off:?}");
        }
    }

    #[test]
    fn a_session_that_ends_while_flagged_has_its_alert_dismissed() {
        let out: HashMap<String, String> = [("gone".to_string(), "h".to_string())].into_iter().collect();
        let (dismiss, send) = stale_reconcile(Some(STALE_DELAY), &[], &out, 10_000_000);
        assert_eq!(dismiss, vec!["gone".to_string()]);
        assert!(send.is_empty());
    }

    #[test]
    fn drift_and_stale_alerts_do_not_cancel_each_other() {
        // Both flags can be set on one row, and each reconciler owns its own
        // message: clearing one must not delete the other's.
        let mut s = stale_row("s", 0);
        s.instruction_drift = true;
        let rows = vec![s];
        let empty = HashMap::new();
        let now = STALE_DELAY as i64;
        assert_eq!(sent_ids(&drift_reconcile(true, &rows, &empty).1), vec!["s".to_string()]);
        assert_eq!(sent_ids(&stale_reconcile(Some(STALE_DELAY), &rows, &empty, now).1), vec!["s".to_string()]);
        // Only the stale one is outstanding; the drift reconciler must not dismiss it.
        let stale_out: HashMap<String, String> = [("s".to_string(), "h".to_string())].into_iter().collect();
        assert!(drift_reconcile(true, &rows, &stale_out).0.is_empty(), "drift dismisses only its own");
    }

    const SHARED_DELAY: u64 = 60_000;

    fn shared(rows: &[(&str, i64)]) -> HashMap<String, i64> {
        rows.iter().map(|(id, at)| (id.to_string(), *at)).collect()
    }

    #[test]
    fn a_shared_row_is_not_alerted_until_the_delay_has_run() {
        // A probe started in the folder lived 13s; it must come and go unreported.
        let out = HashMap::new();
        let rows = vec![session("s", Status::Working, 0)];
        let since = shared(&[("s", 1_000)]);
        let (_, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &since, &out, 1_000 + SHARED_DELAY as i64 - 1);
        assert!(send.is_empty(), "still inside the window");
        let (_, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &since, &out, 1_000 + SHARED_DELAY as i64);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
    }

    #[test]
    fn a_row_with_one_session_is_never_alerted() {
        let rows = vec![session("s", Status::Working, 0)];
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &HashMap::new(), &HashMap::new(), 10_000_000);
        assert!(send.is_empty() && dismiss.is_empty());
    }

    #[test]
    fn shared_row_alert_fires_once_then_dismisses_when_back_to_one_session() {
        let mut out = HashMap::new();
        let rows = vec![session("s", Status::Working, 0)];
        let since = shared(&[("s", 0)]);
        let now = SHARED_DELAY as i64;
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &since, &out, now);
        assert_eq!(sent_ids(&send), vec!["s".to_string()]);
        assert!(dismiss.is_empty());
        apply(&mut out, dismiss, send);
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &since, &out, now + 1_000);
        assert!(send.is_empty() && dismiss.is_empty(), "one message per overlap");
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &HashMap::new(), &out, now + 2_000);
        assert_eq!(dismiss, vec!["s".to_string()], "the second session left");
        assert!(send.is_empty());
    }

    #[test]
    fn a_shared_row_absent_inside_a_clear_gap_keeps_its_alert() {
        // The `/clear` removed the row until its start; its members stay shared.
        let mut out: HashMap<String, String> = [("s".to_string(), "h".to_string())].into_iter().collect();
        let since = shared(&[("s", 0)]);
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &[], &since, &out, 10_000_000);
        assert!(dismiss.is_empty() && send.is_empty(), "no delete during the gap");
        let rows = vec![session("s", Status::Idle, 0)];
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &rows, &since, &out, 10_001_000);
        assert!(dismiss.is_empty() && send.is_empty(), "and no second buzz when the row is back");
        out.clear();
        let (_, send) = shared_reconcile(Some(SHARED_DELAY), &[], &since, &out, 10_002_000);
        assert!(send.is_empty(), "nothing to name a message after while the row is absent");
    }

    #[test]
    fn a_shared_row_whose_members_are_forgotten_has_its_alert_dismissed() {
        let out: HashMap<String, String> = [("gone".to_string(), "h".to_string())].into_iter().collect();
        let (dismiss, send) = shared_reconcile(Some(SHARED_DELAY), &[], &HashMap::new(), &out, 10_000_000);
        assert_eq!(dismiss, vec!["gone".to_string()]);
        assert!(send.is_empty());
    }

    #[test]
    fn a_null_or_zero_shared_delay_turns_the_alert_off_and_dismisses_outstanding() {
        let out: HashMap<String, String> = [("s".to_string(), "h-s".to_string())].into_iter().collect();
        let rows = vec![session("s", Status::Working, 0)];
        let since = shared(&[("s", 0)]);
        for off in [None, Some(0)] {
            let (dismiss, send) = shared_reconcile(off, &rows, &since, &out, 10_000_000);
            assert_eq!(dismiss, vec!["s".to_string()], "{off:?}");
            assert!(send.is_empty(), "{off:?}");
        }
    }

    #[test]
    fn shared_and_stale_alerts_do_not_cancel_each_other() {
        // One row with both messages out; the second session leaves. Only the
        // shared-row message goes, since the tab is still stale.
        let rows = vec![stale_row("s", 0)];
        let now = STALE_DELAY as i64;
        let out: HashMap<String, String> = [("s".to_string(), "h".to_string())].into_iter().collect();
        assert_eq!(shared_reconcile(Some(SHARED_DELAY), &rows, &HashMap::new(), &out, now).0, vec!["s".to_string()]);
        assert!(stale_reconcile(Some(STALE_DELAY), &rows, &out, now).0.is_empty());
    }

    #[test]
    fn a_maybe_delivered_hold_blocks_the_resend_until_it_expires() {
        let holds: HashMap<String, i64> = [("s".to_string(), 1_000 + UNCERTAIN_RETRY_BACKOFF_MS)].into_iter().collect();
        assert!(on_hold(&holds, "s", 1_000));
        assert!(on_hold(&holds, "s", 1_000 + UNCERTAIN_RETRY_BACKOFF_MS - 1));
        assert!(!on_hold(&holds, "s", 1_000 + UNCERTAIN_RETRY_BACKOFF_MS));
        assert!(!on_hold(&holds, "other", 1_000));
    }

    #[test]
    fn a_hold_is_dropped_when_it_expires_or_its_condition_clears() {
        // A row back to one session and shared again inside the backoff window
        // must alert for the new overlap rather than wait out the old hold.
        let until = 1_000 + UNCERTAIN_RETRY_BACKOFF_MS;
        let mut holds: HashMap<String, i64> = [("live".to_string(), until), ("cleared".to_string(), until)].into_iter().collect();
        prune_holds(&mut holds, 2_000, |id| id == "live");
        assert_eq!(holds.keys().collect::<Vec<_>>(), vec!["live"]);
        prune_holds(&mut holds, until, |_| true);
        assert!(holds.is_empty(), "expired");
    }

    #[test]
    fn shared_row_message_format() {
        assert_eq!(
            build_shared_row_message(&session("proj", Status::Working, 0), ""),
            "⚠ [proj] two or more Claude Code sessions are running in its folder; close the ones you are not using, since the row can follow only one of them."
        );
    }

    #[test]
    fn stale_tab_message_format() {
        assert_eq!(
            build_stale_tab_message(&session("proj", Status::Working, 0), "", crate::terminals::FALLBACK_STALE_REMEDY),
            "⚠ [proj] its terminal tab is showing a stale status: check whether the tab was renamed, and reset its title."
        );
    }

    #[test]
    fn drift_message_format() {
        assert_eq!(
            build_drift_message(&session("proj", Status::Done, 0), ""),
            "⚠ [proj] instruction drift — the last reply dropped its adherence marker; treat its output with caution."
        );
    }

    #[test]
    fn context_message_format() {
        let w = windows();
        assert_eq!(
            build_context_message(&ctx_session("proj", "m", 144_000), "", &w).as_deref(),
            Some("[proj] context 72% (144k/200k)")
        );
        assert_eq!(build_context_message(&session("proj", Status::Working, 0), "", &w), None);
    }

    #[test]
    fn context_message_uses_custom_display_name_when_set() {
        let w = windows();
        let mut s = ctx_session("proj", "m", 144_000);
        s.display_name = Some("printlab".into());
        assert_eq!(
            build_context_message(&s, "", &w).as_deref(),
            Some("[printlab] context 72% (144k/200k)")
        );
    }

    // -------- usage-limit reset detection --------
    // The concrete timestamps/percentages below are lifted from real
    // usage_history.jsonl reset events, so these double as regression fixtures.

    const MARGIN: i64 = RESET_JUMP_MARGIN_MS;

    #[test]
    fn window_reset_seeds_silently_then_tracks_peak() {
        let mut w = WindowReset::default();
        // First observation only seeds — never fires, even with a huge later jump
        // being possible; there's no prior window to compare against.
        assert_eq!(w.observe(40.0, Some(1_000_000), 1_000_000, MARGIN), None);
        // Jitter within the margin keeps the same window; peak tracks the max.
        assert_eq!(w.observe(55.0, Some(1_000_030), 1_000_030, MARGIN), None);
        assert_eq!(w.observe(48.0, Some(999_980), 999_980, MARGIN), None);
        assert_eq!(w.peak_pct, 55.0, "peak is the running max, not the latest");
    }

    #[test]
    fn window_reset_fires_on_forward_jump_reporting_peak() {
        // Coarse poll skips the (0, null) transient and lands straight on the
        // jumped resets_at — the forward-jump fallback fires.
        let mut w = WindowReset::default();
        w.observe(90.0, Some(1_000_000), 1_000_000, MARGIN);
        w.observe(96.0, Some(1_000_050), 1_000_050, MARGIN); // peak climbs to 96
        // resets_at jumps a full 5h forward → reset, peak of the ended window.
        let jumped = 1_000_000 + 5 * 3_600_000;
        assert_eq!(w.observe(3.0, Some(jumped), jumped, MARGIN), Some(96.0));
        // New window's peak starts fresh at the recovery reading, not carrying 96.
        assert_eq!(w.peak_pct, 3.0);
    }

    #[test]
    fn window_reset_fires_promptly_on_arrived_null_drop() {
        // Real clean 5h reset after a sustained 100%: the reset poll reports
        // (0, null) at the scheduled reset time. The prompt path fires right then,
        // and the later resets_at recovery is consumed silently (no double fire).
        let sched = 1783158000408;
        let mut w = WindowReset::default();
        assert_eq!(w.observe(100.0, Some(sched), sched - 600_000, MARGIN), None);
        assert_eq!(
            w.observe(0.0, None, sched, MARGIN),
            Some(100.0),
            "the scheduled reset has arrived and the percentage is zero → fire now"
        );
        assert_eq!(
            w.observe(2.0, Some(1783176000210), 1783176000210, MARGIN),
            None,
            "the recovery poll is consumed silently — the reset was already reported"
        );
    }

    #[test]
    fn a_plan_losing_its_5h_limit_reports_no_5h_reset() {
        // The 5h bucket disappears after the window's scheduled reset has passed,
        // with a peak above any threshold: an absent bucket is no reset transient.
        let sched = 1783158000408;
        let mut t = ResetTracker::default();
        assert!(t.observe(Some((100.0, Some(sched))), Some((50.0, Some(sched + 86_400_000))), sched - 600_000, MARGIN).is_empty());
        assert!(t.observe(None, Some((50.0, Some(sched + 86_400_000))), sched + 3_600_000, MARGIN).is_empty());
        assert!(t.observe(None, Some((51.0, Some(sched + 86_400_000))), sched + 7_200_000, MARGIN).is_empty());
        // Days later the limit comes back: a first sighting, not a forward jump.
        let back = sched + 3 * 86_400_000;
        assert!(t.observe(Some((4.0, Some(back + 5 * 3_600_000))), Some((60.0, Some(sched + 86_400_000))), back, MARGIN).is_empty());
    }

    #[test]
    fn a_plan_without_a_5h_limit_still_reports_its_7d_reset() {
        let sched = 1783158000408;
        let mut t = ResetTracker::default();
        assert!(t.observe(None, Some((95.0, Some(sched))), sched - 600_000, MARGIN).is_empty());
        assert_eq!(t.observe(None, Some((0.0, None)), sched, MARGIN), vec![LimitReset { window: LimitWindow::SevenDay, peak_pct: 95.0 }]);
    }

    #[test]
    fn window_reset_null_resets_at_with_live_pct_does_not_fire() {
        // Defensive: a cleared resets_at while the percentage is still a live
        // positive value contradicts a reset (a real reset zeroes the percentage),
        // so hold fire and let the forward-jump path settle it if it was real.
        let sched = 1783158000408;
        let mut w = WindowReset::default();
        w.observe(80.0, Some(sched), sched - 600_000, MARGIN);
        assert_eq!(w.observe(80.0, None, sched, MARGIN), None);
    }

    #[test]
    fn window_reset_arrival_gate_declines_an_unscheduled_zeroing() {
        // Values from the 2026-07-01 record (both buckets zeroed, both resets_at
        // nulled), with poll B placed at the 5h scheduled reset; the real 5h
        // window rolled over about an hour early. The 7d window reset mid-window
        // with its own scheduled reset still ~4 days out, so the arrival gate
        // declines the 7d null-drop and fires 5h only.
        let five_sched = 1782944400185;
        let mut t = ResetTracker::default();
        // poll A: seed both windows, shortly before the 5h reset.
        assert!(t.observe(
            Some((100.0, Some(five_sched))),
            Some((51.0, Some(1783306800185))),
            five_sched - 300_000,
            MARGIN,
        ).is_empty());
        // poll B: both zeroed, both resets_at null, at the 5h scheduled time.
        let resets = t.observe(Some((0.0, None)), Some((0.0, None)), five_sched, MARGIN);
        assert_eq!(resets, vec![LimitReset { window: LimitWindow::FiveHour, peak_pct: 100.0 }],
            "only the 5h window's scheduled reset has arrived");
        // poll C: 5h resets_at recovers (consumed silently); 7d resets_at comes
        // back unchanged, so the real mid-window 7d reset goes unreported here.
        let resets = t.observe(
            Some((10.0, Some(1782960599140))),
            Some((1.0, Some(1783306799140))),
            1782960599140,
            MARGIN,
        );
        assert!(resets.is_empty(), "recovery is silent; the 7d mid-window reset is not this tracker's to report");
    }

    #[test]
    fn window_reset_peak_excludes_new_window_reading_on_direct_jump() {
        // A coarse poll interval can skip the transient (0, null) reset poll and
        // land a poll that carries BOTH the jumped resets_at and an
        // already-climbed new-window percentage. That percentage belongs to the
        // new window and must not inflate the just-ended window's peak.
        let mut w = WindowReset::default();
        w.observe(30.0, Some(1_000_000), 1_000_000, MARGIN);
        let jumped = 1_000_000 + 5 * 3_600_000;
        assert_eq!(
            w.observe(95.0, Some(jumped), jumped, MARGIN),
            Some(30.0),
            "reports the ended window's 30% peak, not the new window's 95% reading"
        );
        assert_eq!(w.peak_pct, 95.0, "the new window's peak seeds at its first reading");
    }

    #[test]
    fn window_reset_early_rollover_falls_back_to_forward_jump() {
        // Real early reset: 5h rolled over ~90min early; at the (0, null) poll the
        // scheduled time hasn't arrived, so the arrival gate declines the prompt
        // path and the reset is credited later off the +3.5h resets_at jump.
        let sched = 1781047200343;
        let mut w = WindowReset::default();
        w.observe(93.0, Some(sched), sched - 3_600_000, MARGIN);
        assert_eq!(
            w.observe(0.0, None, sched - 5_400_000, MARGIN),
            None,
            "90min early: the scheduled reset hasn't arrived → no prompt fire"
        );
        assert_eq!(w.observe(3.0, Some(1781059800867), 1781059800867, MARGIN), Some(93.0));
    }

    #[test]
    fn reset_tracker_reports_both_windows_when_both_reset() {
        let mut t = ResetTracker::default();
        t.observe(Some((95.0, Some(1_000_000))), Some((92.0, Some(9_000_000))), 1_000_000, MARGIN);
        let five_jump = 1_000_000 + 5 * 3_600_000;
        let resets = t.observe(
            Some((1.0, Some(five_jump))),
            Some((2.0, Some(9_000_000 + 7 * 86_400_000))),
            9_000_000 + 7 * 86_400_000,
            MARGIN,
        );
        assert_eq!(resets, vec![
            LimitReset { window: LimitWindow::FiveHour, peak_pct: 95.0 },
            LimitReset { window: LimitWindow::SevenDay, peak_pct: 92.0 },
        ]);
    }

    #[test]
    fn limit_reset_message_format() {
        assert_eq!(
            build_limit_reset_message(LimitReset { window: LimitWindow::FiveHour, peak_pct: 96.4 }),
            "5h limit reset (was 96%)"
        );
        assert_eq!(
            build_limit_reset_message(LimitReset { window: LimitWindow::SevenDay, peak_pct: 91.6 }),
            "7d limit reset (was 92%)"
        );
    }
}
