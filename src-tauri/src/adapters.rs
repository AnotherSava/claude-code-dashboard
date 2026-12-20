//! Per-client event adapters.
//!
//! Each external agent (Claude Code today, other agents later) speaks its own
//! event vocabulary. An adapter converts one raw event payload into a uniform
//! [`AdapterOutput`] that `http_server` then applies to `AppState`.
//!
//! Adding a new client = new submodule + a match arm in [`dispatch`]. The HTTP
//! route never changes.

use std::path::PathBuf;

use crate::config::Config;
use crate::peer_message::AgentMessage;
use crate::state::{SetInput, SubagentPromptRequest};

pub mod claude;

// `Set` carries the whole `SetInput` and the others an id or two. One value is
// built per hook event and consumed by the handler that matched it, never
// stored or collected, so the size gap costs a stack copy and boxing `input`
// would cost an allocation per event for nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum AdapterOutput {
    /// Apply a state update. `transcript_path`, when present, is handed to
    /// the log-watcher registry by the HTTP layer after the state update.
    Set {
        input: SetInput,
        transcript_path: Option<PathBuf>,
        /// Human-readable explanation of *why* this status/label was chosen.
        /// The HTTP layer writes it to the `decision` log in `widget.jsonl` so
        /// "why is this row in state X?" is answerable without the transcript
        /// or the code — it carries the matched question-rule and a text
        /// snippet for the question path.
        reason: String,
        /// What this event means for the subagent permission prompts open on
        /// the row. A prompt that opens is applied instead of `input` as a
        /// main-agent status (see `AppState::open_subagent_prompt`); one that
        /// ends them all is applied after it.
        subagent: SubagentEffect,
        /// The envelope of a prompt another agent wrote, read off the raw
        /// prompt; `None` for one a person typed and for every other event. The
        /// HTTP layer settles it into `input.delegated_task` before applying,
        /// since that needs the session registry and the other rows, which an
        /// adapter has no access to.
        agent_message: Option<AgentMessage>,
    },
    /// A subagent ended (`SubagentStop`), so none of its permission prompts can
    /// still be on screen: settle every one it holds on row `id`.
    SubagentStopped { id: String, agent_id: String },
    /// The session switched model (`PostModelSwitch`): record it on row `id`
    /// without touching its status.
    ModelSwitched { id: String, model: String },
    /// A turn was interrupted (`Interrupt`): Esc or Ctrl+C, a denial ending the
    /// turn, a rewind, or another session or the system stopping it. `source`
    /// and `reason` are Claude Code's own words, carried for the decision log.
    Interrupted { id: String, source: String, reason: String },
    /// Remove a session.
    Clear { id: String },
    /// Mark a context boundary in the session's dialog (a history separator)
    /// without changing its status — e.g. on context compaction, the session
    /// continues but its prior dialog belongs to a different context window.
    Boundary { id: String },
    /// Adapter does not handle this event — drop silently. Useful for
    /// lifecycle events we subscribe to but don't need (future-proofing).
    Ignore,
}

/// What a [`AdapterOutput::Set`] event says about subagent permission prompts.
#[derive(Debug)]
pub enum SubagentEffect {
    /// Nothing: the event is the main agent's own.
    Untouched,
    /// A subagent's tool-permission dialog opened — a `PermissionRequest`
    /// carrying an `agent_id`. The row shows BLOCK over the main agent's state
    /// until the dialog settles.
    PromptOpened(SubagentPromptRequest),
    /// The main turn ended with no background work in flight (a `Stop` whose
    /// `background_tasks` is empty or absent), so none of *this session's*
    /// subagents can still be prompting and every prompt it raised is released.
    AllEnded,
}

/// Dispatch an incoming event to the correct adapter by client id.
pub fn dispatch(
    client: &str,
    event: &str,
    payload: &serde_json::Value,
    cfg: &Config,
) -> AdapterOutput {
    match client {
        "claude" => claude::dispatch(event, payload, cfg),
        _ => AdapterOutput::Ignore,
    }
}
