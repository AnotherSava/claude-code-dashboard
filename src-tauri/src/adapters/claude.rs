//! Claude Code event adapter.
//!
//! Owns the decision logic for Claude Code lifecycle events: event-to-status
//! mapping, chat-id derivation from cwd / projects_root, prompt cleaning, and
//! transcript question-detection. The `integrations/claude_hook.py` shim is a
//! pure transport layer — it hands payloads to this module via `/api/event`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::adapters::{AdapterOutput, SubagentEffect};
use crate::config::Config;
use crate::state::{DialogRole, PendingDialogEntry, ReportedWindow, SetInput, Status, SubagentPromptRequest, TurnOrigin};

/// Built-in Claude Code tools that pause the model on a user decision. The
/// call's `tool_use` block reaches the JSONL transcript while the dialog is
/// still on screen, but nothing in it says the call is waiting on the user, so
/// the PreToolUse hook is what marks the row BLOCK. The transcript watcher
/// shares this list to read an unanswered call as no evidence of activity:
/// counting it as a tool call would flip a question still on screen to WORK.
pub(crate) const USER_GATING_TOOLS: &[&str] = &["AskUserQuestion", "ExitPlanMode"];

/// Claude Code injects background-task completion notices as
/// `<task-notification>` blocks. Unlike its other harness prompts they must not
/// become dialog entries — filtered on both the hook path and the
/// transcript-watcher path.
pub(crate) fn is_system_injected(prompt: &str) -> bool {
    crate::peer_message::parse_harness_prompt(prompt) == Some(crate::peer_message::HarnessPrompt::TaskNotification)
}

/// The adherence-canary marker template — the literal text the agent is asked to
/// end each reply with, `{nonce}` substituted per session (see [`marker_for`]).
/// A compact middot-delimited tag: every marker form is visible in the agent's
/// terminal (no renderer hides HTML or markdown comments — verified), so this
/// trades the bulk of an HTML comment for discretion, while the distinctive
/// `·…·` prefix/suffix keep [`strip_response_marker`] off incidental 4-hex runs.
/// Not a user knob — the feature's only setting is `Config::instruction_canary_enabled`.
pub(crate) const CANARY_MARKER: &str = "·{nonce}·";

/// Build the concrete adherence-canary marker for a session by substituting its
/// nonce into a `{nonce}`-holding template (production passes [`CANARY_MARKER`]).
/// E.g. `("·{nonce}·", "a7f3")` → `"·a7f3·"`. Used by `http_server` for both the
/// SessionStart injection text and the Stop-time presence check.
pub(crate) fn marker_for(template: &str, nonce: &str) -> String {
    template.replace("{nonce}", nonce)
}

/// Length of a canary nonce in hex digits — must match `nonce_store::mint`'s
/// `{:04x}` output. `strip_response_marker` only removes a marker whose interior
/// is *exactly* this many hex digits, so an incidental HTML comment with a
/// different-length hex interior (a 6-digit color `<!-- ff0088 -->`, a 2-digit
/// byte `<!-- ab -->`, a 7-digit short SHA) is left intact.
const MARKER_HEX_LEN: usize = 4;

