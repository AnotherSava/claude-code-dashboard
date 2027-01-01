---
name: investigate
description: Explain why a tracked dashboard agent/session is in its current state (WORK/WAIT/BLOCK/DONE/ERROR/IDLE) using the backend's permanent decision log — no transcript or source reading needed. TRIGGER when the user asks "why is <agent> in WAIT/WORK/BLOCK/...", "why does <agent> show <state>", "investigate <agent>", or wants the reason behind a session's status. Takes an agent name as input, or lists the current sessions to choose from when none is given.
---

# Investigate agent state

Explains why a tracked agent sits in its current dashboard state, using only the
permanent **decision log** the backend writes to `widget.jsonl`. Every
classification and state correction is logged there with a `decision` field and
a human `reason` — including the matched question-rule and a text snippet for
the question path — so an investigation never needs to open the agent's
transcript or read the Rust code.

## Data source

App data dir (`investigate.py` resolves this automatically):
- Windows: `%APPDATA%\com.anothersava.claude-code-dashboard`
- macOS: `~/Library/Application Support/com.anothersava.claude-code-dashboard`

Files read: `widget.jsonl` (the decision log) and `custom_names.json` (chat_id →
display name). The log is append-only and forward-looking — it explains state
changes that happened *after* the build that introduced decision logging, so a
just-deployed dashboard has a sparse log until events flow.

## What the chips mean

The chips this script prints are the dashboard's own. Two of them carry
meanings worth having in hand before reading a trail:

- **DONE** — a turn ended here. It covers every finished session, and it is
  also where every *absence* of evidence lands: a stale WORK glyph restored
  from a tab after a restart, an Esc-cancelled first turn, a WAIT the backstop
  timed out, a row created because a subagent asked for permission. So DONE
  answers "the agent finished" and "nothing here says otherwise" alike, and a
  DONE nobody expected is usually one of those landings rather than a `Stop`.
- **IDLE** — CLEAN: a confirmed claim that there is nothing left in the session
  to come back to. Five things set it. Two are a `SessionStart`: a `source` of
  `clear` or `startup`, and a `resume` whose restored dialog ends at a `/clear`
  boundary. The third is a `Stop` on a turn a peer started to ask this session to
  pull, where the pull reported leaving nothing and the row was clean before the
  request — see `pull_claim` / `pull_clean` below. The fourth is `restore_row`
  after a restart, reading back a `⚫` tab whose session the registry reports
  idle, or busy with no prompt in its transcript since it went busy (a `!` shell
  command such as `!deploy`, which restarts the dashboard while it runs). The fifth is also `restore_row`: a session that started while the
  dashboard was down has its `SessionStart` replayed, which reads no title and
  sets IDLE where the registry reports the session idle and it is fresh (no
  dialog kept for its row) or its dialog ends at a `/clear`. No degrade path
  may set it, so
  IDLE never means "we don't know".
  A CLEAN row also drops off the widget once it has sat there for
  `clean_hide_after_ms`, so an agent listed here as IDLE may not be on screen,
  and once it has been clean for `idle_close_ms` its session is closed, with its tab where one on this machine shows it,
  logged `decision = "idle_close"`, after which the row ends like any exit.

Whether the user has *read* a finished session is a separate flag on the row,
not part of its status: both halves show DONE, in a brighter and a dimmer
shade. The dashboard logs `attention_seen` each time it observes a session
being looked at, with a `source` naming how.

## Decision vocabulary

Each decision line carries `"decision":"<code>"`, the resolved agent (`chat_id`
or `id`), and a `reason`:

- `classify` — a hook event set the row's status (fields: `event`, `status`,
  `label`, `reason`, `agent_id`, `member`). Logged only for events from the
  session that drives the row; another session's events are `member_event`. For a `Stop` the reason spells out the question
  verdict: `turn ended on a question [<rule>]: "<snippet>"` or `… is not a question: "<snippet>"`;
  a `Stop` with background work still running lands on WAIT. `agent_id` names
  the subagent on a `PermissionRequest` (and `PreToolUse`) a subagent raised, and
  is `None` on the main agent's. It proves nothing on other events: a subagent's
  `Notification`, `Elicitation`/`ElicitationResult` and `PreCompact` carry no
  `agent_id` either, so they read exactly like the main agent's own. A
  `SessionStart` is classified from its `source` alone, so the `resume` case
  logs `Done` even where the row lands on IDLE: whether the resumed dialog ends
  at a `/clear` is read from the persisted history afterwards, and only the
  `apply_set` line that follows carries the status the row actually took.
