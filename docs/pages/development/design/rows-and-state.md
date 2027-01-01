---
layout: default
title: Rows and state
parent: Design notes
grand_parent: Development
nav_order: 1
---

A row is one Claude Code project on the widget, and these modules decide what it shows. They turn hook events and transcript lines into a status, a label and a dialog, and decide which of several sessions in one folder the row follows.

## `adapters/claude.rs`

A thin Python hook (`integrations/claude_hook.py`) forwards Claude Code's raw lifecycle payload to the HTTP API; all classification / chat-id derivation / transcript question-detection lives in `src-tauri/src/adapters/claude.rs`.
The `PreToolUse` hook is matcher-gated to `AskUserQuestion`/`ExitPlanMode` only — the JSONL transcript records those user-gating tool_use blocks while the dialog is on screen, but nothing in them says the call waits on the user, so `PreToolUse` is the only way to catch them on screen.

The same fact binds the watcher: `log_watcher::infer_state` reads an unanswered gating call (the list is `adapters::claude::USER_GATING_TOOLS`, shared) as no evidence of activity, since counting it as a tool call flips a question still on screen back to `Working` within a second of `PreToolUse`; only the answer's `tool_result` promotes the row.
(`PermissionRequest` and `Elicitation` mark `Blocked` for the other blocked-on-user cases — tool-permission dialogs and MCP input prompts; `ElicitationResult` is the authoritative unblock that resumes `Working` the moment the user answers the MCP prompt, rather than waiting for the watcher to infer the resume from the transcript; a `PermissionRequest` for `AskUserQuestion`/`ExitPlanMode` keeps the label that tool's `PreToolUse` already set.)

A `PermissionRequest` carrying an `agent_id` is a *subagent's* dialog and does not set the row's status: it opens a prompt that overlays BLOCK on the main agent's own state (`AgentSession::subagent_gate`, see `state.rs`) until `subagent_gate.rs` finds the gated call's result in that agent's own transcript, with `SubagentStop` — subscribed for this alone — as the backstop for an agent that ends without one; `Notification` of type `permission_prompt` is ignored, since it echoes a `PermissionRequest` that already named the tool and, carrying no `agent_id` even for a subagent's dialog, would relabel the row and could bring back a BLOCK the release had just cleared.

The adapter also handles `UserPromptExpansion` (the early signal a slash command fires before its `!` context-gathering, so a skill launch shows `Working` at once rather than waiting for the lagging `UserPromptSubmit`), `StopFailure` (an API-error turn fires no `Stop`, so this marks the row `Error` with the failure kind), and `PreCompact` (context compaction → a history separator via the new `AdapterOutput::Boundary`), `PostModelSwitch` (the session's new model recorded on the row with no status change, via `AdapterOutput::ModelSwitched`, so `terminals/tints.rs` follows a `/model` at once), and `Interrupt` (an interrupted turn, which fires no `Stop`, reverted through `AdapterOutput::Interrupted`; see `log_watcher.rs`).

A `Notification` moves the row only for the three usage-limit types (`quota_auto_resume_stale` → `Blocked`, `quota_auto_resume_fired` → `Working`, `quota_auto_resume_disabled` → `Error`); every other type, a later one included, is ignored, since a default of `Blocked` turned every sign-in (`auth_success`) into a row waiting on the user.

A `Stop` also names the session's `model` and `context_window.context_window_size` (2.1.345), kept on the row as `AgentSession::reported_window` with the model it was reported for, so `notifications::session_window` (stamped onto each displayed row as `AgentSession::context_window` by `commands::display_snapshot`, which is what the widget's token colour reads) prefers it over `config.context_window_tokens` while the row still runs that model; and a resumed `SessionStart` carries `context_tokens`, which fills `input_tokens` before the watcher has read a reply.

## `state.rs`

Sticky-label state machine + `mark_session_boundary` for mid-session boundary marking + the subagent-prompt overlay.
`AgentSession::subagent_gate` (`#[serde(skip)]`, in memory only, `None` whenever no subagent is waiting on a dialog) holds a `BaseState` — `status`/`label`/`waiting_backstop_armed`/`state_entered_at` as the main agent's own events last left them — and one `PendingPrompt` per subagent `PermissionRequest`, keyed by a request id the dashboard mints so a retry or two parallel gated calls from one agent never merge.
While it exists the row reads `Blocked` under the newest prompt's label, on a `blocked_since` clock that keeps the row's own when it was already blocked on the main agent.

Every main-agent writer of those four fields — `apply_set`, the watcher's promotion to `Working`, `revert_cancelled_turn` — runs through `state::with_base`, which writes the base in, runs the write, captures the result as the new base and re-shows the BLOCK, so task boundaries, `status_before_working`, the sticky label and the working-time bank all see the main agent's state and never the overlay.

`open_subagent_prompt` records the prompt under the same lock that changes the status (a row it has to create gets a `Done` base stamped now — the neutral sink, since all its existence proves is that some agent launched a subagent that asked for permission); `settle_subagent_prompts` (`SettleScope::Request`/`Agent`/`Session`) never goes through `apply_set` and, when the last prompt goes, writes the base back *verbatim*, clock included, so the working-time bank, `waiting_settle`'s shell-task window and the row's read/unread verdict all carry on as if the prompt had never opened.
`AgentSession::base_status` is the main agent's own status, which the sleep holds read; `settle_stale_waiting` needs no special case, since a gated `Waiting` reads `Blocked`.

## `http_server.rs`

The axum handler for every loopback route.

### Instruction-adherence canary

The instruction-adherence canary (`Config::instruction_canary_enabled`, off by default) is orchestrated here: on `SessionStart` it mints a per-session nonce via the managed `nonce_store::NonceStore` (fresh on `startup`/`clear`, but *reused* on `resume`/`compact` — those keep the model's prior context and its original marker instruction, so minting there would inject a second, conflicting marker the model won't adopt, leaving the row `Awaiting` and then `Missed` at its first completion turn;
`http_server::session_start_nonce`;
minted only by the session driving the row — the main, or any member while none is elected, which is the last-writer-wins state membership degrades to — through its `may_mint` argument (decided in the pure `http_server::set_effects`), so a second session started in a folder that has a main is handed the row's existing nonce and never replaces it, and a change of main calls `NonceStore::unconfirm` because the new main has not yet been seen to emit the marker) and returns the end-of-reply marker instruction in the `/api/event` response body (200 + `EventResponse.additional_context`) for the hook to inject as SessionStart `additionalContext`, on `Stop` it stamps the orthogonal `AgentSession.instruction_drift` flag via `state::set_drift` when `last_assistant_message` lacks the session's current marker (`adapters::claude::marker_for`) — but only once the marker has been observed at least once (`NonceStore`'s `seen` bit), so a lost `SessionStart` response that never delivered the instruction can't false-flag ("starts to skip" semantics), and only on a settled *completion* turn: the pure `http_server::drift_action` returns `Hold` (leave the flag untouched, re-judge next turn) rather than `Confirm` when the dropped-marker turn is a `Blocked` *handback* (read off that `Stop`'s own classified status rather than the row's, which reads `Blocked` while a subagent prompt overlays it), because a model mid-skill-workflow — canonically a `/commit` reflection ending on a question — legitimately drops the hidden marker there and resumes emitting it on the next normal turn, so confirming a handback drop would false-alarm (logged `deferred=true` on the `drift_check` line;
`state::drift_confirmed` reports the held value).

A genuine persistent drift still confirms the moment the agent produces a completion turn still missing the marker — at most one completion-turn later.
It then forgets the nonce only on a `/clear` `SessionEnd` (`reason == "clear"`, which wipes context; a plain exit/logout keeps it so a later `resume` reuses it);
the marker is stripped (`adapters::claude::strip_response_marker`, private to the adapter and reached through `final_reply` for a `Stop`'s `last_assistant_message` and through `stored_assistant_text` for `log_watcher`'s assistant-text capture, both gated on the feature toggle through `canary_template` and matching exactly `MARKER_HEX_LEN`=4 hex inside the hardcoded `adapters::claude::CANARY_MARKER` middot wrapper (`·{nonce}·` — no longer a config field;
the only canary setting is the on/off `instruction_canary_enabled`) so an incidental hex run of another length or delimiter survives) from classified + stored assistant text, and drift surfaces — status untouched — as the `SessionItem` agent-name color (`AgentSession.canary`: green `Alive` = set up + *confirmed* adhering, amber `Missed` = a completion turn ended without the marker before it was ever observed, so the instruction may not have arrived, red `Dead` = drifted, default for both `Off` = not set up and `Awaiting` = set up with no turn judged yet, which every session passes through after a start or a `/clear` and so draws no warning colour — stamped for local rows in `commands::resolved_snapshot` from the live `nonce_store` (nonce + its `Confirmation`, `Awaiting`/`Missed`/`Seen`, the miss recorded by `drift_action`'s `Missed` on a completion `Stop`) + `instruction_drift`;
`Alive` requires `seen` so green never over-claims) + a `SessionItem` ⚠ row badge + a `⚠` `terminal_title::build_title` suffix + a `notifications::drift_reconcile` Telegram ping (mirroring the context-usage alert overlay), logged `decision = "drift_check"`/`"drift_alert"`/`"drift_dismiss"`;
turning the feature off clears every drift flag via `state::clear_all_drift` in `config_watcher` so the badge + title drop with the ping.

### Ending a row, and which session may do it

On `Clear` it removes the row via the shared `commands::remove_session` → `AppState::take_session`, which atomically appends a boundary separator, persists, and drops the row, so the next `SessionStart` restores a dialog ending with the separator and the upcoming `UserPromptSubmit` lands after it — Claude `/clear` fires `SessionEnd`+`SessionStart` so the same cwd-derived chat_id is recreated with the prior dialog restored.
`remove_session` is shared with the liveness reaper, both reaching it through `commands::apply_departure`, so the SessionEnd path and the exited-without-SessionEnd path can't diverge.

Who may end or drive a row is `membership::Members`' answer (see `membership.rs`): a chat_id is cwd-derived, so **every** Claude Code instance in that directory addresses the same row, and a `--fork-session --resume` migration (a terminal session forked into a background/desktop one) leaves two resident, and so does any short-lived second `claude` started there — a probe, a headless check.
So every event's sender is admitted as a row *member* (`Members::admit`) and only the row's *main* changes what it shows.

An event from any other member is logged `decision = "member_event"`, with the `status` it would have set and `subagent_prompt_dropped` where it opened a subagent prompt, and answered 200 with nothing applied: no `apply_set`, no title target, no watcher, no subagent prompt, no clean claim, and on a `SessionStart` the row's existing nonce at most.
The row is chosen pid first: a process already a member of a row stays in it whatever its session's anchor says (`Members::row_of_pid`), so a `/clear` after a `cd` lands on the row the process was in, and the anchor is still written for the session's later events that carry no pid.

That read is a hint taken before the row lock, and two events from one process anchored to different rows can both miss: `Members::admit` refuses a pid already in another row, changing nothing, and `apply_event` retries the event under that row's lock (`apply_event_in`).
The anchor is written only once the event is placed, so a retried event never leaves its session anchored to the row it was first aimed at.

A prompt (`UserPromptSubmit`/`UserPromptExpansion`) from a non-main member is a `member_event` like any other of its events: the main changes only by founding and by the sole-member rule (see `membership.rs`), so a headless `claude -p` run from inside a session — `SessionStart`, a prompt, `Stop` and `SessionEnd` from a second process — leaves the row, its subagent gate and its canary as they were.
`classify` is logged only for an event that drives the row, with a `member` field naming its sender, and drift is judged only on the `Stop` of an elected main: with several members driving, the one that did not mint last drops a marker it was never given, which would read as drift once the other's `Stop` had confirmed the nonce.

Every decision the handler makes from an admission is a pure function it branches on — `set_effects` (teardown, apply, mint, drift), `clear_action` (what a `SessionEnd` does) and `pick_row` — so the rules are tested where the handler reads them.
The end signal is matched by `session_id` (`Members::depart`), never by the hook's `agent_pid` alone, which was tried and shipped and failed in production: the hook resolves that pid by walking its ancestors for a live `claude` image, so a session that is *shutting down* reports `null` — precisely when the match has to hold — and the unknown pid waved a real killed-sibling `SessionEnd` straight through.
The `session_id` is in the payload unconditionally and needs no live process to read.

The pid only chooses between two members carrying one id (a `--continue` started beside a still-running original), and where the end carries none the member that is not main goes, since removing the main wrongly settles a working row while removing the other leaves the real leaver to the reaper.
What the end does depends on the departure: a `/clear` from the session driving the row removes the row with `Membership::Keep`, so the member survives the gap for its `SessionStart` to find, and forgets the nonce;
a `/clear` from any other member is a `member_event`;
an ordinary end goes to `commands::apply_departure`, where the last member gone removes the row (`session_clear`), the session whose state the row shows (the main, or the last writer while there is none) gone with others present hands the row over (see `membership.rs`), and anyone else leaving logs `member_leave` and changes nothing shown;
an end from a session that is no member of a row that has members is refused, logged `decision = "end_unmatched"`;
and an end on a row with no known members (nothing since a restart that `session_restore` did not seed) is taken at its word, there being nobody it could be wrong about: a `/clear` removes the row and forgets the nonce, and any other end goes to `commands::apply_departure` as the row's last member leaving, so it stops what the session left running like every other end.

`/clear` fires `SessionEnd` under the *old* session_id and mints the new one on the following `SessionStart`.
Both are async hooks, two processes racing to this server, and the `SessionStart` sometimes arrives first: the member then rotates to the new session id, keeping the old one as `previous_session_id`, and a `SessionStart` with `source == "clear"` from a member that drives the row does the removal itself, logged `decision = "session_clear"`, so the late end, matching the previous id, is logged `decision = "clear_superseded"` and does nothing.
In the other order the end sets the member's `clearing` flag, which stops its `SessionStart` from tearing the row down a second time.

Every hook event runs off the async runtime (`spawn_blocking`, so hyper dropping the future at the hook's 2s client timeout cannot cancel an event mid-wait) under a per-row `commands::RowLocks` mutex, which the liveness reaper and `session_restore` also take: a row's state is spread over several independently locked stores, `Members` among them, and without it a `SessionStart` landing inside the `SessionEnd`'s 12MB `prompt_history.json` write would recreate the row halfway through its removal.
The lock makes each event's writes land as a unit and orders a reap against a join; it does not order the two events, which the rotation and the `clearing` flag do.

Deliberately *not* solved by splitting the row per instance: the user runs one session per folder, so two members lasting past `notifications.telegram.shared_row_alert_ms` are reported as a fault rather than served as a mode (see `notifications.rs`).
An `AdapterOutput::Boundary` arm (from `PreCompact`) appends the same separator without ending the session and clears the row's stale `input_tokens` (watcher-only, not rewritten until the next turn) so the context gauge/alert/terminal-title suffix drop on compact instead of freezing at the pre-compact value until the user's next prompt.
The `SessionStart` that follows a compaction (`source == "compact"`) settles `Done` in the adapter, and the pure `kept_through_compaction` puts a `Waiting` or `Blocked` row's own state back, read through any open subagent prompt by `AppState::base_state_of`; why a `Working` row still settles is under "Session starts" in [Classification](../classification#session-starts).

`SessionEnd` (clear) and `PreCompact` (compact) are the authoritative boundary signals — the prior defensive `transcript_path`-rotation check and the dormant `>50%`-token-drop inference (`state.rs is_new_session`, never fired since the hook path carries no `input_tokens`) were both removed in favor of them.

### CLEAN after a relayed pull

A third CLEAN source settles here, the one `Status::Idle`'s doc comment named for two days before anything implemented it: `POST /api/session-clean` (`post_session_clean` → `apply_session_clean`) records a `/pull` run's report that it left nothing worth coming back to as `AgentSession::clean_claim_at`, and the pure `http_server::pull_declared_clean` — sited beside `resume_is_clean` because it is the same shape, a `Done` the row's own history upgrades to `Idle` — weighs it at that turn's `Stop` against `AgentSession::relay_exchange_from`, which `apply_set` records as the status the row held when a relayed peer message began the exchange that turn belongs to: set means a peer asked, `Idle` means the session was already clean when it did.

The exchange is wider than a turn, because a relayed pull may stop to ask the user: a prompt from the user or a notification landing on a BLOCK row continues it, any other prompt and any DONE/ERROR/CLEAN settle end it, so a pull finished in the turn the user's answer began settles CLEAN, provided the skill posts its claim there, while a task the user starts on a finished row never does; `/pull` step 10 (the global skill) posts nothing in a turn that ends on a question to the user and posts at the end of the answer turn that finishes the pull with nothing left, so a run that follows it settles CLEAN there.

The three-way split is the design: the *skill* owns whether the run left anything (only it saw the conflicts and the leftovers), the *dashboard* owns whether a peer asked (only it writes the `peer_message::RELAY_PREAMBLE` the arriving prompt carries — a **fixed** const, not a per-message value, which is what lets `parse_relayed` anchor on it at the **start** of the envelope (directly after the `<cross-session-message from-name=…>` wrapper's opening tag where there is one, which `build_content` puts round every relay for the receiving terminal's fold and `parse_relayed` peels first) and keeps a sender quoting the marker in its own fenced text from promoting its message;
the fence nonce, the envelope's one minted value, is read off the prompt rather than matched, and the fence's END marker and the trailer's last line must close the envelope, so a person who pasted a delivered envelope and typed under it is not counted as a peer), and the *row* owns what it was before.

The claim is weighed at `Stop` rather than applied on arrival because `/pull` posts from inside the turn it reports on, so a status written at post time is overwritten by that same turn's `Stop` seconds later; and `apply_set` drops an unredeemed claim on **any** later prompt, which is the revocation rule falling out of the ordering with no timer.

That drop is keyed on `SetInput::turn_begun_by` being `Some` — an `Option<TurnOrigin>` (`Person`/`Peer`/`Agent`/`Notification`) meaning "this event is a prompt arriving and here is who sent it", `None` from every other event, the same `Some` that captures or ends `held_question` — rather than on the transition into `Working`, because a second prompt before any `Stop` is `Working`→`Working`: gating it on the transition (as `status_before_working` rightly is, since that answers where an Esc-cancel reverts to) left the first turn's claim redeemable by the next turn, caught by `a_new_turn_revokes_an_unredeemed_clean_claim`.

Stamping the row at the inbox write instead was measured and rejected: of 115 `peer_write`s, 16 produced no arriving prompt at all and 4 arrived together 3.8–8.1h late, so a stamp left for "the next turn" is collected by an unrelated one.
Only a settling `Done` is upgraded — `Blocked` and `Waiting` each say something is outstanding, which no claim about a pull speaks to.
A claim is refused outright where the row's main is another session (the pure `http_server::clean_claim_permitted` over `Members::main_session`, accepting where no main is elected), since a cwd-derived row can hold two resident instances after a `--fork-session --resume` and a sibling's clean pull would otherwise settle a row holding the other session's work, which CLEAN then hides.

`pull_declared_clean` answers a `Result<(), Option<CleanRefusal>>` rather than a bool so the log says *which* fact failed — `still_outstanding`/`not_relayed`/`not_clean_before`, with `Err(None)` the no-claim-outstanding silence every ordinary turn takes.
Logged `pull_claim` and `pull_clean`, whose outcomes are under [Decision log](../classification#decision-log).

### The agent roster

The same server also answers the read-only `GET /api/agents` — the roster an external agent reads to learn what is running *across* the user's machines, which Claude Code's own local-only session listing structurally cannot tell it.
It merges through the very same `commands::resolved_snapshot` (widened to `pub(crate)` for it) the frontend uses, so there is no second merge to drift, and pairs each remote row with its device's `last_seen` (`state::remote_last_seen`, metadata only; freshness lives on the device, not on the session row, so the roster needs a second accessor to reach it) to report a `last_seen_age_ms`.

That age is the point of the route: a peer's rows sit frozen at their last-pushed status for the 90–120s until the TTL reaper drops them, so a bare `idle` is otherwise indistinguishable from a dead machine's last words.
All the judgment is in the pure `http_server::agent_roster` (prefix-stripped by `origin`, never by splitting on `/`, since a device name may contain one; ages clamped at 0 against sender-clock skew; a remote row whose device was reaped between the two locks is dropped rather than reported ageless).

Two things it deliberately does **not** return, both settled and not to be re-added: a `deliverable`/`sendable` boolean (a green light computed from up-to-90s-old data over-claims — return facts, let the caller weigh the age) and user presence / idle-ms (a peer message starts a turn in the receiving agent whether or not a human is watching, so presence changes no decision).
It is not a message broker — no queue, no sending, no mutation, and so no `decision` log line, since every existing tag marks a state change the `investigate` skill replays.

The roster has a **second session source**: `session_registry::SessionRegistry::live_sessions` (Claude Code's own on-disk list of live local sessions), unioned in by `agent_roster` so a dashboard restart no longer empties the local view — the hook stream teaches it a session exists only when that session emits something, so the roster used to refill on activity rather than on a timer and an idle session stayed invisible for as long as it stayed idle (measured after one redeploy: 9 live sessions, 1 row; six minutes later, 2).
Registry sessions are **read-path only** *in the roster* — no `AppState` row, no emit, no persistence, so they reach neither notifications nor terminal titles nor prompt history.

`session_restore` is the one path that does promote them, and it is not a loosening of that rule but the reason it survives: it materializes a row only where the *terminal* also vouches for the session and supplies a real status, or where the session started while the dashboard was down and its missed `SessionStart` can be replayed, neither of which the registry's list says by itself — so "the roster shows it" and "the dashboard is tracking it" stay different claims, and the roster's own union still asserts nothing.

They surface in their own `registry_only` array rather than as a flag on `agents`: the registry's `status` does not map onto `Blocked`/`Waiting`/`Error`, so it is reported as a differently-named `activity` field (`Activity::{Idle,Busy,Unknown}`) that no caller can mistake for a `Status` — `idle` and `busy` verbatim, anything else `Unknown`, which includes the `waiting` (with a `waitingFor` reason such as `input needed`) that 2.1.283 writes for a session parked on an `AskUserQuestion` — and a hook-derived row wins every id collision.

The registry's name for that session moves with it: a local `agents` row carries `name` and `sessions` from the same registry join, summed per anchored row since a `cd`-ed session and a sibling at the root land on one row, and `name` is withheld wherever `sessions != 1`, on both arrays, because two sessions in one directory are two `SendMessage` addresses and naming the freshest would hand a caller one of them as if it were the only one.

The hook-row precedence is keyed on **`(device, project)`, not the bare id**: a peer's registry rows now ride the sync push (`SyncPush::registry_sessions`, `serde(default)` so an older peer parses and contributes nothing; stored on `RemoteDevice::registry_sessions`), and deduping on the project alone would delete a peer's row because *this* box happens to run the same project — verified live with three projects checked out on both machines.

Syncing them closed a gap that was the wrong way round: the union was originally read-path-*local*, so **discovery was narrower than delivery** — a live session on the other machine was absent from the roster while `POST /api/message` reached it perfectly well (it resolves the target in the *receiving* dashboard's registry), so an agent following the documented "check the roster first" concluded the target was gone.

The unreadable signal moved with it: `registry_only` is now an always-present `Vec` alongside a `registry_unreadable: Vec<String>` naming the devices that gave no answer, because the old `Option`'s `None` ("this device's registry was unreadable") could not survive an array spanning devices — one unreadable machine would have had to null the whole array and hide every other machine's rows.
A peer predating the field lands there too, which is the same fact for the receiver: no answer.
A remote registry row's `activity_age_ms` is **skew-free**, unlike `AgentRow::status_age_ms`: the sender ships the age it measured at push time and the receiver adds its own since-the-push elapsed, two durations summed, needing no clock agreement.

A `provenance` discriminator on one array was rejected — its only job would be to say which meaning `status`/`label` currently hold — as was making those two fields optional, which would break a caller that reads them per their documented guarantee.
The `Origin` guard is per-handler rather than a layer, so every route calls the shared `csrf_refusal`.

### Message relay entry and the local-target rule

The `POST /api/message` route is the sender-side entry for cross-machine messaging (see `peer_message.rs`): it may live on the unauthenticated loopback server because the *sender* is local, and it adds a second gate — a loopback `Host` (`host_is_loopback`, applied through the shared `csrf_refusal`) on top of the `Origin` check, which refuses any `Origin` header, `null` included, since a rebound page can send `null` on demand.
The `Origin` check alone already stops rebinding on a `POST`, because a browser attaches `Origin` to every same-origin `POST`; the `Host` gate is there so a route that starts a turn inside a live agent on another machine does not rest on that alone.

The roster takes it too, since a same-origin `GET` carries no `Origin` and the roster carries prompt text in its labels; the hook route does not, since the `TAURI_DASHBOARD_URL` host alias it supports is a real setup and the `Origin` check already covers its `POST`.
`POST /api/session/command` takes it as well, since it types into a person's terminal (see `session_command.rs`).

Refusals it makes with certainty about the *remote* side are only two — a device it holds no address for, and a live local target (refused with `SendMessage` named, since a relay would destroy the kernel-verified sender identity and the reply address that tool carries); every other question about the far machine, above all whether the project exists over there, is the receiving dashboard's to answer, because this side's roster is at best one push cycle old.

A local project with **nothing** running is the one case that decision leaves uncovered rather than settles — `SendMessage` can only address a session that exists — so `TargetResolution::Local` is split into `LocalLive` (refused exactly as before) and `LocalIdle`, which starts a session via `session_launcher::start_and_wait` and then **stands aside**: the receipt is still an `Outcome::Refused`, reason `local_target_started`, because nothing was relayed and nothing will be.
The dashboard supplies the capability Claude Code lacks (existence); Claude Code keeps the one it has (delivery under a verified identity).
Gated on `sync.accept_messages` like the hop is, since it is the same grant reached by a different door.

## `membership.rs`

`membership::Members` — which live Claude Code sessions belong to a row, and which one, the *main*, drives it.
A row that followed whichever process wrote last would be taken by a 13-second probe started in a working session's folder, and when the probe exited the reaper would judge the row by its dead pid and remove a row whose real session was still mid-turn.
A member is keyed by its owning pid where the hook resolved one (`MemberKey::Pid`), else by its session id (`MemberKey::Session`, upgraded to the pid when one arrives): the pid is what the reaper can judge and what survives a `/clear`, the session id is what an end signal carries.

The pure `RowMembers::admit` matches the sender by pid, then by session id; on a `SessionStart` only, a pid member carrying the same session id is rekeyed to the new pid, since `claude --continue` keeps the session id and can start again inside the reaper's ~6s window — but only where the old pid is no longer a live Claude Code process (`EventFacts::still_running`, the reaper's `liveness::is_live_claude` test, asked only on that branch and answering "running" when no snapshot can be taken), because a `claude -p --continue` run from inside the session, or a second terminal's `--continue`, shares the id while the original still runs and would otherwise be handed the main; anyone else joins.

The election follows from one session per folder being the user's norm and two lasting ones a fault: the first member of an empty set is main (`founding`); whenever exactly one member remains it is main, prompted or not (`succession` when the main left, `sole_member` when there was no main); and the main leaving with two or more still present leaves no main (`departed_no_successor`), in which state every member's events drive the row, last writer wins, until the set drops to one.

Nothing else moves the main, a prompt included: a headless `claude -p` run from inside a session fires `SessionStart`, a prompt, `Stop` and `SessionEnd` from a second process, so electing a prompt's sender would hand that probe the row and its exit would settle the real, still-working session `Done` — automated probes that each sent one prompt and died did so four times in two minutes on 2026-09-01.
A second session the user types into leaves the row following the first; the shared-row alert reports the overlap.
Nothing ranks candidates for succession, so a probe cannot be handed the row while the real session is still present.

On a row that has ever had a pid-keyed member, only pid-keyed members count toward that sole-member rule and toward sharing: a session-keyed member names no process, so nothing can see it leave without a `SessionEnd`, and counted it would hold the shared-row alert up for good or be handed the row when the real main exits.
A node-based install, whose hook resolves no pid for anyone, keeps the rule over its session-keyed members, and keeps the reaper's existing blind spot: one that exits silently stays, so a row it shares is settled rather than removed when its other member leaves.
The row is handed over when the session whose state it shows leaves — the main, or the last writer (`RowMembers::last_driver`) while there is no main — which `Left::hands_over` answers.

A hand-over goes through `AppState::hand_over`, which drops the subagent gate, banks the working time, clears the clean claim, the backstop flag, `input_tokens`, the relayed exchange (`relay_exchange_from`) and the held question (`held_question`), and settles `Done` behind an `Ended` separator: what the row showed was the departed session's, and a `Blocked` kept from a dead main would be a question nobody can answer.
Any change of main then calls `NonceStore::unconfirm`, since the new main has not been seen to emit the marker, and `commands::follow_main` moves the watcher to the new main's stored transcript with `Graft::Never`, or stops it.

A rotation (a known member under a new session id) keeps the old id as `previous_session_id`, which is how a `/clear`'s late `SessionEnd` is recognised as superseded, and the `clearing` flag an end-first `/clear` sets stops its `SessionStart` repeating the teardown.
`RowMembers::depart` matches on the session id, the pid only breaking a tie, `drop_dead` removes only the pids it is handed, and `seed` writes only into an empty set and makes main only a single record; several records leave the writer of the restored state unknown (`restored_writer_unknown`), so the first of them to leave hands the row over unless an event driving the row has named its writer since.

The store is separate from `AgentSession` because membership has to outlive the row through a `/clear`'s end-to-start gap and belongs on none of the sync wire, `prompt_history.json` or `/api/agents`; it is in memory only, seeded after a restart by `session_restore`, and anything that misses is founded again by the session's next event.
It also keeps each row's shared-since instant (`Members::shared_since`), set when the pid-keyed member count first reaches two and cleared when it drops below, beside the count it describes; `notifications::shared_reconcile` reads it.
Every write happens under the row's `commands::RowLocks` entry, which is what orders a reap against a join; the inner mutex is a leaf, never held across a call out.

Logged `member_join`/`member_rekey`/`main_change` through `log_admission`/`log_main_change` here, `member_event`/`end_unmatched` in `http_server` and `member_leave` in `commands::apply_departure`.

## `log_watcher.rs`

Transcript tailing + merge policy + watcher-driven Assistant dialog text upsert — the dialog text still comes from the watcher because Claude Code's `Stop` hook can fire before the final assistant turn is flushed to JSONL (about one turn in seven; in the rest the reply is written 40–70ms before it), so the write the `notify` watcher catches, whichever side of `Stop` it lands, is what fills it in.

A watcher's first read may graft the transcript's last Assistant reply onto the row, and `WatcherRegistry::start` says whether through a `Graft`: `IfFresh` grafts only where the row had no watcher, which is the hook path's ordinary case, and `Never`, which a change of main passes and which replacing a watcher on another path always uses, grafts nothing, since a row that had a watcher already holds its dialog and a row just handed over would gain another session's reply after its separator.
Model and token readings are taken either way.

The question-vs-done *verdict* no longer needs the transcript, though: `Stop` carries the final text as `last_assistant_message` ("avoids the need to read and parse the transcript file") and in-flight background work as `background_tasks` (an array, empty/absent when nothing is running), so the adapter's `classify_stop` settles the row authoritatively at `Stop` time — `Blocked "has a question"` (a hand-back), else `Waiting` (background work still running), else `Done` — and the old too-early-`Stop` correction machinery (a `flushed_turn_verdict` pass plus the `promote_done_to_blocked`/`demote_scanned_blocked_to_done` state corrections and the `status_from_transcript_scan` provenance flag) is gone.

`apply_watcher_update` is now purely a promote *to* `Working` (carry a paused row back when the transcript shows the main turn resumed — e.g. the user answered an `AskUserQuestion`); it never demotes, it runs through `state::with_base` (`log_watcher::apply_to_row`) so under a pending subagent prompt a promotion moves only the main agent's base and the row stays BLOCK, and `infer_state` skips `system` and sidechain entries when resolving state, so background-agent (sidechain) activity can't flip a `Waiting` row back to `Working`.

The `Waiting` state (the "main turn settled but background work — a `shell` task, a monitor, a subagent — is still running, or a wakeup is pending" case, rendered light-blue as WAIT) is entered by `classify_stop` from a non-empty `background_tasks` or `session_crons` (the session's pending `ScheduleWakeup`/`/loop`/`CronCreate` wakeups) and left when the next turn's `Stop` reports neither and settles `Done` — or, when a background *shell* task or monitor the user stopped leaves nothing to fire that next `Stop`, settled to `Done` by the `waiting_settle` backstop after `config.waiting_settle_ms` (WAITs with no shell or monitor task (subagent, Workflow, a wakeup, …) are excluded from that backstop — see `waiting_settle.rs`).

The `[Request interrupted by user]` marker an Esc-cancel writes is read as no activity, so the watcher never promotes the row on it.

The cancel itself is Claude Code's `Interrupt` hook (2.1.335; `AdapterOutput::Interrupted`, carrying its `source` — `user`, `session` or `system` — and its `reason` — `stop`, `permission_denied`, `rewind` or `other`), which fires no `Stop`: `http_server` calls `state::revert_cancelled_turn` so the row leaves `Working` — or the `Blocked` of an `AskUserQuestion`/plan/permission dialog the Esc dismissed, which a `Stop`'s `Blocked` can never be since no interrupt follows a settled turn before the next prompt — reverting to the status it held *before* the cancelled turn (`AgentSession::status_before_working`, captured by `apply_set` on each non-Working→Working transition) rather than a blanket settle — so an aborted reply to a pending question lands back on `Blocked` and the user's real answer stays an approval cycle instead of clobbering the task;
gated by the `detect_cancelled_turns` config flag, and only for the session driving the row.

It replaced the transcript-marker detection (`infer_state`'s `ended` flag), which itself had replaced the Windows-only `idle_probe.rs` terminal-screen scrape, a false-positive workaround that could revert a slow silent turn.
The hook does not fire while Claude Code is exiting, which `liveness_reaper` covers, or when Ctrl+Enter sends queued messages, whose prompt moves the row on; the next `UserPromptSubmit` re-classifies anything else.

## `subagent_gate.rs`

Releases a subagent's permission prompt.
The hook stream never says when a subagent's dialog closes, but Claude Code records it: the gated call's `tool_result` lands in the agent's own `agent-<agent_id>.jsonl` — under `<main transcript minus .jsonl>/subagents/`, a workflow's agents further down under `workflows/<run>/`, found by `find_agent_transcript` — for every outcome: approved and run, rejected, the 120s safety-check timeout, an abort.
A 2s tick re-reads that file whenever it has grown — the whole file rather than the new tail, so a fast approval's result written before the hook was applied still counts — off the async runtime and never under the sessions lock, and hands the complete lines to the pure `gate_verdict`.

`PermissionRequest` carries no `tool_use_id`, so the call is identified by name, input and arrival: a call is *eligible* when it has the tool's name, its message was first stamped no later than `requested_at + ISSUE_SKEW_MS`, and it has no result yet or one no older than `requested_at - HOOK_LATENCY_MS` (which keeps an identical call resolved in an earlier message from standing in);
an eligible call whose input equals the hook's `tool_input` is the gated one, the newest message's where several match (`matched_on = input`), and only with no exact match does recency pick, every eligible call in the newest message standing in (`name`) — input first because a fast approval's result lands before the tick looks, and the agent's *next* same-name call, stamped inside the skew window, would otherwise hold the BLOCK until it returned;
it settles only once every candidate has a result, erring toward holding because an early release hides a dialog still on screen.

Nothing is judged before `JUDGE_AFTER_MS`, so the sidechain's own flush has written the call first.
Three hook exits settle prompts without the tick, each at a moment the subagent can no longer be prompting: its `SubagentStop` (every prompt from that `agent_id`), a main `Stop` whose `background_tasks` is empty or absent (every prompt *that session* raised — `SubagentPromptRequest::session_id`, since a second instance sharing the row after a `--fork-session --resume` keeps its own open dialogs — applied after that `Stop`'s own `apply_set` so the release reveals the state it set), and removal of the row, which drops the gate with it.

A hand-over settles them too, logged `via = handed_over`, since the session whose state the row showed has left: `AppState::hand_over` drops the gate with the departed session's state.

**No timer releases a prompt**; a call the tick cannot find is logged `subagent_prompt_unmatched` once per request and the prompt stays open.
Stated residuals: an approved long-running call holds BLOCK until its result is written, which `latency_ms` on the settled line measures; a restart loses the in-memory gate, leaving the restored BLOCK until the main agent's next event; a subagent's `Notification`, `Elicitation`/`ElicitationResult` and `PreCompact` carry no `agent_id` and still land on the main row; and a real subagent's `PermissionRequest` has not yet been seen through this path, so `agent_id` on a live payload and how often `matched_on` reads `input` are still to be read off the first real prompt.

`SubagentStop` does fire for Workflow agents: the untagged `subagent stop received` debug line, written for every one that arrives, logged 11 from one workflow's agents on 2026-09-25.

## `waiting_settle.rs`

The backstop that settles a local `Waiting` row to `Done` once it has sat unchanged for `config.waiting_settle_ms` (default 10 min; `None`/`0` disables).
`Waiting` is normally left when the background work finishes and the follow-up turn's `Stop` settles the row, but a background *shell* task the user **kills** — canonically a dev server closed via the Claude UI (down-arrow → x) — ends silently: it fires no hook and writes nothing to the transcript, so no next-`Stop` ever comes and the row would otherwise sit in `Waiting` until the user's next prompt.

Only WAITs the adapter flagged `waiting_backstop_armed` are covered — `classify_stop` arms it only when a silently-killable `shell` task or `monitor` is in flight (`SILENTLY_ENDING_TASKS`; a Monitor was reported as `shell` until Claude Code 2.1.329); a WAIT held only by other work (subagent, Workflow, a pending wakeup, any other Claude-managed kind) is excluded outright — each resolves with a turn of its own, so time-settling a live one would falsely mark it `Done`.
(The classify reason tallies the tasks by `type`, so an unrecognized kind is named in the log rather than hidden.)

For an armed WAIT it's pure time-in-state via `state_entered_at`, which any real status change resets, so a legitimate finite shell task (tests/CI/builds) self-resolves well within the window (a ~9-min ceiling measured across the transcript history) and is promoted off `Waiting` long before it; only a stuck killed-shell WAIT ages past it.
Guarded by the row's `updated` (via `state::settle_stale_waiting`) to abort the settle-vs-event race; local rows only (remote WAITs settle on their origin device); a rare false settle self-corrects Done→Working→Done on the task's completion turn.

## `prompt_origin.rs`

What a row shows for a task another agent began.
Claude Code delivers another agent's message as an ordinary `UserPromptSubmit`, so the row's prompt is the whole envelope — Claude Code's own `<cross-session-message from="uds:…" from-name="…">` around a local `SendMessage`, or this dashboard's relay envelope — and shown raw, the task line, the terminal's context line and the Telegram ping open on 120 characters of routing.

`peer_message::parse_agent_message` identifies three forms, one parser per transport (`parse_service` reading the envelope a registered local service's message arrives in, see `local_services.rs`), each anchored at the start of the prompt: `parse_local` also requires the closing tag to end it and `parse_relayed` (after peeling the `<cross-session-message from-name=…>` wrapper every relay carries, a wrapper with no `from` attribute so `parse_local` never takes it) the fence's END marker and the trailer's last line (an envelope from before the fence must have its sender line), so a pasted envelope with a question typed after it stays a person's prompt;
the CLEAN rule reads the same `parse_relayed` answer, as the turn's `TurnOrigin::Peer`.

The row shows the **sender's own task** instead — what its user asked it to do — with no marker and no sender name.

`for_arrival` runs in `http_server` when the prompt arrives, before it is applied: a local sender is found through `SessionRegistry::sender_of` (the envelope's inbox verbatim against `messagingSocketPath`, and `from-name` only for an envelope naming no inbox — an inbox nobody publishes is a sender that has gone, and on macOS a name is a project basename later sessions take again — over live records of every `kind`, since a background session sends messages too) and placed on its anchored row, and a relay supplies its `from_task`, the envelope header's `header_safe` copy, judged by `peer_message::header_task_names_a_message`, which still finds a relay envelope there because `RELAY_PREAMBLE` carries no quote and no reserved phrase.

A resolved task is cut to the same 200-character excerpt a message line is.
A sender whose own task was itself a message is followed to the person behind it through the `delegated_task` its row settled when that message arrived; one whose own arrival settled nothing ends the chain (`sender_task_unresolved`) rather than having its kept envelope looked up now, since that envelope may be days old and its pid-derived macOS inbox or its name may by then belong to another session.

The result is stored and never recomputed, so the sender moving on does not rewrite it: `AgentSession::delegated_task` for a resolved task, and `AgentSession::message_line` for the fallback — the arriving message's first line, envelope stripped, `clean_prompt`ed and cut to 200 characters — wherever the sender's task cannot be had.
Two fields because they are two facts: a line another agent wrote must never be read back as a task, by the next arrival's chain (`prompt_origin::sender_task`) or by the relay (`http_server::sender_task`), which both read `AgentSession::person_task`, a method that never returns a `message_line`.

Both move in lockstep with `original_prompt` through `label_policy::select`, `original_prompt` keeping the envelope for the history window, and both persist in `prompt_history.json` and ride the sync wire as `serde(default)` fields so an older file or peer parses.
Every display reads `AgentSession::primary_text` — the widget's task line through `row_line`, the Telegram ping and the `/api/agents` roster's `label` — except a terminal's context line, which reads `shown_task` alone since the title's glyph already says the row is asking, and the row's hover tooltip reads `AgentSession::task_lines`, stamped beside `row_line` in `commands::display_snapshot`, rather than the dialog, whose entry for an agent-begun task is the envelope.

`prompt_origin::shown` unwraps any envelope still reaching a display — a `label` an agent message set, a dialog entry in `row_line` or `task_lines`, a prompt persisted before the two fields existed — to an excerpt of its message.
Logged `prompt_origin`, after the event is applied, since only then is it known whether the row adopted the text.

## `prompt_history.rs`

Disk persistence for per-session dialog + original_prompt + task_started_at, plus the `delegated_task`/`message_line` pair `prompt_origin` settles for a task another agent began, each `serde(default)` on `PersistedSession` so a file written before them loads and a restored row keeps the text it showed rather than reverting to the envelope — loads/saves `prompt_history.json` in app data dir.
Session boundaries are marked as a `DialogRole::Separator` (rendered as an `<hr>` in the history window) on the authoritative signals in the `http_server.rs` section, not inferred here.

## `chat_id_registry.rs`

Persisted `session_id → chat_id` lock in `session_chat_ids.json`; `http_server` calls `resolve` after `dispatch` to override the cwd-derived id so a mid-session `cd` into a subdirectory doesn't fragment one conversation across rows, and `forget` on `SessionEnd` — the cwd-derived id is only the first-seen anchor, which also lets `/clear`'s new session_id re-derive the same name.
Where the event's pid is already a member of a row, `http_server` uses that row and calls `resolve` only to anchor a new session_id to it.
Which session drives a row is `membership::Members`' question, not this store's.

## `custom_names.rs`

`CustomNamesStore` — user-assigned per-`chat_id` display names persisted to `custom_names.json`, resolved onto `AgentSession.display_name` via the shared `CustomNamesStore::apply` — at emit time by `commands::resolved_snapshot` and on the notification path, so a renamed agent reads the same in the dashboard and in Telegram (`AgentSession::display_label` is the name-or-chat_id fallback the notification text builders use); `set_chat_name` command backs the double-click-to-rename in `SessionItem.svelte`.
Lives in its own file rather than `config.json` so it survives the deploy step that overwrites config.json.

## `project_rename.rs`

Keeping a project's dashboard data when its folder is renamed or moved.
A row id is derived from the folder, so a rename otherwise strands the history under an id nothing writes again, leaves a resumed session's `ChatIdRegistry` anchor landing on the old row while new sessions derive the new one, and orphans the custom name.
`POST /api/project/rename` (`{old_path, new_path}`, loopback `Host` gate, printed by the global `move-project` skill) runs `rename_project` after the folder has moved.
The pure `plan_moves` lists every directory the move relocates — the folder plus each known subfolder (Claude Code's `~/.claude.json` index via `session_launcher::indexed_dirs`), since under a `projects_root` a subfolder's id contains its parent's name — with the ids each derives before and after.

For every id that changes it re-keys `PromptHistoryStore::rename`, `ChatIdRegistry::retarget` and `CustomNamesStore::rename` under those rows' `RowLocks`, each reporting a shared `KeyMove` (`Moved`/`Absent`/`Conflict`, never overwriting).
The moves run in `order_moves`' order, deepest directory first, because under a `projects_root` a parent's new id can be a subfolder's old one (`bga` → `bga-assistant` beside `bga/assistant`); a move landing on an id a later move still carries away is refused as `Tangled`, and the history-conflict check simulates that same order.

A row still present under a moving id is removed through `commands::remove_session` (logged `rename_cleared_row`) when Claude Code's live-session list, freshly read, does not name it and none of the row's pid-keyed members (`Members::pids`) is still a Claude Code image, because Claude Code often sends no `SessionEnd` on exit and the reaper is seconds behind, or never acts on a member whose pid it never learned; removing it saves its dialog under the old id, which the move then carries.

It refuses, changing nothing, where the folder has not moved (`check_moved`: `new_path` not a directory or `old_path` still there, except a case-only rename, which a case-insensitive file system still resolves and which is recognised by both paths canonicalizing to one directory whose on-disk name is the new spelling), where `~/.claude.json` cannot be read (both the subfolder search and the next check depend on it), where a running session holds an id it would move or the live-session list is unreadable while a row is present, where both ids already hold history, and where another existing folder derives an id it would move (any same-named folder with `projects_root` unset).

Each rename is appended to `RenameLog` (`project_renames.json`, ordered, `at` strictly increasing per sender, never folded) and rides `SyncPush::renames` (`serde(default)`, a field rather than a route so an older peer ignores it) for 30 days; the receiver's `post_sync` runs `RemoteHistoryStore::apply_renames` before reading dialogs to seed `ingest`, applying each rename once in `at` order against a per-device `renames_applied` mark, so a swap replays correctly and an id that comes back into use is never carried off again, keeping both dialogs on a collision, and moves its own `CustomNamesStore` name for the namespaced row alongside.
Logged `decision = "project_rename"` under each new id with `from`; earlier decision lines stay under the old id and `investigate` does not follow them.

## `worktrees.rs`

Git worktrees read from the `.git` entries on disk, with no git process: `repository_of` (the nearest `.git` above a directory, a dir for a main checkout or a file followed through `gitdir:` and `commondir` to the main checkout, which `session_launcher::trust_scope` keys trust on), `worktrees_of` (a main checkout's existing worktrees, for `session_launcher::known_dirs`, the one enumeration of folders that may derive an id, which `candidates_in` and `project_rename` through `indexed_dirs` both read), and `worker_of`, the row a worktree's session works for, the id its main checkout derives where that differs from the row's own;
`http_server` stamps it on `AgentSession::worker_of` on every event that drives the row, `session_restore` right after `restore_row`, so a restored worktree row is drawn under its parent at once, and `sync::ingest` namespaces it like the row's id.

`commands::stamp_workers`, run on the display snapshot after `sort_rows`, moves each worker whose parent row is present directly beneath it, marks it `AgentSession::nested` (the widget's indent; `SessionList` keeps a hidden-CLEAN parent visible while it has workers) and stamps the parent's `AgentSession::workers_waiting`, the count of its workers in the most urgent of `Blocked` then `Error`, which `terminal_title::title_suffix` writes as `[✋2]` before `[N%]` with the parent's own glyph unchanged; a controlled worker (`AgentSession::controlled`) is left out of the count, since the agent running it answers its turns.

## `json_store.rs`

Loading and saving the JSON files the stores keep in the app data directory, one copy every store writes through: `load` reads a missing, unreadable or unparseable file as the empty value with a warning, since a store that refused to start would take the dashboard down, `save`/`save_compact` write through a sibling temp file renamed over the target so a crash mid-write cannot leave a torn file that would load back empty, and `load_per_device`/`device_path` are the per-device directory layout the `remote_history`/`remote_usage`/`remote_tokens` stores share, a device name outside `[A-Za-z0-9._-]` mapped to `_` so each file repeats its device inside.

`config.json` is the one file written elsewhere, `Config::save_to_disk`, because its callers need the write's error and `config_watcher` watches it.