/// Remove the adherence-canary marker from `text`, nonce-agnostically.
/// `template` holds a `{nonce}` placeholder; every occurrence of its literal
/// prefix + exactly [`MARKER_HEX_LEN`] hex digits + suffix is stripped and the
/// result trimmed. A no-op when the template has no placeholder, has an empty
/// prefix, or the text carries no marker; it also clears a stale marker a prior
/// session's (now-rotated) nonce left in restored history. Shared by
/// `classify_stop` (before question detection) and [`stored_assistant_text`]
/// (before dialog text is stored or matched) so the two can't diverge. **Callers
/// gate this on `Config::instruction_canary_enabled`** through
/// [`canary_template`], whose empty template makes this a plain trim when the
/// feature is off, so a user who never enabled the canary never has an
/// incidental hex comment touched; when the feature *is* on, a comment that
/// exactly matches the marker shape is collateral-stripped — the accepted cost of
/// opting in.
fn strip_response_marker(text: &str, template: &str) -> String {
    let Some((prefix, suffix)) = template.split_once("{nonce}") else {
        return text.trim().to_string();
    };
    if prefix.is_empty() {
        return text.trim().to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pi) = rest.find(prefix) {
        let after = &rest[pi + prefix.len()..];
        // Exactly MARKER_HEX_LEN hex digits — a longer or shorter run is not our
        // marker (nonces are always 4 hex), so incidental hex comments survive.
        let hex_len = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        if hex_len == MARKER_HEX_LEN && after[hex_len..].starts_with(suffix) {
            out.push_str(&rest[..pi]);
            rest = &after[hex_len + suffix.len()..];
        } else {
            // A `prefix` that isn't a real marker — emit through it, keep scanning.
            let through = pi + prefix.len();
            out.push_str(&rest[..through]);
            rest = &rest[through..];
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// The marker template [`strip_response_marker`] is handed, gated on
/// `Config::instruction_canary_enabled`: [`CANARY_MARKER`] when the canary is
/// on, and an empty template, which makes the strip a plain trim, when it is
/// off.
pub(crate) fn canary_template(canary_enabled: bool) -> &'static str {
    if canary_enabled { CANARY_MARKER } else { "" }
}

/// An assistant text in the form the dialog stores it: trimmed, with the canary
/// marker stripped where the canary is on. The transcript watcher stores every
/// assistant entry through this, and `http_server` reads a `Stop` payload's
/// final text through [`final_reply`] under the same [`canary_template`] before
/// `AppState::note_final_reply` compares the two, so they match only while both
/// strip through that one template.
pub(crate) fn stored_assistant_text(text: &str, canary_enabled: bool) -> String {
    strip_response_marker(text, canary_template(canary_enabled))
}

/// The final text a `Stop` payload carries in `last_assistant_message`, trimmed
/// and stripped of the marker `marker_template` names, or `None` where the turn
/// ended with no text: the field absent, or nothing left once stripped.
/// `classify_stop` judges this text, and `http_server` hands it, read under
/// [`canary_template`], to `AppState::note_final_reply`.
pub(crate) fn final_reply(payload: &Value, marker_template: &str) -> Option<String> {
    payload
        .get("last_assistant_message")
        .and_then(|v| v.as_str())
        .map(|t| strip_response_marker(t, marker_template))
        .filter(|s| !s.is_empty())
}

fn blocked_label_for(tool_name: &str) -> &'static str {
    match tool_name {
        "ExitPlanMode" => "plan approval",
        _ => "has a question",
    }
}

/// The hook's `agent_id`, trimmed and non-empty: present only on an event a
/// subagent raised, `None` on the main agent's own.
fn subagent_id(payload: &Value) -> Option<&str> {
    payload.get("agent_id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

/// The hook's `agent_type`, trimmed and non-empty.
fn subagent_type(payload: &Value) -> Option<&str> {
    payload.get("agent_type").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

/// The tool a `PermissionRequest` gates, `"tool"` when the payload names none.
fn permission_tool(payload: &Value) -> &str {
    payload.get("tool_name").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("tool")
}

/// The background work a `Stop` reports still in flight: its `background_tasks`
/// array when non-empty, `None` when the field is empty or absent. The one
/// statement of "work in flight", read by [`classify_stop`] for `Waiting` and
/// by [`dispatch`] for whether any subagent can still be prompting.
fn background_tasks(payload: &Value) -> Option<&Vec<Value>> {
    payload.get("background_tasks").and_then(|v| v.as_array()).filter(|tasks| !tasks.is_empty())
}

/// A `Stop`'s pending session wakeups, `None` when there are none.
fn session_crons(payload: &Value) -> Option<&Vec<Value>> {
    payload.get("session_crons").and_then(|v| v.as_array()).filter(|crons| !crons.is_empty())
}

/// The `background_tasks` types a user can stop with no hook and nothing written
/// to the transcript, so only a time backstop can settle a WAIT they hold.
const SILENTLY_ENDING_TASKS: [&str; 2] = ["shell", "monitor"];

/// Where a session's subagents write their transcripts: beside the main
/// transcript, in a directory named after it (`<id>.jsonl` → `<id>/subagents`).
/// A workflow's agents sit further down, under `workflows/<run>/`.
pub(crate) fn subagents_dir_for(transcript: &Path) -> PathBuf {
    transcript.with_extension("").join("subagents")
}

/// Translate a Claude Code hook event + payload into an [`AdapterOutput`].
///
/// Known events: `UserPromptSubmit`, `UserPromptExpansion`, `Stop`,
/// `StopFailure`, `SessionStart`, `Notification`, `PreToolUse`,
/// `PermissionRequest`, `Elicitation`, `ElicitationResult`, `PreCompact`,
/// `SubagentStop`, `SessionEnd`. Unknown events → [`AdapterOutput::Ignore`].
/// `ElicitationResult` is the authoritative unblock for an `Elicitation` (user
/// answered the MCP prompt → resume `Working`). `UserPromptExpansion` is the early signal
/// a slash command fires before its context-gathering, so a skill launch shows
/// Working at once instead of after the gathering when `UserPromptSubmit` lands.
/// `StopFailure` (API error), `PermissionRequest`/`Elicitation` (blocked on the
/// user), and `PreCompact` (context boundary → history separator) fill gaps the
/// lifecycle events leave.
/// `PostToolUse` is intentionally ignored — once the user answers, the
/// transcript watcher (and eventually `Stop`) carry the row out of `Blocked`.
///
/// A `PermissionRequest` carrying an `agent_id` is a subagent's dialog, not the
/// main agent's: it opens a prompt over the row ([`SubagentEffect::PromptOpened`])
/// that the agent's own transcript settles, and `SubagentStop` or a `Stop` with
/// no background work in flight ends every prompt still open. A `Notification`
/// of type `permission_prompt` is ignored, because `PermissionRequest` has
/// already reported the same dialog.
pub fn dispatch(event: &str, payload: &Value, cfg: &Config) -> AdapterOutput {
    let cwd = payload.get("cwd").and_then(|v| v.as_str());
    let projects_root = cfg.projects_root.as_deref();
    let chat_id = derive_chat_id(cwd, projects_root);

    if event == "SessionEnd" {
        return AdapterOutput::Clear { id: chat_id };
    }

    // Context compaction (manual `/compact` or auto): the session continues but
    // its prior dialog belongs to the pre-compaction context — drop a history
    // separator. Idempotent in the state layer, so it's safe even if a
    // transcript-path rotation also marks the same boundary.
    if event == "PreCompact" {
        return AdapterOutput::Boundary { id: chat_id };
    }

    // `/model`, or Claude Code restoring a session's model on resume. Status is
    // untouched; only the row's model moves, ahead of the next reply.
    if event == "PostModelSwitch" {
        return match payload.get("to_model").and_then(|v| v.as_str()).map(str::trim).filter(|m| !m.is_empty()) {
            Some(model) => AdapterOutput::ModelSwitched { id: chat_id, model: model.to_string() },
            None => AdapterOutput::Ignore,
        };
    }

    // Claude Code fires no `Stop` for an interrupted turn. `Interrupt` (2.1.335)
    // fires for the main conversation's turn only, never a subagent's.
    if event == "Interrupt" {
        let field = |k: &str| payload.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        return AdapterOutput::Interrupted { id: chat_id, source: field("source"), reason: field("reason") };
    }

    // A subagent ended, normally or interrupted: none of its permission
    // dialogs can still be on screen. Without an `agent_id` there is nothing
    // to settle by.
    if event == "SubagentStop" {
        return match subagent_id(payload) {
            Some(agent_id) => AdapterOutput::SubagentStopped { id: chat_id, agent_id: agent_id.to_string() },
            None => AdapterOutput::Ignore,
        };
    }

    let marker_template = canary_template(cfg.instruction_canary_enabled);
    let Some(Classification { status, label, reason, waiting_backstop_armed, turn_begun_by, agent_message }) = classify_detailed(event, payload, QuestionRules::from_config(cfg), marker_template) else {
        return AdapterOutput::Ignore;
    };

    let transcript_path = payload
        .get("transcript_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    // Assistant text capture is owned by the transcript watcher
    // (`log_watcher::apply_and_emit` → `AppState::apply_text_entries`).
    // Stop's hook payload can reach the widget before Claude Code flushes the
    // final assistant turn to disk (about one turn in seven), so reading the
    // transcript here would then record the previous turn's text. The watcher
    // catches the write via `notify` whichever side of Stop it lands and
    // upserts the latest text instead.
    //
    // For UserPromptSubmit, take the *raw* prompt — not the cleaned `label`
    // — so the history window preserves newlines and the user's original
    // formatting. `clean_prompt` strips newlines for the one-line dashboard
    // row preview, which is the wrong shape for the multi-line history view.
    let dialog_entry = match event {
        "UserPromptSubmit" => payload
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|s| !is_system_injected(s))
            .map(|text| PendingDialogEntry {
                role: DialogRole::User,
                text: text.to_string(),
            }),
        _ => None,
    };

    let subagent = match (event, subagent_id(payload), label.as_deref()) {
        ("PermissionRequest", Some(agent_id), Some(label)) => SubagentEffect::PromptOpened(SubagentPromptRequest {
            agent_id: agent_id.to_string(),
            session_id: payload.get("session_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            agent_type: subagent_type(payload).map(str::to_string),
            tool_name: permission_tool(payload).to_string(),
            tool_input: payload.get("tool_input").cloned().unwrap_or(Value::Null),
            label: label.to_string(),
            subagents_dir: transcript_path.as_deref().map(subagents_dir_for),
        }),
        ("Stop", _, _) if background_tasks(payload).is_none() => SubagentEffect::AllEnded,
        _ => SubagentEffect::Untouched,
    };

    AdapterOutput::Set {
        input: SetInput {
            id: chat_id,
            status,
            label,
            source: Some("claude".into()),
            model: reported_model(event, payload),
            input_tokens: resumed_context_tokens(event, payload),
            reported_window: stop_context_window(event, payload),
            dialog_entry,
            waiting_backstop_armed,
            turn_begun_by,
            delegated_task: None,
            message_line: None,
            message_is_reply: None,
        },
        transcript_path,
        reason,
        subagent,
        agent_message,
    }
}

/// The model a `SessionStart` or a `Stop` names, which Claude Code includes
/// on `SessionStart` only sometimes and on `Stop` from 2.1.345; `None` for every
/// other event and where it is absent, which leaves the row's model to the
/// transcript watcher. Tool and permission hooks carry a `model` too, but one a
/// subagent raised names the subagent's.
fn reported_model(event: &str, payload: &Value) -> Option<String> {
    if event != "SessionStart" && event != "Stop" {
        return None;
    }
    payload.get("model").and_then(|v| v.as_str()).map(str::trim).filter(|m| !m.is_empty()).map(str::to_string)
}

/// The context window a `Stop` reports for its model (Claude Code 2.1.345 and
/// later), so the row's gauge needs no configured window for that model.
fn stop_context_window(event: &str, payload: &Value) -> Option<ReportedWindow> {
    if event != "Stop" {
        return None;
    }
    let model = reported_model(event, payload)?;
    let tokens = payload.get("context_window")?.get("context_window_size")?.as_u64().filter(|t| *t > 0)?;
    Some(ReportedWindow { model, tokens })
}

/// The prompt a resumed session's first request re-sends (`context_tokens` on a
/// `SessionStart` whose `source` is `resume`), which fills the context gauge
/// before the transcript watcher has read a reply.
fn resumed_context_tokens(event: &str, payload: &Value) -> Option<u64> {
    if event != "SessionStart" || payload.get("source").and_then(|v| v.as_str()) != Some("resume") {
        return None;
    }
    payload.get("context_tokens").and_then(|v| v.as_u64()).filter(|t| *t > 0)
}

/// Derive a friendly `chat_id` from `cwd` relative to `projects_root`.
///
/// - cwd under projects_root → relative path with `/`, `-`, `_` replaced by spaces
/// - cwd outside projects_root or no projects_root → basename of cwd
/// - no cwd → `claude-unknown` (defensive; Claude Code payloads always carry `cwd`)
pub(crate) fn derive_chat_id(cwd: Option<&str>, projects_root: Option<&str>) -> String {
    if let Some(cwd) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        let normalized = cwd.replace('\\', "/");
        let normalized = normalized.trim_end_matches('/');
        if let Some(root) = projects_root.map(str::trim).filter(|s| !s.is_empty()) {
            let root = root.replace('\\', "/");
            let root = root.trim_end_matches('/');
            let prefix = format!("{}/", root);
            if normalized
                .to_lowercase()
                .starts_with(&prefix.to_lowercase())
            {
                let rel = &normalized[prefix.len()..];
                if !rel.is_empty() {
                    return rel
                        .chars()
                        .map(|c| match c {
                            '/' | '-' | '_' => ' ',
                            other => other,
                        })
                        .collect();
                }
            }
        }
        let basename = normalized.rsplit('/').next().unwrap_or("");
        if !basename.is_empty() {
            return basename.to_string();
        }
        return normalized.chars().take(20).collect();
    }
    "claude-unknown".to_string()
}

/// Map event + payload to a (status, optional label) pair.
///
/// Returns [`None`] for events we don't recognize (caller should `Ignore`).
/// Missing/empty `label` in the return tuple means "preserve prior label" in
/// the state layer.
/// A classified event: the resulting status/label plus a human-readable
/// `reason` for the decision log. Built by [`classify_detailed`]; the public
/// [`classify`] drops `reason` for callers (tests) that only assert status/label.
struct Classification {
    status: Status,
    label: Option<String>,
    reason: String,
    /// Only meaningful when `status == Waiting`: whether the WAIT is held by a
    /// silently-killable background task (a `shell` command or a `monitor`),
    /// which the `waiting_settle` time-backstop must cover. Any other WAIT (a
    /// subagent, a pending wakeup) sets this `false` so the backstop leaves the
    /// row to that work's own turn.
    waiting_backstop_armed: bool,
    /// Who began the turn — `Some` only on `UserPromptSubmit`, the one event that
    /// is a prompt arriving, and `None` from every other event because they say
    /// nothing about it. See `state::SetInput::turn_begun_by`.
    turn_begun_by: Option<TurnOrigin>,
    /// The agent message an arriving prompt carries, parsed once here so the
    /// turn's origin and `AdapterOutput::Set::agent_message` are one answer.
    agent_message: Option<crate::peer_message::AgentMessage>,
}

impl Classification {
    fn new(status: Status, label: Option<String>, reason: impl Into<String>) -> Self {
        Self { status, label, reason: reason.into(), waiting_backstop_armed: false, turn_begun_by: None, agent_message: None }
    }

    /// Record who began this turn. Only `UserPromptSubmit` may answer.
    fn begun_by(mut self, origin: TurnOrigin) -> Self {
        self.turn_begun_by = Some(origin);
        self
    }

    /// A `Waiting` classification carrying whether the time-backstop should arm
    /// (a `shell` task or `monitor` is in flight vs. other work only).
    fn waiting(backstop_armed: bool, reason: impl Into<String>) -> Self {
        Self { status: Status::Waiting, label: None, reason: reason.into(), waiting_backstop_armed: backstop_armed, turn_begun_by: None, agent_message: None }
    }
}

/// Thin wrapper over [`classify_detailed`] returning just `(status, label)`.
/// Kept so the adapter's unit tests assert the user-visible outcome without
/// threading the decision-log `reason` through every assertion.
#[cfg(test)]
fn classify(
    event: &str,
    payload: &Value,
    rules: QuestionRules,
) -> Option<(Status, Option<String>)> {
    classify_detailed(event, payload, rules, "<!-- {nonce} -->").map(|c| (c.status, c.label))
}

/// The `type` discriminator of a `background_tasks` element — `"shell"` for a
/// background `Bash` command, `"subagent"` for a background Agent (see the Stop
/// hook schema at code.claude.com/docs/en/hooks.md). `None` when absent/malformed.
fn task_type(task: &Value) -> Option<&str> {
    task.get("type").and_then(|v| v.as_str())
}

/// Classify the `Stop` hook straight from its payload — authoritative, no
/// transcript read. Claude Code carries the final assistant text as
/// `last_assistant_message` ("Text content of the last assistant message before
/// stopping. Avoids the need to read and parse the transcript file.") and the
/// in-flight background work as `background_tasks` (an array, empty/absent when
/// nothing is running). Precedence: a hand-back question → `Blocked`; else
/// background work still running → `Waiting` ("looks done but isn't"); else
/// `Done`. This replaces the old transcript-scan path and the after-the-fact
/// `Stop`-was-stale corrections, which existed only because the verdict was
/// read from the transcript, where `Stop` can arrive before the final turn is
/// flushed to JSONL.
fn classify_stop(payload: &Value, rules: QuestionRules, marker_template: &str) -> Classification {
    // Strip the adherence-canary marker (nonce-agnostic) before any question
    // heuristic runs: the marker is appended to the END of the reply, and a
    // trailing `<!-- .. -->` would otherwise defeat the `ends_with('?')` check
    // and pollute the decision-log snippet. The drift verdict itself is decided
    // in `http_server` (it needs the stored nonce); here we only clean the text.
    let final_text = final_reply(payload, marker_template);

    if let Some(text) = final_text.as_deref() {
        if let Some((rule, evidence)) = question_reason(text, rules) {
            return Classification::new(
                Status::Blocked,
                Some("has a question".into()),
                format!("turn ended on a question [{rule}]: \"{evidence}\""),
            );
        }
    }

    // `background_tasks` is present (and non-empty) only while background work is
    // in flight — the signal for the "main turn settled but background work is
    // still running" Waiting state, set here at Stop time instead of scraped from
    // the transcript's `pendingBackgroundAgentCount`. `session_crons` lists the
    // session's pending wakeups (`ScheduleWakeup`, `/loop`, `CronCreate`), each of
    // which starts a turn of its own, so a turn that ends with one pending waits
    // too. Label is left unset so the working task label is preserved while the
    // row waits.
    //
    // Task `type`s have opposite silent-end semantics, so we arm the
    // `waiting_settle` time-backstop by kind. A background `shell` command and a
    // `monitor` end silently: the user can stop either from the Claude UI's task
    // list (down-arrow → x), which fires no hook and writes nothing, so a WAIT
    // they hold would sit stuck without the backstop. A Monitor was reported as
    // `shell` until Claude Code 2.1.329 and was armed then for that reason. Every
    // other kind — `subagent`, `workflow`, a cron, and any other — instead
    // resolves with a turn of its own whose `Stop` clears the WAIT, so
    // time-settling one would falsely mark still-running work Done. Hence: arm
    // *only* when a `shell` or `monitor` task is in flight. (An earlier "arm
    // unless all-subagent" default wrongly settled a running Workflow — typed
    // neither shell nor subagent — to Done after the window; see the printlab
    // regression.)
    let tasks = background_tasks(payload);
    let crons = session_crons(payload);
    if tasks.is_some() || crons.is_some() {
        // Tally by `type` so an unknown/new kind is named in the log, not bucketed
        // into an opaque "other" (which hid the Workflow case).
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for t in tasks.into_iter().flatten() {
            *counts.entry(task_type(t).unwrap_or("untyped")).or_default() += 1;
        }
        if let Some(crons) = crons {
            *counts.entry("cron").or_default() += crons.len();
        }
        let armed = SILENTLY_ENDING_TASKS.iter().any(|kind| counts.contains_key(kind));
        let breakdown = counts.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ");
        let backstop = if armed { "armed" } else { "disarmed (no shell or monitor task; resolves on its own next turn)" };
        return Classification::waiting(
            armed,
            format!("turn ended with background work still in flight ({breakdown}) → waiting; backstop {backstop}"),
        );
    }

    match final_text.as_deref() {
        Some(text) => Classification::new(Status::Done, None, format!("turn ended; final message is not a question: \"{}\"", evidence_snippet(text))),
        None => Classification::new(Status::Done, None, "turn ended; no final assistant message in payload"),
    }
}

fn classify_detailed(
    event: &str,
    payload: &Value,
    rules: QuestionRules,
    marker_template: &str,
) -> Option<Classification> {
    match event {
        "UserPromptSubmit" => {
            let prompt = payload.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
            // A `<task-notification>` (background-task completion) is auto-submitted
            // as a prompt to wake the agent — it resumes the *existing* task, so
            // classify it like an empty prompt (no label → no task boundary,
            // `original_prompt` and the working timer preserved) rather than a
            // fresh task.
            // Whether a peer began this turn is read off the prompt itself, from
            // the preamble this dashboard mints in `peer_message::build_content`.
            // The alternative — stamping the row when the frame is written into
            // the inbox — was measured and rejected: of 115 `peer_write`s, 16
            // produced no arriving prompt at all and 4 arrived in one burst 3.8
            // to 8.1 hours later, so a stamp waiting to be consumed by "the next
            // turn" dangles and is then collected by whatever turn comes next,
            // including one a human typed. The prompt carries the fact with no
            // such gap.
            let harness = crate::peer_message::parse_harness_prompt(prompt);
            let agent_message = if harness.is_some() { None } else { crate::peer_message::parse_agent_message(prompt) };
            let origin = match (&harness, &agent_message) {
                (Some(_), _) => TurnOrigin::Notification,
                (None, Some(crate::peer_message::AgentMessage::Relayed { .. })) => TurnOrigin::Peer,
                (None, Some(crate::peer_message::AgentMessage::Local { .. } | crate::peer_message::AgentMessage::Service { .. })) => TurnOrigin::Agent,
                (None, None) => TurnOrigin::Person,
            };
            // A subagent's hand-back or a cross-session notice is no task from
            // anyone either, and gets no label for the same reason; unlike a
            // `<task-notification>` it keeps its dialog entry.
            let classification = match harness {
                Some(crate::peer_message::HarnessPrompt::TaskNotification) => Classification::new(Status::Working, None, "background work finished: the agent was woken, not answered"),
                Some(harness) => Classification::new(Status::Working, None, format!("harness submitted a {}: no task from anyone, the row keeps its task", harness.slug())),
                None if prompt.trim().is_empty() => Classification::new(Status::Working, None, "user submitted a prompt (empty/continuation)"),
                None => Classification::new(Status::Working, Some(clean_prompt(prompt)), "user submitted a prompt"),
            };
            Some(Classification { agent_message, ..classification.begun_by(origin) })
        }
        "UserPromptExpansion" => {
            // Fires the instant a slash command is invoked — seconds before
            // `UserPromptSubmit`, which Claude Code only emits *after* the
            // command's `!` context-gathering finishes. Flip to Working now with
            // the command (e.g. "/commit") as the label so a skill launch
            // doesn't sit on the prior DONE/IDLE state for the gathering window;
            // the later `UserPromptSubmit` reaffirms the same task. Only handle
            // slash-command expansions — other expansion types are left for
            // `UserPromptSubmit`. No dialog entry here (UserPromptSubmit owns it).
            if payload.get("expansion_type").and_then(|v| v.as_str()) != Some("slash_command") {
                return None;
            }
            let prompt = payload.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
            if prompt.trim().is_empty() {
                Some(Classification::new(Status::Working, None, "slash command invoked (early Working signal)"))
            } else {
                Some(Classification::new(Status::Working, Some(clean_prompt(prompt)), "slash command invoked (early Working signal)"))
            }
        }
        "Stop" => Some(classify_stop(payload, rules, marker_template)),
        "PreToolUse" => {
            let tool_name = payload.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
            if !USER_GATING_TOOLS.contains(&tool_name) {
                return None;
            }
            Some(Classification::new(
                Status::Blocked,
                Some(blocked_label_for(tool_name).into()),
                format!("{tool_name} tool gated the turn on the user"),
            ))
        }
        // `SessionStart` is the one event that can vouch for a CLEAN row, and it
        // does so from its `source` — the authoritative statement of what
        // happened to the context, which arrives on every session start and,
        // until now, was read nowhere outside the canary.
        //
        // Only `clear` and `startup` are self-sufficient: both mean the model is
        // holding nothing. `resume` is the interesting one and cannot be
        // answered here — whether the conversation being resumed ended at a
        // `/clear` is a fact about the *persisted dialog*, which the adapter
        // never sees, so it classifies `Done` and `http_server` upgrades it
        // through `resume_is_clean`. `compact` and `fork` both carry the parent
        // context forward and are never clean; whether a compaction moves the
        // row at all depends on what it shows, so `http_server` keeps a WAIT or
        // a BLOCK through `kept_through_compaction`. An absent `source` is an absence
        // of evidence, which lands on `Done` like every other one.
        "SessionStart" => {
            let source = payload.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let (status, why) = match source {
                "clear" => (Status::Idle, "context wiped by /clear"),
                "startup" => (Status::Idle, "fresh session, nothing in it"),
                "resume" => (Status::Done, "resumed context; clean only if it ended at a /clear"),
                "compact" => (Status::Done, "compacted context continues"),
                "fork" => (Status::Done, "forked session carries its parent's context"),
                _ => (Status::Done, "no source field; nothing established"),
            };
            Some(Classification::new(status, None, format!("SessionStart source={source:?} → {why}")))
        }
        "Notification" => {
            // Most notification types say nothing about the session the row
            // shows, so only the three that do move it, and every other type,
            // one Claude Code adds later included, is ignored. A notification
            // that set BLOCK by default once turned every sign-in
            // (`auth_success`, 100 times by 2026-12-15) into a row waiting on
            // the user. The ones ignored here for a stated reason:
            // `permission_prompt` and the two `elicitation_*_dialog` types echo
            // a `PermissionRequest` or `Elicitation` that already marked the
            // row, carry no `agent_id` even for a subagent's dialog, and could
            // bring back a BLOCK its release had cleared; `idle_prompt` repeats
            // what `Stop` settled; `agent_needs_input` and `agent_completed`
            // report on a *background* session from the terminal showing the
            // agent view, so they would land on the wrong row.
            let notif_type = payload.get("notification_type").and_then(|v| v.as_str()).unwrap_or("");
            match notif_type {
                // A usage limit reset while the machine slept: Claude Code waits
                // for Enter rather than continuing on its own.
                "quota_auto_resume_stale" => Some(Classification::new(
                    Status::Blocked,
                    Some("usage limit reset; press Enter to continue".into()),
                    "notification [quota_auto_resume_stale]: the usage limit reset during sleep and the task waits for Enter",
                )),
                // The task a usage limit paused has continued on its own.
                "quota_auto_resume_fired" => Some(Classification::new(
                    Status::Working,
                    None,
                    "notification [quota_auto_resume_fired]: the task a usage limit paused continued",
                )),
                // The wait for the limit ended without continuing the task.
                "quota_auto_resume_disabled" => Some(Classification::new(
                    Status::Error,
                    Some("usage limit; not continued".into()),
                    "notification [quota_auto_resume_disabled]: the wait for the usage limit ended without continuing the task",
                )),
                _ => None,
            }
        }
        "StopFailure" => {
            // The turn ended on an API error — rate limit, overload, billing,
            // auth, server error, max output tokens, … — which fires no `Stop`,
            // so without this the row would sit on WORK until something else
            // settles it. Surface ERROR with the kind. The exact payload field
            // is read defensively (confirmed empirically) with a generic
            // fallback so the state is always correct even if the kind is absent.
            let reason = ["reason", "error_type", "error", "type", "failure_reason", "message"]
                .iter()
                .find_map(|k| payload.get(k).and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(clean_prompt)
                .filter(|s| !s.is_empty());
            let kind = reason.unwrap_or_else(|| "turn failed".into());
            Some(Classification::new(Status::Error, Some(kind.clone()), format!("turn failed on API error: {kind}")))
        }
        "PermissionRequest" => {
            // A tool-permission dialog appeared — blocked on the user. A dialog
            // for a user-gating tool keeps that tool's own label, the one its
            // `PreToolUse` already set, rather than overwriting "has a question"
            // with "needs approval: AskUserQuestion".
            let tool = permission_tool(payload);
            let label = if USER_GATING_TOOLS.contains(&tool) { blocked_label_for(tool).to_string() } else { format!("needs approval: {tool}") };
            let reason = match subagent_id(payload) {
                Some(agent_id) => {
                    let agent = subagent_type(payload).map_or_else(|| agent_id.to_string(), |t| format!("{t} {agent_id}"));
                    format!("tool-permission dialog for {tool} from subagent {agent}; BLOCK until that agent's transcript records the call's result")
                }
                None => format!("tool-permission dialog for {tool}; blocked on user"),
            };
            Some(Classification::new(Status::Blocked, Some(label), reason))
        }
        "Elicitation" => {
            // An MCP tool is requesting input — blocked on the user. The message
            // field is read defensively (confirmed empirically) with a fallback.
            let msg = ["message", "prompt", "title", "text", "elicitation"]
                .iter()
                .find_map(|k| payload.get(k).and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(clean_prompt)
                .map(|s| s.chars().take(60).collect::<String>())
                .filter(|s| !s.is_empty());
            Some(Classification::new(
                Status::Blocked,
                Some(msg.unwrap_or_else(|| "needs your input".into())),
                "MCP tool requested input; blocked on user",
            ))
        }
        "ElicitationResult" => {
            // The user answered the MCP elicitation that `Elicitation` marked the
            // row `Blocked` for — the authoritative unblock, fired the moment the
            // response is submitted. Carry the row back to `Working` immediately
            // instead of waiting for the transcript watcher to infer the resume.
            // `Blocked` → `Working` is a non-boundary, so the underlying task
            // label, `original_prompt`, and working accumulator are preserved
            // (and `status_before_working` captures `Blocked`, so an Esc-cancel of
            // the resumed turn reverts to the prompt). No label of its own.
            Some(Classification::new(Status::Working, None, "user answered the MCP elicitation; resuming"))
        }
        _ => None,
    }
}

/// Normalize whitespace and strip Claude Code's terminal chrome (box-drawing,
/// block elements, misc technical) so labels read cleanly in the widget. The one
/// normaliser for row text: `prompt_origin` puts an agent message's line and a
/// resolved task through it too, so they read the way a typed prompt does.
pub(crate) fn clean_prompt(text: &str) -> String {
    let stripped: String = text
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' | '\u{000B}' | '\u{000C}' => ' ',
            c if (0x2300..0x2400).contains(&(c as u32)) => ' ',
            c if (0x2500..0x25A0).contains(&(c as u32)) => ' ',
            c => c,
        })
        .collect();

    let mut collapsed = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for c in stripped.chars() {
        if c == ' ' {
            if !prev_space {
                collapsed.push(' ');
            }
            prev_space = true;
        } else {
            collapsed.push(c);
            prev_space = false;
        }
    }
    collapsed.trim().to_string()
}

/// Phrases that signal the agent has handed control back to the user — asking
/// permission, or asking a direct second-person question. Empirically derived
/// from real assistant messages — only patterns that actually appeared are
/// included; new ones are added as they're observed. Checked case-insensitively
/// in the last paragraph. A phrase ending in `?` matches literally; the rest
/// only count when a `?` follows them later in the paragraph.
/// `save this?` / `save these?` catch the `/reflect` and `/commit` save prompts,
/// whose menu can be trailed by a clause (`"… — then I'll run /commit."`) that
/// defeats the trailing-`?` path; the baked-in `?` keeps a declarative
/// `"save this config"` from matching. `can you` / `could you` / `did you` /
/// `want to` catch directed questions whose paragraph continues past the `?`
/// (`"Did you try the admin launch? That's the most likely fix."`).
/// `confirm ` and `ready to ` (trailing space, so `confirmed` /
/// `confirmation` don't match, and `ready` alone with no follow-up doesn't)
/// catch approval prompts whose `?` isn't last —
/// (`"Confirm v0.5.0 and these notes? On approval I'll …"`,
///  `"Ready to tag v0.5.1 and push it? Reply with y …"`).
const PERMISSION_SEEKING: &[&str] = &[
    "want me to",
    "shall i",
    "should i",
    "do you want",
    "save this?",
    "save these?",
    "can you",
    "could you",
    "did you",
    "want to",
    "confirm ",
    "ready to ",
];

/// The two config-driven question heuristics, borrowed together because they
/// always travel as a pair from [`Config`]. `closers` are suffix-matched on the
/// final question (a polite sign-off like "What's next?"); `openers` are
/// prefix-matched on the last sentence (an optional offer like "Anything …?").
#[derive(Clone, Copy)]
pub(crate) struct QuestionRules<'a> {
    pub closers: &'a [String],
    pub openers: &'a [String],
}

impl<'a> QuestionRules<'a> {
    pub(crate) fn from_config(cfg: &'a Config) -> Self {
        Self { closers: &cfg.benign_closers, openers: &cfg.benign_openers }
    }
}

/// The final sentence of `text` — the segment after the last interior sentence
/// terminator. Used to test whether the closing question *opens* with a benign
/// offer word (e.g. "Anything …") rather than reading the whole message.
fn final_sentence(text: &str) -> &str {
    text.split(['.', '!', '?', '\n'])
        .map(str::trim)
        .rfind(|s| !s.is_empty())
        .unwrap_or("")
}

/// True when `sentence` opens with one of the configured benign offer openers
/// (case-insensitive, after trimming) — marking the question an optional offer
/// to do more ("Anything you'd like to look at?") rather than a hand-back. An
/// embedded real ask isn't suppressed here: it's still caught downstream by the
/// permission-seeking path, so "Anything else, or shall I commit?" awaits.
fn opens_with_benign_offer(sentence: &str, benign_openers: &[String]) -> bool {
    let lower = sentence.trim_start().to_lowercase();
    benign_openers.iter().any(|o| !o.is_empty() && lower.starts_with(&o.to_lowercase()))
}

/// True when `text` reads as a hand-back to the user: the whole text ends with
/// `?` (possibly after a trailing option list); the last paragraph contains a
/// known hand-back phrase (permission-seeking or a direct second-person
/// question); the last paragraph issues a hand-back request for input
/// (`Paste …` / `Please provide …` / `Confirm …` / `Reply …`); any paragraph asks
/// for the go-ahead (`Reply go to …`, `…, or reply go …`); the last paragraph
/// *opens* with a question that a concluding statement then follows; or a question
/// stands just above a closing paragraph on what happens once it is answered.
///
/// Test-only wrapper over [`question_reason`] — production code calls
/// `question_reason` directly (it needs the matched-rule string for the decision
/// log). Kept `#[cfg(test)]` for the extensive question-detection unit tests.
#[cfg(test)]
pub(crate) fn is_a_question(text: &str, rules: QuestionRules) -> bool {
    question_reason(text, rules).is_some()
}

/// Like [`is_a_question`] but returns *which* rule fired and a quote of the text
/// it judged (or `None` when the text reads as a plain statement). Both go into
/// the decision log so an investigation can see why a turn was judged a question
/// without re-running the heuristics or reading the transcript.
///
/// Trailing `Note:` housekeeping paragraphs are peeled first (see
/// [`strip_trailing_notes`]) so a caveat appended after the real closing
/// question doesn't mask it, and isn't quoted as if it had triggered the block.
pub(crate) fn question_reason(text: &str, rules: QuestionRules) -> Option<(&'static str, String)> {
    question_reason_core(strip_trailing_notes(text, rules), rules)
}

/// Drop trailing `Note:` paragraphs before the hand-back checks. Agents often
/// append a housekeeping caveat *after* the closing question
/// (`"Shall I proceed?\n\nNote: I also renamed X — flag if you'd rather keep
/// it."`); the final-message checks would otherwise see only the note and read
/// the turn as Done. Peels blank-line-separated paragraphs that open with
/// `Note:`, newest-first, but stops at (keeps) a note that is *itself* a
/// hand-back — tested with [`question_reason_core`] — so an ask that lives only
/// inside a note still awaits. Returns a prefix slice of `text`.
fn strip_trailing_notes<'a>(text: &'a str, rules: QuestionRules) -> &'a str {
    let mut cut = text.trim_end();
    while let Some((before, last)) = cut.rsplit_once("\n\n") {
        let para = last.trim();
        let is_note = para
            .trim_start_matches(['*', '_', '#', ' '])
            .to_lowercase()
            .starts_with("note:");
        if is_note && question_reason_core(para, rules).is_none() {
            cut = before.trim_end();
        } else {
            break;
        }
    }
    cut
}

/// The hand-back heuristics proper, run on text that [`question_reason`] has
/// already stripped of trailing notes.
fn question_reason_core(text: &str, rules: QuestionRules) -> Option<(&'static str, String)> {
    let on_tail = |rule| Some((rule, evidence_snippet(text)));
    let plain = strip_markdown(text);
    let effective = strip_trailing_options(&plain);
    let is_benign_closer = {
        let lower = effective.to_lowercase();
        rules.closers.iter().any(|c| !c.is_empty() && lower.ends_with(&c.to_lowercase()))
    };
    if effective.ends_with('?') {
        let is_benign_offer = opens_with_benign_offer(final_sentence(effective), rules.openers);
        if !is_benign_closer && !is_benign_offer {
            return on_tail("text ends with '?'");
        }
    }
    // A benign closer is an optional sign-off ("…, or are you good?"): excuse its
    // whole closing sentence so a permission-seeking phrase *inside* it ("Want me
    // to …, or are you good?") reads as part of the offer, not a hand-back. A real
    // ask in an *earlier* sentence still awaits, so scan with that sentence removed.
    let scan = if is_benign_closer { strip_final_sentence(&plain) } else { plain.clone() };
    if has_permission_seeking_question(&scan) {
        return on_tail("permission-seeking phrase before a '?'");
    }
    if has_handback_request(&scan) {
        return on_tail("sentence-initial hand-back request");
    }
    if let Some(request) = go_ahead_request(&scan) {
        return Some(("go-ahead request in any paragraph", evidence_head(request)));
    }
    if last_paragraph_opens_with_question(&scan, rules) {
        return on_tail("last paragraph opens with a question");
    }
    if handback_before_trailing_outro(&scan, rules) {
        return on_tail("hand-back question before a trailing outro");
    }
    None
}

/// Return `text` with its final sentence dropped — everything up to and including
/// the sentence terminator that precedes the last sentence. Used to excuse a
/// benign closing sentence while still scanning the rest for a genuine hand-back.
/// Returns empty when the text is a single sentence (nothing precedes it).
fn strip_final_sentence(text: &str) -> String {
    let trimmed = text.trim_end_matches(['.', '!', '?', '\n', '\r', ' ', '\t']);
    match trimmed.rfind(['.', '!', '?', '\n']) {
        Some(idx) => trimmed[..=idx].to_string(),
        None => String::new(),
    }
}

/// How many characters of assistant text a decision-log quote keeps.
const EVIDENCE_MAX: usize = 160;

/// A short single-line tail of assistant text for the decision log: a hand-back
/// is normally at the end of a message. Chrome is stripped via [`clean_prompt`]
/// and the result capped so the log stays compact.
pub(crate) fn evidence_snippet(text: &str) -> String {
    let cleaned = clean_prompt(text);
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= EVIDENCE_MAX {
        cleaned
    } else {
        let tail: String = chars[chars.len() - EVIDENCE_MAX..].iter().collect();
        format!("…{tail}")
    }
}

/// The counterpart of [`evidence_snippet`] for a request matched at the start of
/// `text`, which the paragraphs after it would push out of a tail.
fn evidence_head(text: &str) -> String {
    let cleaned = clean_prompt(text);
    match cleaned.char_indices().nth(EVIDENCE_MAX) {
        Some((cut, _)) => format!("{}…", &cleaned[..cut]),
        None => cleaned,
    }
}

/// Strip inline Markdown formatting so classification sees the underlying text.
/// Emphasis, code-span, heading and strikethrough markers are dropped — so a
/// final `**Push?**` reduces to `Push?` and is recognized as a question. Only
/// formatting characters are removed: newlines (paragraph structure) and every
/// other character — crucially the terminal `?` — are preserved.
fn strip_markdown(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '*' | '_' | '`' | '#' | '~'))
        .collect()
}