- `resume_working` — the transcript watcher saw new activity (a tool call or
  user turn) after a pause and promoted the row back to Working. This is the
  path that clears a stale BLOCK once the user answers an `AskUserQuestion`.
- `revert_cancelled` — an Esc-cancelled turn (no lifecycle hook) reverted to its
  pre-prompt status (`status` field = where it landed).
- `apply_set` — the state-machine transition (`prior_status` → `new_status`,
  `task_boundary`, `continuation_suppressed`).
- `gated: true` on `apply_set`, `resume_working` or `revert_cancelled` — a
  subagent's permission prompt was open on the row. The statuses on the line
  are the main agent's own, underneath; the row itself kept showing BLOCK.
- `subagent_prompt_open` — a subagent's `PermissionRequest` put the row on
  BLOCK over the main agent's state (`request`, `agent_id`, `agent_type`,
  `tool`, `pending`, `base_status`).
- `subagent_prompt_settled` — one or more of those prompts closed. `via` is
  `tool_result` (the agent's transcript recorded the call's result; also
  carries `is_error`, `matched_on`), `subagent_stop`, `stop_no_background` or
  `handed_over` (the session whose state the row showed left, taking its
  prompts with it).
  `status` is what the row shows afterwards; `released: false` means other
  prompts still hold the BLOCK.
- `subagent_prompt_unmatched` — diagnosis only, once per prompt: the gate could
  not find the gated call (`outcome`: `no_transcript_path` / `no_transcript` /
  `no_tool_use`). The prompt stays open and the status does not move. Only
  `no_transcript_path` is final; after the other two the tick keeps looking and
  can still settle the prompt `via=tool_result`.
- `pull_claim` — a `/pull` run reported leaving nothing worth coming back to.
  `outcome` is `recorded`, `no_row` (no row here for that session), or
  `not_owner` (another session in the same directory drives the row, so this
  one may not speak for it). Moves nothing on its own; a `recorded` claim is
  what the turn's `Stop` then weighs.
- `pull_clean` — the `Stop` that weighed such a claim. With no `outcome` it
  settled the row CLEAN instead of DONE. With one it refused, and the `outcome`
  names which of the three facts failed:
  - `still_outstanding` — the turn settled BLOCK or WAIT, so something is open.
    The canonical case is a `/pull` nested inside `/commit`, where the commit
    plan's own approval question lands in the same turn.
  - `not_relayed` — no relayed exchange was under way: a person or another
    agent began it, an earlier turn of the exchange already settled, or a
    restart dropped it. A person's answer to the relayed pull's own question
    does not end it.
  - `not_clean_before` — the session had work parked in it when the request
    arrived.
  A `recorded` `pull_claim` with no `pull_clean` at all means a later prompt
  revoked the claim before any `Stop` came.
- `question_held` — a `Stop` that would have settled DONE or WAIT was kept
  BLOCK under `label`, because the turn it ended was begun by a prompt Claude
  Code submitted on its own account (a background-task notification, a
  subagent hand-back, a cross-session notice) or by another agent's message
  (relayed or `SendMessage`; a `prompt_origin` line marks its arrival) while
  the row was blocked on a question nobody had answered. The `classify` line
  just before it carries the turn's own verdict. The script does not attribute a status to this line, so
  for a held row "Set by" names the older `classify` BLOCK from before the
  holding turn; look for `question_held` in the recent decisions.
- `compact_kept` — a compaction's `SessionStart` left a WAIT or BLOCK row as it
  was (`kept`, `label`), since a compaction ends neither background work nor an
  unanswered question. The `classify` DONE just before it did not take effect.
  Logs from builds without this line show such a row going to DONE instead.
- `session_clear` / `compact_boundary` — session removed / context-compaction
  separator inserted. A `/clear` whose `SessionStart` arrived before its
  `SessionEnd` logs `session_clear` from the start; its late end then logs
  `clear_superseded` and does nothing.