/// True when `paragraph` carries a permission-seeking phrase positioned before a
/// later `?` (or a phrase that bakes in its own `?`). Shared by the last-paragraph
/// check and the trailing-outro look-back.
fn permission_seeking_in(paragraph: &str) -> bool {
    let lower = paragraph.to_lowercase();
    PERMISSION_SEEKING.iter().any(|phrase| {
        if let Some(phrase_start) = lower.find(phrase) {
            let after_phrase = &lower[phrase_start + phrase.len()..];
            phrase.ends_with('?') || after_phrase.contains('?')
        } else {
            false
        }
    })
}

/// Check the last paragraph for a permission-seeking phrase. A phrase ending in
/// `?` matches as-is; the rest must be followed by a `?` later in the paragraph.
/// Catches questions embedded mid-paragraph like "Want me to add that? The
/// plan: ..." where the response continues after the question.
fn has_permission_seeking_question(text: &str) -> bool {
    permission_seeking_in(last_paragraph(text))
}

/// Forward-reference connectives that open a *trailing outro* paragraph — the
/// agent stating what it will do once the user answers the hand-back question in
/// the paragraph just above ("…leave them as historical record?\n\nThen I'll
/// `/commit`."). The single-last-paragraph checks miss that question because it
/// isn't in the final paragraph. Gating the look-back on these openers (trailing
/// space, so `once` alone doesn't match) keeps a self-answered rhetorical
/// question ("Want me to fix it?\n\nI went ahead and fixed it.") — whose trailing
/// paragraph reports completed work and opens with none of these — correctly Done.
const TRAILING_OUTRO_OPENERS: &[&str] = &[
    "then i'll ",
    "then i can ",
    "once you ",
    "on approval",
    "after you ",
];

/// True when the paragraph *before* a trailing outro paragraph reads as a
/// hand-back — it ends in `?` (benign closers / offers still excused) or carries
/// a permission-seeking phrase before a `?`. Catches the "question?\n\nThen I'll
/// …" shape the single-last-paragraph checks miss, without disturbing the
/// self-answered case the outro-opener gate excludes.
fn handback_before_trailing_outro(text: &str, rules: QuestionRules) -> bool {
    let mut paras = text.rsplit("\n\n").map(str::trim).filter(|p| !p.is_empty());
    let Some(last) = paras.next() else { return false };
    let lower_last = last.to_lowercase();
    if !TRAILING_OUTRO_OPENERS.iter().any(|o| lower_last.starts_with(o)) {
        return false;
    }
    let Some(prev) = paras.next() else { return false };
    let effective = strip_trailing_options(prev);
    if effective.ends_with('?') {
        let lower = effective.to_lowercase();
        let benign = rules.closers.iter().any(|c| !c.is_empty() && lower.ends_with(&c.to_lowercase()))
            || opens_with_benign_offer(final_sentence(effective), rules.openers);
        if !benign {
            return true;
        }
    }
    permission_seeking_in(prev)
}

/// Sentence-initial imperative openers that hand control back to the user — the
/// agent is waiting for them to supply something. Kept narrow and phrase-matched
/// (not a blanket `"please "`) so informational openers like "Please note …" /
/// "Please see …" don't register as questions. `confirm ` (trailing space, so
/// `confirmed` doesn't match) catches approval prompts phrased without a `?` —
/// "Confirm to tag v1.2.0, or request edits." — which the `?`-gated
/// `PERMISSION_SEEKING` entry can't see. `reply ` catches the skill prompts that
/// name the word to answer with — "Reply `go` to finish.", "Reply recommended to
/// take every suggestion as marked, …" — and trailing space keeps `replying` /
/// `replied` out.
const HANDBACK_OPENERS: &[&str] = &["paste ", "please provide ", "confirm ", "reply "];

/// True when the last paragraph issues a sentence-initial hand-back request —
/// "Paste the output …", "Please provide the model name …" — meaning the agent
/// is waiting on the user. Only a sentence-initial imperative counts; a
/// mid-sentence mention like "you can paste this" or "I'll paste the result"
/// does not.
fn has_handback_request(text: &str) -> bool {
    last_paragraph(text)
        .to_lowercase()
        .split(['.', '!', '?', '\n'])
        .any(|sentence| {
            let s = sentence.trim_start();
            HANDBACK_OPENERS.iter().any(|opener| s.starts_with(opener))
        })
}

/// What leads into the `/wrap-up` prompt when an agent rewords it mid-sentence:
/// "Press Copy answer and paste it here or …", "If you'd rather answer in chat,
/// …", "To answer in chat instead: …", "You can also …". A report's "it asked you
/// to reply `go` to take every recommendation" has none of them.
const GO_AHEAD_LEAD_INS: &[&str] = &[" or ", ", ", ": ", "you can also "];

/// The `/wrap-up` summary's prompt, "Reply `go` to take every recommendation …",
/// returned as the rest of `text` from that request on. It waits on the user
/// wherever it stands, so every paragraph is searched: agents follow it with a
/// paragraph on what the push covers or how to answer on the page. It counts
/// where it opens a sentence or line, as the second way to answer ("…, or reply
/// `go` (`hold` holds back the push)"), or, in the prompt's own words, after one
/// of [`GO_AHEAD_LEAD_INS`]. The wider "Reply `fix` to have me …" above the last
/// paragraph is usually an optional offer in a finished report, and a bare
/// `reply ` also opens list items such as "Reply to issue 8".
fn go_ahead_request(text: &str) -> Option<&str> {
    // ASCII lowercasing keeps byte offsets valid in `text`.
    let lower = text.to_ascii_lowercase();
    lower
        .match_indices("reply go ")
        .map(|(at, _)| at)
        .find(|&at| {
            let (before, request) = lower.split_at(at);
            let line = before.trim_end_matches(|c: char| c != '\n' && c.is_whitespace());
            let opens_sentence = line.is_empty() || line.ends_with(['.', '!', '?', '\n']);
            (opens_sentence && request.starts_with("reply go to "))
                || before.ends_with(", or ")
                || (request.starts_with("reply go to take every recommendation")
                    && GO_AHEAD_LEAD_INS.iter().any(|lead_in| before.ends_with(lead_in)))
        })
        .map(|at| &text[at..])
}

/// First-person openers that announce the agent is about to act itself rather
/// than hand back — so a leading question after one is the agent reasoning
/// aloud ("Let me investigate — does X have a cleaner fix? This affects …"),
/// not an ask. Matched at the start of the last paragraph's first sentence to
/// keep `last_paragraph_opens_with_question` from reading self-directed musing
/// as a hand-back. Trailing space avoids prefix collisions (`lets ` ≠ `let's`,
/// `i will ` ≠ `i willingly`).
const SELF_DIRECTED_OPENERS: &[&str] = &[
    "let me ",
    "let's ",
    "lets ",
    "i'll ",
    "i will ",
    "i'm going to ",
    "i am going to ",
];

/// True when the **first sentence** of the last paragraph is itself a question
/// — it ends with `?` before the paragraph continues with a concluding clause.
/// Catches a hand-back whose question leads and is then trailed by context,
/// like "Apply this edit? (yes / no) Everything else is aligned." — the trailing
/// sentence defeats the whole-text trailing-`?` path, and "apply" is no
/// permission-seeking phrase, so nothing else sees it. Three guards keep it from
/// over-firing: the terminating `?` must immediately follow an alphanumeric
/// character, so a bare mention of the glyph ("a `?` immediately followed by …",
/// which strip_markdown leaves as "a ? …") isn't read as a terminator; a
/// `SELF_DIRECTED_OPENERS` prefix ("Let me …", "I'll …") marks the leading
/// question as the agent musing rather than asking; and configured benign
/// closers are honored, so a polite "What's next? …" still doesn't flag.
/// Empirically fires on 12/60 real assistant turns with zero false positives.
fn last_paragraph_opens_with_question(text: &str, rules: QuestionRules) -> bool {
    let last_para = last_paragraph(text);
    let Some((term_idx, term_ch)) = last_para
        .char_indices()
        .find(|(_, c)| matches!(c, '.' | '!' | '?'))
    else {
        return false;
    };
    if term_ch != '?' {
        return false;
    }
    if !last_para[..term_idx].chars().next_back().is_some_and(char::is_alphanumeric) {
        return false;
    }
    let first_sentence = &last_para[..=term_idx];
    let lower = first_sentence.to_lowercase();
    if SELF_DIRECTED_OPENERS.iter().any(|o| lower.trim_start().starts_with(o)) {
        return false;
    }
    if opens_with_benign_offer(first_sentence, rules.openers) {
        return false;
    }
    !rules.closers.iter().any(|c| !c.is_empty() && lower.ends_with(&c.to_lowercase()))
}

fn last_paragraph(text: &str) -> &str {
    text.rsplit("\n\n")
        .map(str::trim)
        .find(|p| !p.is_empty())
        .unwrap_or("")
}