- Row membership. Every Claude Code process in one folder addresses the same
  row; the row keeps them as *members* and follows one, its *main*:
  - `member_join` — a session joined the row (`member` is `pid:N` or
    `session:ID`, `main` whether it drives the row).
  - `member_rekey` — a known member is now keyed differently: its pid arrived,
    or a `--continue` resumed its session in a new process.
  - `main_change` — the row follows another session (`from`, `to`, `via`):
    `founding` (first session seen), `succession` (the main left and one
    session remains), `sole_member` (no main, and one session a process backs
    is left or has just joined),
    `departed_no_successor` (the main left and several remain; each drives the
    row until only one is left). A prompt never moves the main, so a second
    session typed into stays a `member_event` source. Only sessions with a known
    pid count toward succession on a row that has ever had one.
  - `member_event` — an event from a session that does not drive the row,
    recorded and not applied (`status` is what it would have set). A run of
    these next to a live main is a second `claude` in the folder, not a stuck row.
  - `member_leave` — a member left (`via` `session_end` or `reaped`,
    `was_main`, `drove_last`, `remaining`). With `prior_status` present, the row
    was handed over: it settled DONE behind an `Ended` separator, because what it
    showed was the departed session's (the main's, or the last writer's while
    there was no main), and `prior_status` is what it showed. Without it the
    leave changed nothing the row shows.
  - `end_unmatched` — a `SessionEnd` from a session that is not a member of a
    row that has members; refused.
  - `shared_row_alert` / `shared_row_dismiss` — the row has had two or more
    members for longer than `notifications.telegram.shared_row_alert_ms`, so a
    Telegram message asked the user to close one (`shared_since` is when the
    second joined); dismissed once the row is back to one member, goes away, or
    the alert is turned off. Moves no status.
- `settle_waiting` — the backstop settled a WAIT held by a background shell
  task to Done once it sat unchanged past the window (`waited_ms`,
  `window_ms`): a task the user killed ends silently, so no later `Stop` comes.
- `restore_row` — after a dashboard restart, a live session with no row got one
  back, its `status` read from the tab title the dashboard last wrote, or, for
  a session that started while the dashboard was down (the `reason` says so),
  replayed from its missed `SessionStart`: WORK where the registry reports it
  busy, IDLE where it is idle and fresh or its dialog ends at a `/clear`, else
  DONE. For a title readback, a WORK
  or WAIT glyph is only as fresh as the downtime, so it is kept only where the
  session registry independently reports a turn running and degrades to DONE
  otherwise. A CLEAN tab comes back IDLE, so `idle_close` can still close it,
  but only where the registry reports the session idle, or busy with no prompt
  since it went busy (a running `!` command, whose restored clock dates from the
  session's last transcript entry before the command, which for a session
  resumed CLEAN can be days old); otherwise it too degrades to DONE.