/// Strip one trailing `(...)` group when it sits immediately after a `?`,
/// so `"Save these? (all / numbers / none)"` reduces to `"Save these?"`.
/// Returns the trimmed input unchanged when there's no such pattern.
fn strip_trailing_options(text: &str) -> &str {
    let trimmed = text.trim_end();
    if trimmed.ends_with(')') {
        if let Some(open_idx) = trimmed.rfind('(') {
            let before = trimmed[..open_idx].trim_end();
            if before.ends_with('?') {
                return before;
            }
        }
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn cfg_with(projects_root: Option<&str>, benign_closers: &[&str]) -> Config {
        Config {
            projects_root: projects_root.map(str::to_string),
            benign_closers: benign_closers.iter().map(|s| s.to_string()).collect(),
            ..Config::default()
        }
    }

    /// No config-driven openers/closers — the bare heuristics only.
    const NO_RULES: QuestionRules = QuestionRules { closers: &[], openers: &[] };

    /// Borrow a closer list as [`QuestionRules`] with no openers, so the
    /// closer-suffix tests read the same as before the openers were added.
    fn with_closers(closers: &[String]) -> QuestionRules<'_> {
        QuestionRules { closers, openers: &[] }
    }

    // ----- derive_chat_id -----

    #[test]
    fn subfolder_of_projects_root_uses_spaced_relpath() {
        assert_eq!(
            derive_chat_id(Some("D:/projects/bga/assistant"), Some("d:/projects")),
            "bga assistant"
        );
    }

    #[test]
    fn dashes_and_underscores_become_spaces() {
        assert_eq!(
            derive_chat_id(Some("d:/projects/foo-bar/sub_dir/leaf"), Some("d:/projects")),
            "foo bar sub dir leaf"
        );
    }

    #[test]
    fn root_match_is_case_insensitive() {
        assert_eq!(
            derive_chat_id(Some("D:/PROJECTS/thing"), Some("d:/projects")),
            "thing"
        );
    }

    #[test]
    fn backslash_separators_are_normalized() {
        assert_eq!(
            derive_chat_id(Some("D:\\projects\\sub\\deep"), Some("d:/projects")),
            "sub deep"
        );
    }

    #[test]
    fn trailing_slash_on_cwd_is_tolerated() {
        assert_eq!(
            derive_chat_id(Some("d:/projects/foo-bar/"), Some("d:/projects")),
            "foo bar"
        );
    }

    #[test]
    fn exact_root_falls_back_to_basename() {
        assert_eq!(
            derive_chat_id(Some("d:/projects"), Some("d:/projects")),
            "projects"
        );
    }

    #[test]
    fn outside_projects_root_uses_basename() {
        assert_eq!(
            derive_chat_id(Some("c:/Users/foo/bar"), Some("d:/projects")),
            "bar"
        );
    }

    #[test]
    fn no_projects_root_uses_basename() {
        assert_eq!(
            derive_chat_id(Some("d:/projects/sub/deep"), None),
            "deep"
        );
    }

    #[test]
    fn no_cwd_returns_unknown() {
        assert_eq!(derive_chat_id(None, Some("d:/projects")), "claude-unknown");
    }

    #[test]
    fn whitespace_only_cwd_treated_as_missing() {
        assert_eq!(
            derive_chat_id(Some("   "), Some("d:/projects")),
            "claude-unknown"
        );
    }

    // ----- clean_prompt -----

    #[test]
    fn clean_prompt_flattens_multiline_with_single_spaces() {
        assert_eq!(
            clean_prompt("first line\nsecond  line\twith\ttabs"),
            "first line second line with tabs"
        );
    }

    #[test]
    fn clean_prompt_strips_terminal_chrome_glyphs() {
        assert_eq!(
            clean_prompt("⎿ Error: │ failed ▌ retry"),
            "Error: failed retry"
        );
    }

    #[test]
    fn clean_prompt_preserves_legitimate_unicode() {
        assert_eq!(clean_prompt("café 日本語 🚀 fix"), "café 日本語 🚀 fix");
    }

    #[test]
    fn clean_prompt_preserves_length_when_nothing_to_strip() {
        let prompt = "x".repeat(200);
        assert_eq!(clean_prompt(&prompt).len(), 200);
    }

    #[test]
    fn clean_prompt_empty_string() {
        assert_eq!(clean_prompt(""), "");
    }

    #[test]
    fn clean_prompt_whitespace_only() {
        assert_eq!(clean_prompt("   \t\n   "), "");
    }

    // ----- classify: UserPromptSubmit -----

    #[test]
    fn user_prompt_submit_with_prompt_returns_working_with_cleaned_label() {
        let p = json!({"prompt": "fix the bug"});
        let (status, label) = classify("UserPromptSubmit", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Working);
        assert_eq!(label.as_deref(), Some("fix the bug"));
    }

    #[test]
    fn user_prompt_submit_with_blank_prompt_returns_working_without_label() {
        let p = json!({"prompt": "   "});
        let (status, label) = classify("UserPromptSubmit", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Working);
        assert_eq!(label, None);
    }

    #[test]
    fn user_prompt_submit_missing_prompt_returns_working_without_label() {
        let p = json!({});
        let (status, label) = classify("UserPromptSubmit", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Working);
        assert_eq!(label, None);
    }

    #[test]
    fn user_prompt_submit_task_notification_returns_working_without_label() {
        // A background-task completion is auto-submitted as a `<task-notification>`
        // prompt. It resumes the existing task, so it must classify like an
        // empty/continuation prompt (no label) — never clobber `original_prompt`
        // or the row preview with the notification text.
        let p = json!({"prompt": "<task-notification>\n<status>completed</status>\n</task-notification>"});
        let (status, label) = classify("UserPromptSubmit", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Working);
        assert_eq!(label, None);
    }

    /// A subagent's hand-back and a cross-session notice run a turn but name no
    /// task, and the history still records them.
    #[test]
    fn a_harness_prompt_is_working_without_a_label_and_keeps_its_dialog_entry() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let hand_back = "<agent-message from=\"ab070651cd45c459e\">\n[Subagent hand-back] The text below is the final report.\n  done\n</agent-message>";
        let notice = "[Cross-session idle notice] \"peer-2f\", which you asked to be notified about, is idle now.";
        for prompt in [hand_back, notice] {
            match dispatch("UserPromptSubmit", &json!({ "cwd": "d:/projects/demo", "prompt": prompt }), &cfg) {
                AdapterOutput::Set { input, reason, agent_message, .. } => {
                    assert_eq!((input.status, input.label), (Status::Working, None));
                    assert_eq!(input.dialog_entry.map(|e| e.text).as_deref(), Some(prompt));
                    assert_eq!(agent_message, None);
                    assert!(reason.contains("keeps its task"), "{reason}");
                }
                other => panic!("expected Set, got {other:?}"),
            }
        }
        let typed = format!("{hand_back}\nwhy did this become the task?");
        let (_, label) = classify("UserPromptSubmit", &json!({ "prompt": typed }), NO_RULES).unwrap();
        assert!(label.is_some(), "a person asking about a pasted report starts a task");
    }

    // ----- classify: Stop (from the `last_assistant_message` + `background_tasks` payload) -----

    #[test]
    fn stop_without_final_message_is_done() {
        // No `last_assistant_message` in the payload (e.g. a turn that ended on
        // tool use with no final text) → Done.
        let (status, label) = classify("Stop", &json!({}), NO_RULES).unwrap();
        assert_eq!(status, Status::Done);
        assert_eq!(label, None);
    }

    #[test]
    fn stop_with_question_final_message_is_blocked() {
        let p = json!({"last_assistant_message": "Should I proceed?"});
        let (status, label) = classify("Stop", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Blocked);
        assert_eq!(label.as_deref(), Some("has a question"));
    }

    #[test]
    fn stop_with_statement_final_message_is_done() {
        let p = json!({"last_assistant_message": "All tests passing."});
        let (status, label) = classify("Stop", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Done);
        assert_eq!(label, None);
    }

    // ----- adherence-canary marker helpers -----

    #[test]
    fn marker_for_substitutes_the_nonce() {
        assert_eq!(marker_for("<!-- {nonce} -->", "a7f3"), "<!-- a7f3 -->");
        assert_eq!(marker_for("⟦{nonce}⟧", "beef"), "⟦beef⟧");
    }

    #[test]
    fn strip_response_marker_removes_only_the_exact_marker_shape() {
        let t = "<!-- {nonce} -->";
        // Trailing (the canary's placement) and leading both go.
        assert_eq!(strip_response_marker("All done. <!-- a7f3 -->", t), "All done.");
        assert_eq!(strip_response_marker("Should I proceed? <!-- a7f3 -->", t), "Should I proceed?");
        assert_eq!(strip_response_marker("<!-- a7f3 -->\n\nAll done.", t), "All done.");
        // Multiple 4-hex markers (e.g. a stale one from a prior rotation) all go.
        assert_eq!(strip_response_marker("<!-- 0011 --> foo <!-- 0022 -->", t), "foo");
        // No marker → unchanged (trimmed).
        assert_eq!(strip_response_marker("plain text", t), "plain text");
        // A non-hex HTML comment is left intact.
        assert_eq!(strip_response_marker("keep <!-- TODO --> me", t), "keep <!-- TODO --> me");
        // A hex interior of the WRONG length is NOT our marker — incidental hex
        // comments (a 2-digit byte, a 6-digit color, a 7-digit short SHA) survive.
        assert_eq!(strip_response_marker("byte <!-- ab -->", t), "byte <!-- ab -->");
        assert_eq!(strip_response_marker("color <!-- ff0088 -->", t), "color <!-- ff0088 -->");
        assert_eq!(strip_response_marker("sha <!-- a1b2c3d -->", t), "sha <!-- a1b2c3d -->");
        // A custom (visible) template works the same way — math brackets, and the
        // compact middot wrapper the dashboard config uses (`·{nonce}·`).
        assert_eq!(strip_response_marker("hi ⟦a7f3⟧", "⟦{nonce}⟧"), "hi");
        assert_eq!(strip_response_marker("All done. ·a7f3·", "·{nonce}·"), "All done.");
        // A middot-delimited hex run of the wrong length still survives.
        assert_eq!(strip_response_marker("mid ·ab· dot", "·{nonce}·"), "mid ·ab· dot");
    }

    #[test]
    fn strip_response_marker_is_noop_for_malformed_templates() {
        // No `{nonce}` placeholder — nothing to locate.
        assert_eq!(strip_response_marker("text <!-- ab -->", "no-placeholder"), "text <!-- ab -->");
        // An empty literal prefix can't be located unambiguously → trimmed input.
        assert_eq!(strip_response_marker("  x  ", "{nonce}-->"), "x");
    }

    #[test]
    fn classify_stop_strips_trailing_marker_before_question_detection() {
        // A trailing marker must not defeat the `ends_with('?')` question check…
        let q = json!({"last_assistant_message": "Should I proceed? <!-- a7f3 -->"});
        assert_eq!(classify_stop(&q, NO_RULES, "<!-- {nonce} -->").status, Status::Blocked);
        // …nor turn a plain statement into anything but Done.
        let d = json!({"last_assistant_message": "All tests pass. <!-- a7f3 -->"});
        assert_eq!(classify_stop(&d, NO_RULES, "<!-- {nonce} -->").status, Status::Done);
        // A marker-only final message reads as empty → Done, not a question.
        let m = json!({"last_assistant_message": "<!-- a7f3 -->"});
        assert_eq!(classify_stop(&m, NO_RULES, "<!-- {nonce} -->").status, Status::Done);
    }

    #[test]
    fn stop_with_in_flight_background_tasks_is_waiting() {
        // Background work still running when the main turn settles → Waiting,
        // with no label so the prior task label is preserved.
        let p = json!({
            "last_assistant_message": "Kicked off the batch.",
            "background_tasks": [{"id": "1", "type": "shell", "status": "running", "description": "build"}]
        });
        let (status, label) = classify("Stop", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Waiting);
        assert_eq!(label, None);
    }

    #[test]
    fn only_a_prompt_answers_who_began_the_turn() {
        let begun_by = |event: &str, payload: &Value| {
            classify_detailed(event, payload, NO_RULES, "").map(|c| c.turn_begun_by)
        };
        let envelope = crate::peer_message::build_content(&crate::peer_message::Relayed {
            origin_device: "desktop",
            from_agent: "claude",
            from_label: None,
            from_task: None,
            text: "please pull",
            reply_to: None,
            message_id: "m1",
            in_reply_to: None,
            reply_port: 9077,
            attestation: crate::tailnet::Attestation::Claimed,
            tailnet_user: None,
            sender: None,
        });

        assert_eq!(begun_by("UserPromptSubmit", &json!({"prompt": envelope})), Some(Some(TurnOrigin::Peer)));
        assert_eq!(begun_by("UserPromptSubmit", &json!({"prompt": "/pull"})), Some(Some(TurnOrigin::Person)));
        let local = "<cross-session-message from=\"uds:/tmp/cc-socks/7.sock\" from-name=\"peer\" from-mode=\"prompting\">\nplease pull\n</cross-session-message>";
        assert_eq!(begun_by("UserPromptSubmit", &json!({"prompt": local})), Some(Some(TurnOrigin::Agent)));
        // An empty or auto-submitted prompt is still a prompt, and still answers:
        // leaving it `None` would let the previous answer stand for a new turn.
        assert_eq!(begun_by("UserPromptSubmit", &json!({"prompt": ""})), Some(Some(TurnOrigin::Person)));
        assert_eq!(begun_by("UserPromptSubmit", &json!({"prompt": "<task-notification>\n<status>completed</status>\n</task-notification>"})), Some(Some(TurnOrigin::Notification)));
        assert_eq!(begun_by("UserPromptSubmit", &json!({"prompt": "[Cross-session idle notice] another session went idle"})), Some(Some(TurnOrigin::Notification)), "every prompt Claude Code submits on its own account");

        // Every other event says nothing, so `apply_set` leaves the row's answer
        // alone rather than overwriting it mid-turn.
        assert_eq!(begun_by("Stop", &json!({"last_assistant_message": "Done."})), Some(None));
        // A typed `/pull`'s own early Working signal, which lands before the
        // prompt does. It must not answer: the prompt that follows is what knows.
        assert_eq!(begun_by("UserPromptExpansion", &json!({"expansion_type": "slash_command", "prompt": "/pull"})), Some(None));
    }

    #[test]
    fn stop_with_empty_background_tasks_array_is_done() {
        let p = json!({"last_assistant_message": "Done.", "background_tasks": []});
        let (status, _) = classify("Stop", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Done);
    }

    #[test]
    fn stop_question_takes_precedence_over_background_tasks() {
        // A hand-back question wins over Waiting — the user needs to act, even
        // while background work continues.
        let p = json!({
            "last_assistant_message": "Should I deploy?",
            "background_tasks": [{"id": "1", "type": "shell", "status": "running"}]
        });
        let (status, label) = classify("Stop", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Blocked);
        assert_eq!(label.as_deref(), Some("has a question"));
    }

    #[test]
    fn waiting_from_shell_task_arms_the_backstop() {
        // A background `shell` command can be killed silently (fires no hook),
        // so the WAIT it holds needs the `waiting_settle` time-backstop.
        let p = json!({
            "last_assistant_message": "Kicked off the batch.",
            "background_tasks": [{"type": "shell", "command": "npm run dev"}]
        });
        let c = classify_stop(&p, NO_RULES, "<!-- {nonce} -->");
        assert_eq!(c.status, Status::Waiting);
        assert!(c.waiting_backstop_armed, "shell task must arm the backstop");
    }

    #[test]
    fn waiting_from_subagent_only_disarms_the_backstop() {
        // A background subagent always resolves with a completion turn, so its
        // WAIT must NOT be time-settled — time-settling a live subagent would
        // falsely mark it Done. Leave the backstop disarmed.
        let p = json!({
            "last_assistant_message": "Spawned the reviewer.",
            "background_tasks": [{"type": "subagent", "agent_type": "code-reviewer"}]
        });
        let c = classify_stop(&p, NO_RULES, "<!-- {nonce} -->");
        assert_eq!(c.status, Status::Waiting);
        assert!(!c.waiting_backstop_armed, "subagent-only WAIT must leave the backstop disarmed");
    }

    #[test]
    fn waiting_from_mixed_tasks_arms_the_backstop() {
        // A shell task alongside a subagent still arms the backstop — the shell
        // is the silently-killable one.
        let p = json!({
            "background_tasks": [
                {"type": "subagent", "agent_type": "explorer"},
                {"type": "shell", "command": "cargo test"}
            ]
        });
        let c = classify_stop(&p, NO_RULES, "<!-- {nonce} -->");
        assert_eq!(c.status, Status::Waiting);
        assert!(c.waiting_backstop_armed);
    }

    #[test]
    fn waiting_from_non_shell_task_disarms_the_backstop() {
        // The printlab regression: a running Workflow reports a `type` that's
        // neither "shell" nor "subagent". Like a subagent it resolves with a
        // completion turn, so it must NOT be time-settled — only a killable shell
        // arms the backstop. Covers Workflow, an unknown future type, and a
        // task with no `type` field at all.
        for t in [json!({"type": "workflow"}), json!({"type": "future-thing"}), json!({})] {
            let p = json!({"background_tasks": [t]});
            let c = classify_stop(&p, NO_RULES, "<!-- {nonce} -->");
            assert_eq!(c.status, Status::Waiting);
            assert!(!c.waiting_backstop_armed, "a non-shell task must leave the backstop disarmed");
        }
    }

    #[test]
    fn a_monitor_arms_the_backstop_like_a_shell() {
        // A Monitor was reported as `shell` until Claude Code 2.1.329, and the
        // user can stop it from the task list just as silently.
        let p = json!({"background_tasks": [{"type": "monitor", "status": "running", "command": "tail -f log"}]});
        let c = classify_stop(&p, NO_RULES, "<!-- {nonce} -->");
        assert_eq!(c.status, Status::Waiting);
        assert!(c.waiting_backstop_armed);
    }

    #[test]
    fn a_pending_wakeup_waits_with_the_backstop_disarmed() {
        let p = json!({"background_tasks": [], "session_crons": [{"id": "c1", "schedule": "*/30 * * * *", "recurring": true, "prompt": "/loop check"}]});
        let c = classify_stop(&p, NO_RULES, "<!-- {nonce} -->");
        assert_eq!(c.status, Status::Waiting);
        assert!(!c.waiting_backstop_armed, "a wakeup starts its own turn");
        assert!(c.reason.contains("1 cron"), "{}", c.reason);
        let empty = json!({"background_tasks": [], "session_crons": []});
        assert_eq!(classify_stop(&empty, NO_RULES, "<!-- {nonce} -->").status, Status::Done);
    }

    // ----- classify: Notification -----

    #[test]
    fn notification_permission_prompt_is_ignored() {
        // `PermissionRequest` reported the same dialog seconds earlier, with the
        // tool named and the subagent identified; this echo carries neither.
        let p = json!({
            "notification_type": "permission_prompt",
            "message": "Claude needs your permission to use Bash"
        });
        assert!(classify("Notification", &p, NO_RULES).is_none());
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "notification_type": "permission_prompt", "message": "Claude needs your permission to use Bash" });
        assert!(matches!(dispatch("Notification", &p, &cfg), AdapterOutput::Ignore));
    }

    #[test]
    fn notifications_that_report_nothing_about_the_row_are_ignored() {
        // A sign-in once marked the row BLOCK through the old default.
        for t in ["auth_success", "auth_storage_failure", "elicitation_dialog", "elicitation_url_dialog", "elicitation_complete", "elicitation_response", "agent_needs_input", "agent_completed", "plugin_notification", "a_type_added_later", ""] {
            let p = json!({"notification_type": t, "message": "Claude needs your attention"});
            assert!(classify("Notification", &p, NO_RULES).is_none(), "{t} must move nothing");
        }
    }

    #[test]
    fn usage_limit_notifications_move_the_row() {
        let classify_type = |t: &str| classify("Notification", &json!({"notification_type": t, "message": "m"}), NO_RULES).unwrap();
        assert_eq!(classify_type("quota_auto_resume_stale").0, Status::Blocked);
        assert_eq!(classify_type("quota_auto_resume_fired"), (Status::Working, None));
        assert_eq!(classify_type("quota_auto_resume_disabled").0, Status::Error);
    }

    #[test]
    fn notification_idle_prompt_is_ignored() {
        // `idle_prompt` is no longer classified — `Stop` already settled the row,
        // so the redundant (and flaky) transcript re-scan was removed.
        let p = json!({"notification_type": "idle_prompt"});
        assert!(classify("Notification", &p, NO_RULES).is_none());
    }

    // ----- classify: PreToolUse -----

    #[test]
    fn pre_tool_use_ask_user_question_is_blocked_with_question_label() {
        let p = json!({"tool_name": "AskUserQuestion", "tool_input": {"questions": [{"question": "?"}]}});
        let (status, label) = classify("PreToolUse", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Blocked);
        assert_eq!(label.as_deref(), Some("has a question"));
    }

    #[test]
    fn pre_tool_use_exit_plan_mode_is_blocked_with_plan_label() {
        let p = json!({"tool_name": "ExitPlanMode", "tool_input": {"plan": "..."}});
        let (status, label) = classify("PreToolUse", &p, NO_RULES).unwrap();
        assert_eq!(status, Status::Blocked);
        assert_eq!(label.as_deref(), Some("plan approval"));
    }

    #[test]
    fn pre_tool_use_for_unrelated_tool_is_ignored() {
        let p = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        assert!(classify("PreToolUse", &p, NO_RULES).is_none());
    }

    #[test]
    fn pre_tool_use_without_tool_name_is_ignored() {
        assert!(classify("PreToolUse", &json!({}), NO_RULES).is_none());
    }

    // ----- classify: SessionStart -----

    #[test]
    fn session_start_is_clean_only_where_the_source_says_the_context_is_empty() {
        // `clear` and `startup` are the two sources that vouch for themselves.
        // The rest carry a conversation forward, and an absent `source` carries
        // no evidence at all — both land on the neutral sink rather than
        // claiming there is nothing to come back to.
        for source in ["clear", "startup"] {
            let (status, label) = classify("SessionStart", &json!({"source": source}), NO_RULES).unwrap();
            assert_eq!(status, Status::Idle, "{source}");
            assert_eq!(label, None);
        }
        for source in ["resume", "compact", "fork", "something-new"] {
            let (status, _) = classify("SessionStart", &json!({"source": source}), NO_RULES).unwrap();
            assert_eq!(status, Status::Done, "{source}");
        }
        let (status, _) = classify("SessionStart", &json!({}), NO_RULES).unwrap();
        assert_eq!(status, Status::Done, "no source field is an absence of evidence");
    }

    #[test]
    fn an_empty_notification_moves_nothing() {
        // It says nothing about the session, so it must not be an answer. While
        // `Idle` was the evidence-free sink this was harmless; it would now
        // stamp "nothing to come back to" onto whatever row it landed on.
        assert!(classify("Notification", &json!({}), NO_RULES).is_none());
    }

    // ----- classify: unknown -----

    #[test]
    fn unknown_event_returns_none() {
        assert!(classify("PreToolUse", &json!({}), NO_RULES).is_none());
    }

    // ----- question_reason / evidence_snippet (decision-log evidence) -----

    #[test]
    fn question_reason_names_the_matched_rule() {
        let rule_for = |text| question_reason(text, NO_RULES).map(|(rule, _)| rule);
        assert_eq!(rule_for("Should I proceed?"), Some("text ends with '?'"));
        assert_eq!(
            rule_for("Want me to add that? The plan continues here."),
            Some("permission-seeking phrase before a '?'"),
        );
        assert_eq!(
            rule_for("Paste the full error output here."),
            Some("sentence-initial hand-back request"),
        );
        assert_eq!(rule_for("All done. Everything passed."), None);
    }

    #[test]
    fn evidence_snippet_keeps_short_text_and_tails_long_text() {
        assert_eq!(evidence_snippet("All done."), "All done.");
        let long = format!("{} Push?", "x".repeat(400));
        let snip = evidence_snippet(&long);
        assert!(snip.starts_with('…'), "long text is tail-truncated with a leading ellipsis");
        assert!(snip.ends_with("Push?"), "the trailing question survives truncation");
        assert!(snip.chars().count() <= 161);
    }

    // ----- is_a_question -----

    #[test]
    fn is_a_question_simple_question_mark() {
        assert!(is_a_question("Should I proceed?", NO_RULES));
    }

    #[test]
    fn is_a_question_no_question_mark() {
        assert!(!is_a_question("All done.", NO_RULES));
    }

    #[test]
    fn is_a_question_empty_text() {
        assert!(!is_a_question("", NO_RULES));
    }

    #[test]
    fn is_a_question_strips_trailing_option_list() {
        assert!(is_a_question(
            "Save these? (all / numbers / none)",
            NO_RULES
        ));
    }

    #[test]
    fn is_a_question_bold_wrapped_question_is_detected() {
        // Regression: a final "**Push?**" must read as a question. The trailing
        // "**" used to hide the "?" so the row went Done instead of Blocked.
        assert!(is_a_question(
            "Remote was in sync, so this will fast-forward cleanly.\n\n**Push?**",
            NO_RULES
        ));
    }

    #[test]
    fn is_a_question_other_markdown_emphasis_is_stripped() {
        assert!(is_a_question("*continue?*", NO_RULES));
        assert!(is_a_question("`run this?`", NO_RULES));
        assert!(is_a_question("__ready to deploy?__", NO_RULES));
        assert!(is_a_question("## Proceed?", NO_RULES));
    }

    #[test]
    fn is_a_question_bold_question_with_trailing_options() {
        assert!(is_a_question("**Save these?** (all / none)", NO_RULES));
    }

    #[test]
    fn is_a_question_bold_statement_is_not_a_question() {
        assert!(!is_a_question("**All done.**", NO_RULES));
    }

    #[test]
    fn is_a_question_strips_trailing_option_list_with_extra_whitespace() {
        assert!(is_a_question(
            "Continue?   (yes / no)  \n",
            NO_RULES
        ));
    }

    #[test]
    fn is_a_question_does_not_strip_unrelated_parens() {
        // Trailing "(foo.py)" doesn't follow a "?", so we don't strip and the
        // text doesn't end with "?" → not a question.
        assert!(!is_a_question("Look at this code (foo.py)", NO_RULES));
    }

    #[test]
    fn is_a_question_keeps_inline_parens() {
        assert!(is_a_question("Should I update foo (the helper)?", NO_RULES));
    }

    #[test]
    fn is_a_question_benign_closer_with_options_is_not_a_question() {
        let closers = vec!["What's next?".to_string()];
        assert!(!is_a_question("What's next? (continue / stop)", with_closers(&closers)));
    }

    #[test]
    fn is_a_question_benign_closer_alone_is_not_a_question() {
        let closers = vec!["What's next?".to_string()];
        for text in ["What's next?", "what's next?", "Done. What's next?"] {
            assert!(!is_a_question(text, with_closers(&closers)), "text: {}", text);
        }
    }

    #[test]
    fn is_a_question_non_matching_closer_still_awaits() {
        let closers = vec!["What's next?".to_string()];
        assert!(is_a_question("Which option do you prefer?", with_closers(&closers)));
    }

    #[test]
    fn is_a_question_are_you_good_closer_is_not_a_question() {
        // Real printlab corpus: an "or are you good?" sign-off excuses the whole
        // closing sentence even though it opens with "Want me to" — the offer is
        // optional, so the row settles Done rather than Blocked.
        let closers = vec!["or are you good?".to_string()];
        for text in [
            "or are you good?",
            "Want me to drive a quick browser check on a real multi-object 3MF, or are you good?",
        ] {
            assert!(!is_a_question(text, with_closers(&closers)), "text: {}", text);
        }
    }

    #[test]
    fn benign_closer_does_not_suppress_earlier_ask() {
        // The closer only excuses its own closing sentence; a genuine ask in an
        // earlier sentence still awaits.
        let closers = vec!["or are you good?".to_string()];
        assert!(is_a_question(
            "Should I delete the backup first? Or are you good?",
            with_closers(&closers)
        ));
    }

    // ----- trailing `Note:` paragraphs (housekeeping after the hand-back) -----

    #[test]
    fn trailing_note_paragraph_does_not_mask_the_closing_question() {
        // The real bug: a commit plan ending in "Shall I proceed?" carried a
        // trailing "Note:" housekeeping paragraph, so the final-message checks
        // saw only the note and settled Done. Peeling the note first exposes the
        // question, so the row awaits.
        let text = "I plan to create 9 commits.\n\nI plan to create 9 commit(s) with these changes. Shall I proceed?\n\nNote: I also genericized \"X Lab\" to \"Y Co.\" per the confidentiality check while you were away — flag if you'd rather keep the original.";
        assert!(is_a_question(text, NO_RULES));
    }

    #[test]
    fn multiple_trailing_notes_are_all_peeled() {
        let text = "Ready to go. Should I deploy?\n\nNote: bumped the version.\n\nNote: cleaned up temp files.";
        assert!(is_a_question(text, NO_RULES));
    }

    #[test]
    fn trailing_note_after_a_statement_stays_done() {
        // No question anywhere — peeling the note must not invent one.
        let text = "All wrapped up and pushed.\n\nNote: I also tidied the imports.";
        assert!(!is_a_question(text, NO_RULES));
    }

    #[test]
    fn a_note_that_is_itself_a_question_still_awaits() {
        // The only ask lives inside the note — the guard keeps it (a note that is
        // itself a hand-back is not peeled), so the row still awaits.
        let text = "Deployed and green.\n\nNote: should I also tag the release?";
        assert!(is_a_question(text, NO_RULES));
    }

    #[test]
    fn note_only_stripped_when_trailing() {
        // A note in the *middle* isn't housekeeping-after-the-close; the trailing
        // paragraph is a plain statement, so nothing is peeled and it reads Done.
        let text = "Note: this took two passes.\n\nEverything is committed and pushed.";
        assert!(!is_a_question(text, NO_RULES));
    }

    #[test]
    fn are_you_good_closer_default_config() {
        // Shipped default closer list includes "or are you good?", so a fresh
        // config treats the sign-off as Done without any user tuning.
        let cfg = Config::default();
        let text = "Want me to run the lint pass, or are you good?";
        assert!(!is_a_question(text, QuestionRules::from_config(&cfg)));
    }

    #[test]
    fn leave_it_closer_default_config() {
        // "…, or leave it?" is an offer-to-do-next sign-off, not a hand-back —
        // the default closer list excuses the whole offer sentence ("want to").
        let cfg = Config::default();
        let text = "Want to pick that up now, or leave it?";
        assert!(!is_a_question(text, QuestionRules::from_config(&cfg)));
    }

    #[test]
    fn work_on_closer_default_config() {
        // A "what would you like to work on?" sign-off is a "what next" offer
        // (the task is done, awaiting the next one), not a mid-task hand-back, so
        // the shipped default closer list settles it Done. Both real corpus forms
        // end with the phrase, so the suffix closer catches them.
        let cfg = Config::default();
        for text in [
            "Ready when you are — what would you like to work on?",
            "I'm ready to help. What would you like to work on?",
            "All committed and pushed. What would you like to work on next?",
        ] {
            assert!(!is_a_question(text, QuestionRules::from_config(&cfg)), "text: {}", text);
        }
        // Guard: a genuine mid-task decision still awaits — it does not end with
        // the benign "work on?" phrase.
        assert!(is_a_question("How would you like to proceed?", QuestionRules::from_config(&cfg)));
    }

    #[test]
    fn leave_it_parked_closer_default_config() {
        // "…, or leave it parked?" is the same offer-to-do-next sign-off as
        // "or leave it?" but with a trailing word, so it needs its own closer —
        // the default list excuses the whole offer sentence.
        let cfg = Config::default();
        let text = "Want me to pick that up next, or leave it parked?";
        assert!(!is_a_question(text, QuestionRules::from_config(&cfg)));
    }

    #[test]
    fn leave_that_to_you_closer_default_config() {
        // "…, or leave that to you?" hands the choice back as a sign-off, not an
        // open question — the default closer list excuses the whole offer sentence.
        let cfg = Config::default();
        let text = "Want me to deploy so the running widget gets the new default, or leave that to you?";
        assert!(!is_a_question(text, QuestionRules::from_config(&cfg)));
    }

    #[test]
    fn check_it_yourself_closer_default_config() {
        // "…, or are you set to check it yourself?" offers the user the out of
        // handling it — a sign-off, not a hand-back. The opener is the
        // permission-seeking "Want me to …", so only the closer (which strips the
        // whole closing sentence) can excuse it; a benign opener wouldn't.
        let cfg = Config::default();
        let text = "Want me to pull up /admin/imports in the browser to eyeball it, or are you set to check it yourself?";
        assert!(!is_a_question(text, QuestionRules::from_config(&cfg)));
    }

    // ----- benign openers (offer questions) -----

    fn with_openers(openers: &[String]) -> QuestionRules<'_> {
        QuestionRules { closers: &[], openers }
    }

    #[test]
    fn benign_opener_offer_is_not_a_question() {
        // A question whose final sentence opens with "anything" is an optional
        // offer to do more, not a hand-back — every one of these is drawn from
        // real assistant sign-offs in prompt_history.json.
        let openers = vec!["anything".to_string()];
        for text in [
            "Anything you'd like to look at?",
            "Anything you'd like me to pick up from here?",
            "anything to adjust?",
            "I've finished the refactor and tests pass.\n\nAnything else?",
        ] {
            assert!(!is_a_question(text, with_openers(&openers)), "text: {}", text);
        }
    }

    #[test]
    fn benign_opener_does_not_suppress_embedded_ask() {
        // An offer that also poses a real decision still awaits: the bare-`?`
        // path is skipped, but the permission-seeking path catches "shall i" /
        // "ready to" even though the sentence opens with a benign offer word.
        let openers = vec!["anything".to_string()];
        assert!(is_a_question("Anything else, or shall I commit the batch?", with_openers(&openers)));
        assert!(is_a_question("Anything else, or ready to commit?", with_openers(&openers)));
    }

    #[test]
    fn benign_opener_only_applies_to_the_final_sentence() {
        // An earlier "Anything…" mention must not neutralize a genuine closing
        // question — only the final sentence's opener is consulted.
        let openers = vec!["anything".to_string()];
        assert!(is_a_question("Anything goes here. Should I proceed?", with_openers(&openers)));
    }

    #[test]
    fn benign_opener_default_config_neutralizes_offer() {
        // The shipped default opener list is `["anything"]`, so a fresh config
        // treats the offer as Done without any user tuning.
        let cfg = Config::default();
        assert!(!is_a_question("Anything you'd like to look at?", QuestionRules::from_config(&cfg)));
    }

    // ----- permission-seeking in last paragraph -----

    #[test]
    fn permission_seeking_want_me_to_mid_paragraph() {
        assert!(is_a_question(
            "The state is ephemeral. Want me to add persistence? The plan: write sessions.json to disk.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_shall_i_mid_paragraph() {
        assert!(is_a_question(
            "Three changes here. Shall I proceed? I'll create separate commits.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_should_i_mid_paragraph() {
        assert!(is_a_question(
            "Found the issue. Should I use the cached value? It would avoid the network call.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_do_you_want_mid_paragraph() {
        assert!(is_a_question(
            "Deployed. Do you want me to run the tests? I can also check coverage.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_ready_to_mid_paragraph() {
        // "Ready to <action>?" approval prompts whose "?" isn't last —
        // ("Ready to tag v0.5.1 and push it? Reply with y …").
        assert!(is_a_question(
            "Ready to tag v0.5.1 and push it? Reply with y to tag + push, or tell me what to tweak in the notes first.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_save_prompt_with_trailing_clause() {
        // The /reflect and /commit skills close with "Save this/these? (...)"
        // menus a trailing clause can follow, so the text doesn't end with "?".
        // The "save this?"/"save these?" phrasing flips it to blocked.
        assert!(is_a_question(
            "Save this? (all / 1 / none) — then I'll run /commit.",
            NO_RULES
        ));
        assert!(is_a_question(
            "Save these? (all / numbers / none) — I'll commit after.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_save_without_question_mark_is_not_blocked() {
        // The "?" is baked into the phrase, so a declarative "save this ..."
        // must not match — only the literal "save this?" question does.
        assert!(!is_a_question(
            "Let me save this config before continuing. Running the build now.",
            NO_RULES
        ));
    }

    #[test]
    fn directed_question_mid_paragraph_is_blocked() {
        // Direct second-person questions whose paragraph continues past the "?".
        for text in [
            "Can you reopen the history and confirm the line is there? If not, I'll dig in.",
            "Could you paste that line? It'll look like a JSON blob.",
            "Did you try the admin launch? That's the most likely fix.",
            "Want to try a clean test? Reset the config and relaunch.",
        ] {
            assert!(is_a_question(text, NO_RULES), "text: {}", text);
        }
    }

    #[test]
    fn confirm_prompt_with_question_not_last_is_blocked() {
        // Approval prompt whose "?" is followed by a plan/tail — the exact
        // shape of the release skill's "Confirm vX? On approval I'll …".
        assert!(is_a_question(
            "Confirm v0.5.0 and these notes? On approval I'll tag and push.",
            NO_RULES
        ));
        // Trailing space guards against `confirmed` / `confirmation` matching
        // a declarative sentence that happens to share a paragraph with a "?".
        // (Bare "confirm" would false-positive here; "confirm " does not, and
        // the text doesn't end with "?" so the trailing-? path stays quiet.)
        assert!(!is_a_question(
            "The change is confirmed working. Does that match? Shipping it now.",
            NO_RULES
        ));
    }

    #[test]
    fn paste_request_is_blocked() {
        // A sentence-initial "Paste ..." imperative means the agent is waiting.
        assert!(is_a_question("Paste the tableinfos output and I'll finish arena.", NO_RULES));
        assert!(is_a_question("Looks good. Paste whatever it prints.", NO_RULES));
    }

    #[test]
    fn paste_mention_mid_sentence_is_not_blocked() {
        // Only a sentence-initial imperative counts — a mention does not.
        assert!(!is_a_question("You can paste this into the terminal later. All set.", NO_RULES));
        assert!(!is_a_question("I'll paste the result here once it's done.", NO_RULES));
    }

    #[test]
    fn please_provide_request_is_blocked() {
        // A sentence-initial "Please provide ..." imperative hands back to the user.
        assert!(is_a_question(
            "Please provide the model group (e.g. `other`, `inserts`) and the model name.",
            NO_RULES
        ));
        assert!(is_a_question("Looks good. Please provide your API key.", NO_RULES));
    }

    #[test]
    fn confirm_request_without_question_mark_is_blocked() {
        // A sentence-initial "Confirm ..." imperative hands back even without a `?`.
        assert!(is_a_question("Confirm to tag v1.2.0, or request edits.", NO_RULES));
        assert!(is_a_question(
            "Skipped as internal: docs and the memory chore. Confirm to tag v1.2.0, or request edits.",
            NO_RULES
        ));
        // "Confirmed ..." is a statement, not a hand-back — trailing space keeps it out.
        assert!(!is_a_question("Confirmed: the fix works on both platforms.", NO_RULES));
    }

    #[test]
    fn reply_request_is_blocked() {
        // A /wrap-up summary: the hand-back sits mid-paragraph, with a statement after it.
        assert!(is_a_question(
            "The gate (build, lint and tests) passed on the current tree. Reply `go` to finish. With nothing to commit, that moves straight to the deploy, publish and release offers.",
            NO_RULES
        ));
        assert!(is_a_question("Reply deploy, publish, both, or neither.", NO_RULES));
        assert!(!is_a_question("I replied to the issue and closed it.", NO_RULES));
        assert!(!is_a_question("Replying here would duplicate the thread, so I left it.", NO_RULES));
    }

    #[test]
    fn please_note_is_not_blocked() {
        // Informational "Please ..." openers must not register as hand-backs.
        assert!(!is_a_question("Please note the migration runs on next launch.", NO_RULES));
        assert!(!is_a_question("Done. Please see the updated README for details.", NO_RULES));
    }

    #[test]
    fn permission_seeking_only_checks_last_paragraph() {
        // Question in first paragraph, statement in last — should NOT match.
        assert!(!is_a_question(
            "Want me to fix it?\n\nI went ahead and fixed it. All tests pass.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_case_insensitive() {
        assert!(is_a_question(
            "WANT ME TO add this? Here's the plan.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_no_question_mark_after_phrase() {
        assert!(!is_a_question(
            "I want me to clarify: the fix is in place. All done.",
            NO_RULES
        ));
    }

    #[test]
    fn permission_seeking_does_not_match_unrelated_question_in_last_para() {
        // A self-directed musing question ("Let me investigate — does …?") in
        // the last paragraph must not register: no permission-seeking phrase,
        // the text doesn't end with "?", and the leading-question path is
        // excluded by the SELF_DIRECTED_OPENERS guard ("Let me ").
        assert!(!is_a_question(
            "Let me investigate — does the bug have a cleaner fix at the rotate_vector level? This affects what we do next.",
            NO_RULES
        ));
    }

    // ----- leading question in last paragraph -----

    #[test]
    fn leading_question_with_trailing_sentence_is_a_question() {
        // The reported bug: a hand-back whose question leads, then a closing
        // statement follows — so the whole text doesn't end with "?" and no
        // permission-seeking phrase matches. The first-sentence path catches it.
        assert!(is_a_question(
            "Apply this one edit? (yes / no) Everything else is already aligned.",
            NO_RULES
        ));
    }

    #[test]
    fn leading_question_self_directed_opener_is_not_a_question() {
        // Same shape as the bug, but a first-person opener marks it as the agent
        // about to act, not asking. These must stay Done.
        for text in [
            "Let me check the logs first? Actually, I'll just run it.",
            "I'll refactor this? No — splitting it is cleaner. Doing that now.",
        ] {
            assert!(!is_a_question(text, NO_RULES), "text: {}", text);
        }
    }

    #[test]
    fn leading_question_bare_glyph_mention_is_not_a_question() {
        // A literal mention of the "?" glyph (after markdown strip, "a ? ...")
        // isn't a sentence terminator — the char before "?" is a space.
        assert!(!is_a_question(
            "I added a path for text ending in a `?` followed by an option menu. Done.",
            NO_RULES
        ));
    }

    #[test]
    fn leading_question_benign_closer_is_not_a_question() {
        let closers = vec!["What's next?".to_string()];
        assert!(!is_a_question(
            "What's next? I'll wait for your call.",
            with_closers(&closers)
        ));
    }

    #[test]
    fn leading_question_path_requires_the_first_sentence_to_be_the_question() {
        // Contract of the helper itself: when the first sentence is a statement
        // and the question comes second, this path stays out (other paths own
        // the trailing-"?" / permission-phrase cases). Tested directly because
        // through `is_a_question` a trailing "?" would mask it via path 1.
        assert!(!last_paragraph_opens_with_question(
            "The migration is ready. Looks good to you?",
            NO_RULES
        ));
        assert!(last_paragraph_opens_with_question(
            "Looks good to you? The migration is ready.",
            NO_RULES
        ));
    }

    // ----- go-ahead request in any paragraph -----

    #[test]
    fn go_ahead_request_above_closing_paragraphs_is_a_question() {
        let prompt = "Reply `go` to take every recommendation and commit and push, or override by item:\n`memo C3 M1`, `hold` (everything but the push).\nAnything you do not name keeps its recommendation.";
        let push = "This pushes three commits, plus a fourth for R1, to `main` on GitHub.";
        let (rule, evidence) = question_reason(&format!("The review is finished.\n\n{prompt}\n\n{push}"), NO_RULES).unwrap();
        assert_eq!(rule, "go-ahead request in any paragraph");
        assert!(evidence.starts_with("Reply go to take every recommendation"), "the log quotes the request: {evidence}");
        assert!(evidence.ends_with('…') && evidence.chars().count() <= 161, "{evidence}");
        assert!(is_a_question(&format!("{prompt}\n\n- C3: server maintenance.\n\n{push}"), NO_RULES));
    }

    #[test]
    fn reworded_go_ahead_request_is_a_question() {
        for request in [
            "Press Copy answer on the page and paste it here, or reply `go` to take every recommendation and commit and push.",
            "Press Copy answer on the page and paste it here or reply `go` to take every recommendation.",
            "Press Copy answer on the page and paste it here, or reply `go` in chat to take every recommendation, commit and push.",
            "Press Copy answer there and paste it here, or reply `go` (`hold` holds back the push).",
            "If you'd rather answer in chat, reply `go` to take every recommendation and commit and push.",
            "To answer in chat instead: reply `go` to take every recommendation, commit and push.",
            "You can also reply `go` to take every recommendation, commit and push, or `hold` to commit only.",
        ] {
            assert!(is_a_question(request, NO_RULES), "{request}");
            assert!(is_a_question(&format!("{request}\n\nThis pushes three commits."), NO_RULES), "{request}");
        }
    }

    #[test]
    fn other_replies_above_the_last_paragraph_are_not_a_question() {
        for earlier in [
            "Reply `fix` to have me add it.",
            "Reply `deploy` if you want it anyway.",
            "Open memos:\n8. Reply to issue 8 about achievements",
            "You can reply go to skip it.",
            "Its final message asked you to reply `go` to take every recommendation.",
        ] {
            assert!(!is_a_question(&format!("{earlier}\n\nThis section is finished."), NO_RULES), "{earlier}");
        }
    }

    // ----- hand-back question before a trailing outro -----

    #[test]
    fn handback_question_before_trailing_outro_is_a_question() {
        // The real corpus miss: a hand-back whose question sits one paragraph up,
        // trailed by a standalone "Then I'll …" outro. The single-last-paragraph
        // checks miss it because the final paragraph is the outro, not the question.
        assert!(is_a_question(
            "## One thing left — your call\n\nWant me to (a) sweep all the notes, (b) just fix the 2 stale ones, or (c) leave them as historical record?\n\nThen I'll /commit — which closes the last memo.",
            NO_RULES
        ));
        // Minimal shapes, both outro openers.
        assert!(is_a_question("Should I use the cached value?\n\nThen I'll run the tests.", NO_RULES));
        assert!(is_a_question("Want me to proceed?\n\nOnce you confirm I'll push.", NO_RULES));
    }

    #[test]
    fn self_answered_question_before_outro_stays_done() {
        // The trailing paragraph reports completed work and opens with none of the
        // outro connectives, so the rhetorical question two paragraphs up must NOT
        // flip the row to a question. (Same fixture as the last-paragraph guard.)
        assert!(!is_a_question(
            "Want me to fix it?\n\nI went ahead and fixed it. All tests pass.",
            NO_RULES
        ));
    }

    #[test]
    fn trailing_outro_without_a_question_above_stays_done() {
        // A "Then I'll …" outro after a plain statement is not a hand-back.
        assert!(!is_a_question(
            "The refactor is complete and lint is clean.\n\nThen I'll move on to the tests.",
            NO_RULES
        ));
    }

    #[test]
    fn benign_closer_before_outro_stays_done() {
        // A benign closer two paragraphs up is still excused even with an outro.
        let closers = vec!["What's next?".to_string()];
        assert!(!is_a_question(
            "Everything is deployed.\n\nWhat's next?\n\nThen I'll wait for your call.",
            with_closers(&closers)
        ));
    }

    // ----- dispatch: integration -----

    #[test]
    fn dispatch_session_end_returns_clear() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({"cwd": "d:/projects/foo"});
        match dispatch("SessionEnd", &p, &cfg) {
            AdapterOutput::Clear { id } => assert_eq!(id, "foo"),
            _ => panic!("expected Clear"),
        }
    }

    #[test]
    fn dispatch_unknown_event_is_ignore() {
        let cfg = cfg_with(None, &[]);
        assert!(matches!(
            dispatch("PreToolUse", &json!({}), &cfg),
            AdapterOutput::Ignore
        ));
    }

    /// The envelope is read off the raw prompt, with its lines, and only on the
    /// event that is a prompt arriving.
    #[test]
    fn a_prompt_another_agent_wrote_carries_its_envelope_to_the_http_layer() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let envelope = "<cross-session-message from=\"uds:/tmp/cc-socks/7.sock\" from-name=\"peer\" from-mode=\"prompting\">\nfirst line\nsecond line\n</cross-session-message>";
        let message = |event: &str, prompt: &str| match dispatch(event, &json!({ "cwd": "d:/projects/demo", "prompt": prompt, "expansion_type": "slash_command" }), &cfg) {
            AdapterOutput::Set { agent_message, input, .. } => (agent_message, input.delegated_task),
            other => panic!("expected Set, got {other:?}"),
        };
        let expected = crate::peer_message::AgentMessage::Local { inbox: Some("/tmp/cc-socks/7.sock".into()), name: Some("peer".into()), body: "first line\nsecond line".into() };
        assert_eq!(message("UserPromptSubmit", envelope), (Some(expected), None), "settling it is the HTTP layer's job");
        assert_eq!(message("UserPromptSubmit", "fix the parser"), (None, None));
        assert_eq!(message("UserPromptExpansion", envelope).0, None, "only the prompt that becomes the task");
    }

    #[test]
    fn dispatch_stop_failure_sets_error_with_reason() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "reason": "overloaded" });
        match dispatch("StopFailure", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                assert_eq!(input.status, Status::Error);
                assert_eq!(input.label.as_deref(), Some("overloaded"));
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn dispatch_stop_failure_without_reason_falls_back() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo" });
        match dispatch("StopFailure", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                assert_eq!(input.status, Status::Error);
                assert_eq!(input.label.as_deref(), Some("turn failed"));
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn dispatch_permission_request_awaits_with_tool() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "tool_name": "Bash" });
        match dispatch("PermissionRequest", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                assert_eq!(input.status, Status::Blocked);
                assert_eq!(input.label.as_deref(), Some("needs approval: Bash"));
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn subagent_permission_request_opens_a_prompt_for_its_agent() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let input = json!({"command": "cargo test", "description": "run the suite"});
        let transcript = Path::new("/tmp").join("s1.jsonl");
        let p = json!({
            "cwd": "d:/projects/demo", "tool_name": "Bash", "tool_input": input,
            "agent_id": "a1b2", "agent_type": "code-reviewer", "transcript_path": transcript.to_str().unwrap(), "session_id": "s1"
        });
        match dispatch("PermissionRequest", &p, &cfg) {
            AdapterOutput::Set { input: set, subagent: SubagentEffect::PromptOpened(prompt), reason, .. } => {
                assert_eq!(set.status, Status::Blocked);
                assert_eq!(prompt.agent_id, "a1b2");
                assert_eq!(prompt.session_id, "s1", "a main Stop settles only its own session's prompts");
                assert_eq!(prompt.agent_type.as_deref(), Some("code-reviewer"));
                assert_eq!(prompt.tool_name, "Bash");
                assert_eq!(prompt.tool_input, input, "the exact input, for narrowing parallel calls");
                assert_eq!(prompt.label, "needs approval: Bash");
                assert_eq!(set.label.as_deref(), Some("needs approval: Bash"), "the row shows the prompt's label");
                assert_eq!(prompt.subagents_dir, Some(Path::new("/tmp").join("s1").join("subagents")));
                assert!(reason.contains("from subagent code-reviewer a1b2"), "{reason}");
            }
            other => panic!("expected a subagent prompt, got {other:?}"),
        }
    }

    #[test]
    fn main_permission_request_opens_no_subagent_prompt() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        for p in [
            json!({ "cwd": "d:/projects/demo", "tool_name": "Bash" }),
            json!({ "cwd": "d:/projects/demo", "tool_name": "Bash", "agent_id": "" }),
            json!({ "cwd": "d:/projects/demo", "tool_name": "Bash", "agent_id": "  " }),
        ] {
            match dispatch("PermissionRequest", &p, &cfg) {
                AdapterOutput::Set { input, subagent: SubagentEffect::Untouched, .. } => assert_eq!(input.status, Status::Blocked),
                other => panic!("the main agent's own dialog sets its status: {other:?}"),
            }
        }
    }

    #[test]
    fn subagents_dir_sits_beside_the_main_transcript() {
        let base = Path::new("projects").join("-d-projects-demo");
        assert_eq!(subagents_dir_for(&base.join("abc.jsonl")), base.join("abc").join("subagents"));
    }

    #[test]
    fn permission_request_for_a_user_gating_tool_keeps_its_own_label() {
        // `PreToolUse` already labelled these; the dialog that follows must not
        // overwrite "has a question" with "needs approval: AskUserQuestion".
        for (tool, label) in [("AskUserQuestion", "has a question"), ("ExitPlanMode", "plan approval")] {
            let (status, got) = classify("PermissionRequest", &json!({"tool_name": tool}), NO_RULES).unwrap();
            assert_eq!(status, Status::Blocked);
            assert_eq!(got.as_deref(), Some(label), "{tool}");
        }
    }

    #[test]
    fn stop_without_background_work_ends_every_subagent_prompt() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        for p in [
            json!({ "cwd": "d:/projects/demo", "last_assistant_message": "Done.", "background_tasks": [] }),
            json!({ "cwd": "d:/projects/demo", "last_assistant_message": "Done." }),
            json!({ "cwd": "d:/projects/demo", "last_assistant_message": "Should I deploy?", "background_tasks": [] }),
        ] {
            assert!(matches!(dispatch("Stop", &p, &cfg), AdapterOutput::Set { subagent: SubagentEffect::AllEnded, .. }), "{p}");
        }
    }

    #[test]
    fn stop_with_background_work_leaves_subagent_prompts_alone() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "background_tasks": [{"id": "w1", "type": "workflow", "status": "running"}] });
        match dispatch("Stop", &p, &cfg) {
            AdapterOutput::Set { input, subagent: SubagentEffect::Untouched, .. } => assert_eq!(input.status, Status::Waiting),
            other => panic!("expected an untouched Waiting set, got {other:?}"),
        }
    }

    #[test]
    fn subagent_stop_names_the_agent() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "agent_id": "a1b2", "agent_type": "code-reviewer" });
        match dispatch("SubagentStop", &p, &cfg) {
            AdapterOutput::SubagentStopped { id, agent_id } => assert_eq!((id.as_str(), agent_id.as_str()), ("demo", "a1b2")),
            other => panic!("expected SubagentStopped, got {other:?}"),
        }
    }

    #[test]
    fn subagent_stop_without_agent_id_is_ignored() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        assert!(matches!(dispatch("SubagentStop", &json!({ "cwd": "d:/projects/demo" }), &cfg), AdapterOutput::Ignore));
    }

    #[test]
    fn subagent_permission_request_without_transcript_path_still_opens() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "tool_name": "Bash", "agent_id": "a1b2" });
        match dispatch("PermissionRequest", &p, &cfg) {
            AdapterOutput::Set { subagent: SubagentEffect::PromptOpened(prompt), .. } => {
                assert_eq!(prompt.subagents_dir, None);
                assert_eq!(prompt.tool_input, Value::Null);
            }
            other => panic!("expected a subagent prompt, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_elicitation_awaits() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "message": "Pick a branch" });
        match dispatch("Elicitation", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                assert_eq!(input.status, Status::Blocked);
                assert_eq!(input.label.as_deref(), Some("Pick a branch"));
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn dispatch_elicitation_result_resumes_working() {
        // The user answered the MCP prompt — the row leaves Blocked for Working
        // with no label of its own (the task label is preserved downstream).
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "tool_name": "ask", "user_response": {"branch": "main"} });
        match dispatch("ElicitationResult", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                assert_eq!(input.status, Status::Working);
                assert_eq!(input.label, None);
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn dispatch_precompact_marks_boundary() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "trigger": "manual" });
        match dispatch("PreCompact", &p, &cfg) {
            AdapterOutput::Boundary { id } => assert_eq!(id, "demo"),
            _ => panic!("expected Boundary"),
        }
    }

    #[test]
    fn dispatch_post_model_switch_records_the_new_model_only() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "from_model": "claude-opus-5-5", "to_model": "claude-fable-5-2", "source": "picker" });
        match dispatch("PostModelSwitch", &p, &cfg) {
            AdapterOutput::ModelSwitched { id, model } => assert_eq!((id.as_str(), model.as_str()), ("demo", "claude-fable-5-2")),
            _ => panic!("expected ModelSwitched"),
        }
        let p = json!({ "cwd": "d:/projects/demo" });
        assert!(matches!(dispatch("PostModelSwitch", &p, &cfg), AdapterOutput::Ignore), "a switch naming no model records nothing");
    }

    #[test]
    fn dispatch_interrupt_names_its_row_source_and_reason() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({ "cwd": "d:/projects/demo", "hook_event_name": "Interrupt", "source": "user", "reason": "stop", "via": "terminal" });
        match dispatch("Interrupt", &p, &cfg) {
            AdapterOutput::Interrupted { id, source, reason } => assert_eq!((id.as_str(), source.as_str(), reason.as_str()), ("demo", "user", "stop")),
            _ => panic!("expected Interrupted"),
        }
    }

    #[test]
    fn dispatch_stop_carries_its_model_and_window() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let set = |p: Value| match dispatch("Stop", &p, &cfg) {
            AdapterOutput::Set { input, .. } => input,
            _ => panic!("expected Set"),
        };
        // The shape of a real Claude Code 2.1.353 `Stop`.
        let input = set(json!({ "cwd": "d:/projects/demo", "model": "claude-haiku-5-5", "context_window": {"context_window_size": 1_000_000}, "background_tasks": [], "session_crons": [] }));
        assert_eq!(input.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(input.reported_window, Some(ReportedWindow { model: "claude-haiku-5-5".into(), tokens: 1_000_000 }));
        // A `Stop` from before 2.1.345 carries neither.
        let input = set(json!({ "cwd": "d:/projects/demo" }));
        assert_eq!((input.model, input.reported_window), (None, None));
    }

    #[test]
    fn dispatch_resumed_session_start_carries_its_context_tokens() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let tokens = |p: Value| match dispatch("SessionStart", &p, &cfg) {
            AdapterOutput::Set { input, .. } => input.input_tokens,
            _ => panic!("expected Set"),
        };
        assert_eq!(tokens(json!({ "cwd": "d:/projects/demo", "source": "resume", "context_tokens": 61_904 })), Some(61_904));
        assert_eq!(tokens(json!({ "cwd": "d:/projects/demo", "source": "startup", "context_tokens": 61_904 })), None);
    }

    #[test]
    fn dispatch_session_start_carries_its_model_where_given() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let model_of = |p: Value| match dispatch("SessionStart", &p, &cfg) {
            AdapterOutput::Set { input, .. } => input.model,
            _ => panic!("expected Set"),
        };
        assert_eq!(model_of(json!({ "cwd": "d:/projects/demo", "source": "startup", "model": "claude-fable-5-2" })).as_deref(), Some("claude-fable-5-2"));
        assert_eq!(model_of(json!({ "cwd": "d:/projects/demo", "source": "startup" })), None);
    }

    #[test]
    fn dispatch_user_prompt_submit_produces_set_with_transcript() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({
            "cwd": "d:/projects/demo",
            "session_id": "s",
            "prompt": "fix bug",
            "transcript_path": "/tmp/t.jsonl"
        });
        match dispatch("UserPromptSubmit", &p, &cfg) {
            AdapterOutput::Set { input, transcript_path, .. } => {
                assert_eq!(input.id, "demo");
                assert_eq!(input.status, Status::Working);
                assert_eq!(input.label.as_deref(), Some("fix bug"));
                assert_eq!(input.source.as_deref(), Some("claude"));
                assert_eq!(transcript_path.as_deref(), Some(Path::new("/tmp/t.jsonl")));
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn dispatch_slash_command_expansion_sets_working_no_dialog() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({
            "cwd": "d:/projects/demo",
            "session_id": "s",
            "expansion_type": "slash_command",
            "command_name": "commit",
            "command_args": "",
            "prompt": "/commit",
        });
        match dispatch("UserPromptExpansion", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                assert_eq!(input.id, "demo");
                assert_eq!(input.status, Status::Working);
                assert_eq!(input.label.as_deref(), Some("/commit"));
                // UserPromptSubmit owns the dialog entry; expansion adds none.
                assert!(input.dialog_entry.is_none());
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn dispatch_non_slash_expansion_is_ignored() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({
            "cwd": "d:/projects/demo",
            "expansion_type": "file_reference",
            "prompt": "@foo.rs",
        });
        assert!(matches!(
            dispatch("UserPromptExpansion", &p, &cfg),
            AdapterOutput::Ignore
        ));
    }

    #[test]
    fn dispatch_user_prompt_preserves_newlines_in_dialog_entry() {
        let cfg = cfg_with(Some("d:/projects"), &[]);
        let p = json!({
            "cwd": "d:/projects/demo",
            "session_id": "s",
            "prompt": "line one\n\nline two\nline three",
        });
        match dispatch("UserPromptSubmit", &p, &cfg) {
            AdapterOutput::Set { input, .. } => {
                // Label is collapsed for the one-line dashboard preview
                assert_eq!(input.label.as_deref(), Some("line one line two line three"));
                // Dialog entry keeps the raw prompt so the history view can format it
                let entry = input.dialog_entry.expect("dialog_entry present");
                assert_eq!(entry.role, DialogRole::User);
                assert_eq!(entry.text, "line one\n\nline two\nline three");
            }
            _ => panic!("expected Set"),
        }
    }
}