- `idle_close` — a local row sat CLEAN past `idle_close_ms`. `outcome=closed`
  means the dashboard itself closed the session (`key`, `idle_ms`,
  `window_ms`): its terminal tab here with it, except for a `tmux|` key, a
  WSL tmux session no terminal here shows, whose Mac `⇄` tab, if one is
  attached, `attach.sh` closes there; the row then ends through the `session_clear` or
  `reap_exited` that follows, so a trail ending that way was not the user
  quitting. Every other outcome closed nothing and is logged once per row:
  `close_failed` (the terminal refused, with its `error`, such as a tab whose
  pane no longer runs the agent, or in agwinterm a session on screen in its
  front window or with a draft in its composer, or for a `tmux|` key a
  terminal here having attached since, the title leaving CLEAN, more than one
  pane in the session, the session still there after `/exit`, or `wsl.exe` not
  answering; the close is retried every
  tick, so a later `closed` can follow), `no_session` (no tab's title names the row),
  `tab_not_idle` (the tab shows another status, so it is not following the
  row), `same_label` (another row carries the same label) or `shared_title`
  (more than one tab's title names the row).
- `session_control` — another agent's hold on the row, through
  `POST /api/session/control`. While a hold lasts, the widget pill reads HERD
  and the tab shows 🐑 in place of the status this trail reconstructs, and no
  per-state notification fires; the status underneath keeps moving.
  `outcome` `controlled` set a hold and `renewed` refreshed one; `released`,
  `row_removed` (a `/clear` in this session, or its last session leaving),
  `controller_gone` and `expired` each ended one; `not_controlled` and
  `refused` changed nothing. The trail cannot say whether a hold is in force
  now: the line that set it may be older than the trail, and a hold kept
  across a dashboard restart writes no line. `GET /api/session/control` lists
  the holds in force. Moves no status.
- `reap_exited` — the liveness reaper removed the row because its last Claude
  process exited without a `SessionEnd` (e.g. you typed `exit` / closed the
  terminal, or an `idle_close` just closed it). Carries the dead `pids` and the `prior_status` the row last held.
  A dead member that was not the last logs only `member_leave` with
  `via=reaped`.
  This is a terminal decision: if it's the newest line, the row is gone on
  purpose, not stuck.
- `session_leftovers` — the row's last session left, and the dashboard stopped
  what it had left running: whatever listened on the dev-server ports recorded
  for the row, and the agent's descendants as the reaper last saw them. Each
  stopped server's tailnet front is removed afterwards when the dev-server
  check forgets it, logged on its own `dev_server` `stopped` line
  (`unpublished` or `front_error`). That line carries no chat_id, so it is not
  in the row's trail: grep `widget.jsonl` for `"decision":"dev_server"` and
  match it to the row by its `port`. It usually follows within a second, or
  up to 15s later for a server still shutting down.
  `outcome` is `stopped`, `stop_failed` (with `failed`, the refused kills whose
  process was still running afterwards or could not be checked), `none_left`
  (nothing was still running), `unreadable` (the process table could not be read)
  or `kept`, which has two forms: with `ports`, the dev servers the project's
  `.claude/dashboard.json` keeps running (`dev_servers.action` = `keep`),
  logged before any stop line, which is absent when nothing else was left; with
  `pid`/`image`/`rule`, a leftover process a `keep` rule leaves running. It
  comes from the same departure as a `session_clear` or `reap_exited`, written
  from a thread of its own, so it can land on either side of that line; with
  `reap_exited_sessions` off the row stays and it follows the `member_leave`.
  No line at all where nothing was recorded for the row or
  `stop_session_processes` is off. Moves no status.

Historical, only in logs written by older builds: `enter_waiting` (WAIT now
comes from `classify` of a `Stop`), and `correct_to_blocked` /
`correct_to_done` (the watcher's re-judging of a too-early `Stop`, removed
once `Stop` carried its final message), and `clear_ignored` (an end signal
refused because another session had written the row last, before rows kept
members; `end_unmatched` and `member_leave` replaced it). The log is append-only, so it also
holds lines from builds where `Idle` was the catch-all for anything
unestablished: an old IDLE in a trail is not the CLEAN claim above, and only
lines after the deploy that changed it can be read that way.

## Workflow

### 1. Pick the agent

- If the user named an agent, pass it straight to the script.
- If they didn't, run the script with no name to list current sessions, then use
  `AskUserQuestion` to let them choose (unless the context makes the target
  obvious).

The script matches the name against chat_ids, custom display names, and unique
substrings, so "travel", "travel-map", or a renamed "ai-dashboard" all resolve. A live
row is preferred over one whose session has ended; when that passes over a closed
row, the first line of the output names it.

### 2. Read the decision trail

```bash
python3 .claude/skills/investigate/investigate.py            # list agents
python3 .claude/skills/investigate/investigate.py travel-map  # explain one
```

Run it from the repo root. The explain output gives the current state, the
decision that set it (with its reason), and the recent decision timeline, where
a line carrying no `reason`, such as `idle_close`'s `close_failed`, shows its
`outcome` and `error` instead.

### 3. Answer

Translate the trail into a plain-language answer:

- **Why it's in this state**: quote the `reason` of the setting decision. For a
  BLOCK, that's almost always a `classify` with a question rule (the agent ended
  its turn asking something) or a tool gate (`AskUserQuestion` / permission
  dialog), a `subagent_prompt_open` (a subagent's permission dialog), or a
  `revert_cancelled` landing back on `Blocked`. A WAIT is a `classify` of a
  `Stop` whose background work was still running after the turn settled.
- **Whether it's correct or stuck**: a BLOCK whose newest decision is the
  question/gate that caused it is genuinely waiting on the user. A BLOCK that the
  user has already answered should show a later `resume_working` or a later
  `classify`; if it doesn't, that's the bug to dig into. A BLOCK from
  `subagent_prompt_open` clears on a `subagent_prompt_settled` with
  `released: true`. If none has followed, look for a `subagent_prompt_unmatched`
  line before concluding the user owes an answer. With `no_transcript_path` the
  prompt waits on `SubagentStop`, a `Stop` from the same session with no
  background work, or the row's removal; with the other outcomes the tick is
  still reading the agent's transcript and a late result settles it. After a
  release the script credits the status to the line that set it underneath and
  prints the release as `Revealed by`.
- Keep it short. Lead with the state and the one-line reason; include the
  timeline only if it adds clarity. Don't dump raw JSON.

If the script reports no decisions for the agent (e.g. a fresh deploy, or the
agent has been idle since before decision logging landed), say so and fall back
to the live `widget.jsonl` tail or the transcript only if the user wants more.
