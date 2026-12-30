# claude-code-dashboard

Tauri v2 desktop dashboard application.

## Conventions

**Target only the latest Claude Code release.** The dashboard assumes the current Claude Code hook payloads and JSONL transcript format; we do **not** maintain compatibility shims or fallbacks for older versions. When a newer Claude Code signal supersedes a transcript-scraping or inference workaround, adopt the authoritative signal and delete the workaround outright rather than keeping both (favor clean design over back-compat). For example, the `Stop` hook's `last_assistant_message` and `background_tasks` payload fields replaced the prior too-early-`Stop` transcript-correction machinery and the `pendingBackgroundAgentCount` scrape. (Baseline at adoption: Claude Code 2.1.195.)

**Terminal-specific logic goes behind the `terminals::TerminalAdapter` seam, never beside it.** Anything this dashboard learns *from* a terminal, or does to one, is an adapter method, and everything downstream names no terminal. Another capability adds another method, never a `#[cfg]` module beside the trait. The methods and the rules they share are in `docs/pages/development/design/terminals.md`; read it before touching the trait or an adapter. The rules a change must keep:

- A session is named by its `cwd` and `title`, since every terminal has both. An observation carries an absolute instant, never "just now" or a duration.
- An adapter reports facts and never judges them. A fact it cannot obtain is an explicit unknown state, never a sentinel, and "could not ask yet" is a separate answer from "no".
- Keys a terminal mints (`FrontReading::surface`, `LabelTarget::key`, `CloseTarget::key`, a launch key) are opaque: compare them for equality or hand them back to the methods that take them, nothing else.
- *When* to ask stays in the consumer. The *verdicts* are pure functions over the seam's vocabulary (`person_verdict`, `departure_stamp`, `read_front`, `labels::plan`), so one test covers every terminal.
- Where a platform has several terminals, `terminals::Composite` presents them as one adapter, with one stated rule per method. A new method needs its rule there too.

**This file is a map, held to 40,000 characters and 1,000 per line** by `scripts/check-claude-md.py`, which the commit gate and CI both run. It says what each module owns and which rules a change must keep. How a module works, why it is built that way, what was tried and what was measured go in that module's section of `docs/pages/development/design/`. When a change alters a module's behaviour, update its section there; edit its line here only when what it owns or a rule changes.

## Project

An always-on-top desktop widget (Windows + macOS) that tracks live status of AI coding agents.

- **Backend** (`src-tauri/`): the Tauri v2 app, an embedded `axum` HTTP server on `127.0.0.1:9077` that takes status POSTs from agents and serves them a roster of every tracked session, a `notify`-backed watcher that tails Claude Code's JSONL transcripts, a sync listener on 9078 for the user's other machine, and the system tray.
- **Frontend** (`src/`): Svelte 5 + Vite. It renders the session list and follows Tauri events. State decisions are made in Rust and stamped onto fields; the frontend never re-derives them.
- **Hook** (`integrations/claude_hook.py`): forwards Claude Code's raw lifecycle payload. All classification lives in `src-tauri/src/adapters/claude.rs`.
- **Runtime state**: `%APPDATA%\com.anothersava.claude-code-dashboard\` on Windows, `~/Library/Application Support/com.anothersava.claude-code-dashboard/` on macOS. `config.json` holds settings and `widget.jsonl` the log. Deploy overwrites `config.json`, so a value that must survive one gets its own file.

Rust tests live in `#[cfg(test)]` modules next to the code they cover. The source files, scripts, integrations and CI workflows are listed with one-line descriptions under "Project structure" in `docs/pages/development.md`.

## Module map

Paths are relative to `src-tauri/src/`. **Read a module's section on the page its group names before changing the module**: it records the designs already tried and rejected and the failures behind the current rules. A module with no section of its own is covered where its line below says, or wherever a search of `docs/pages/development/design/` finds its name.

### Rows and state — `docs/pages/development/design/rows-and-state.md`

- `adapters/claude.rs` — turns a hook payload into a status, a label and a chat id. `PreToolUse` is subscribed for `USER_GATING_TOOLS` only, the one way to see a question on screen. `Notification` moves a row for the three usage-limit types alone; every other type is ignored, never defaulted to `Blocked`.
- `state.rs` — `AppState`, `AgentSession` and the sticky-label machine. Every main-agent write of `status`, `label`, `waiting_backstop_armed` or `state_entered_at` goes through `with_base`, so a subagent's prompt overlay never becomes the row's own state; read `base_status` to ask what the main agent is doing. `Done` means a turn ended here and is where missing evidence goes. `Idle` means CLEAN and is set only on positive evidence. A new `Status` variant breaks the sync wire and `prompt_history.json` on an older peer.
- `http_server.rs` — every loopback route, the instruction-adherence canary, `/clear` handling, the relayed-pull CLEAN rule and the `/api/agents` roster. A new route calls `csrf_refusal` with the loopback `Host` gate; only `/api/event` goes without that gate, since hooks may reach it through a host alias. Hook events run off the async runtime under the row's `commands::RowLocks` entry. The roster returns facts and their age: no `deliverable` flag and no user presence.
- `membership.rs` — which live sessions belong to a row and which one, the *main*, drives it. While there is a main, any other member's event changes nothing shown. A session becomes main only by founding the row or by being the one member left; a prompt never moves it. With no main (it left several behind, or a restore found several), every member drives, last writer wins, until one is left. End signals are matched by `session_id`, never by pid alone.
- `log_watcher.rs` — tails the transcript for tokens, model and the assistant's text. It only ever promotes a row *to* `Working`, never demotes, and an unanswered gating call is no evidence of activity.
- `subagent_gate.rs` — releases a subagent's permission prompt once the gated call's result is in that agent's own transcript. No timer releases one.
- `waiting_settle.rs` — settles a `Waiting` row whose background shell or monitor was killed silently. WAITs without such a task are excluded.
- `prompt_origin.rs` — what a row shows for a task another agent began. `delegated_task` (a resolved task) and `message_line` (the fallback) are two facts in two fields. Displays read `primary_text`; a terminal's context line reads `shown_task` alone.
- `prompt_history.rs` — each row's dialog and task, in `prompt_history.json`. New fields are `serde(default)`.
- `chat_id_registry.rs` — `session_id → chat_id` anchor, so a mid-session `cd` stays on one row. It does not say who drives the row.
- `custom_names.rs` — display names by chat id, applied through `CustomNamesStore::apply` everywhere a name is shown or matched.
- `project_rename.rs` — carries a renamed folder's history, anchors and name to its new id, on this machine and on peers. A store keyed by chat id needs a move here.
- `worktrees.rs` — reads git worktrees off the `.git` entries, with no git process, and names the row a worktree's session works for.
- `json_store.rs` — the one load and atomic save for the JSON stores. `config.json` is the exception (`Config::save_to_disk`).
- `config.rs`, `config_watcher.rs` — settings, and their hot reload. A feature switched off at runtime tears its state down in the watcher.
- `nonce_store.rs`, `label_policy.rs` — the canary's per-session nonces, and the shared label and original-prompt decision.

### Sessions and processes — `docs/pages/development/design/sessions-and-processes.md`

- `session_registry.rs` — reads Claude Code's own live session list (`<claude-config>/sessions/<pid>.json`), an undocumented file: every field beyond `pid` and `cwd` is optional and every failure is "no answer". `messagingSocketPath` is used verbatim. Two sessions in one directory yield no title target and no inbox.
- `liveness.rs` — process table and the Claude-image test. A pid counts as alive only when its image is Claude's.
- `liveness_reaper.rs` — drops members whose process died without a `SessionEnd`, after consecutive dead readings, and leaves through `commands::apply_departure`, the path a `SessionEnd` takes.
- `session_restore.rs`, `alive_stamp.rs` — give live sessions their rows back after a restart. The registry says whether a session is alive and the tab title says what it was doing; neither answers for the other. A tab with no title we recognize is skipped, never guessed at. The one exception is a session that started while the dashboard was down (the heartbeat in `alive_stamp.rs` tells): it is restored from the registry alone, the only restore that works after a Windows reboot. It is a startup task that stops once answered, not a poll.
- `session_launcher.rs` — starts a session for a project that has none, and says whether a project exists here at all. `start_in` owns the whole sequence for every caller. A start from a project id needs exactly one directory for it, trusted by Claude Code's own rule; a relayed one also needs the sending device bound in `sync.peer_identity`. `open_and_wait` (`POST /api/session/open`) takes the directory from its caller, and waives the trust check where no Claude Code session is above that caller, since a person can answer the prompt.
- `workspace_memory.rs` — the agterm window and workspace each directory's agent was last seen in.
- `idle_close.rs` — ends a session that has sat CLEAN past `idle_close_ms`, only where its tab still shows the CLEAN glyph and the row has not moved. The agwinterm and tmux closes end the agent by typing `/exit`, never by killing tmux; agterm's types nothing and closes the session with the agent in it.
- `session_command.rs` — types an allowlisted `/clear` or `/exit` into a session for a coordinating agent, never into a working one.
- `session_control.rs` — rows another agent runs, shown as HERD and not pinged about. A mark is tied to the controller's process, not its session id.
- `session_leftovers.rs` — stops what a session left running once its row's last member is gone, never on a `/clear`. The dashboard's own process, ancestors and children are spared.
- `leftovers.rs` — processes that outlive a session without staying its descendant, decided by the project's rules in `.claude/dashboard.json`. An unruled one is asked about, never killed.
- `proc_env.rs` — another process's creation time, command line and three session variables. It keeps nothing else, since the block holds a messaging token.
- `subprocess.rs` — the one spawn, drain and kill copy. Run every helper program through it; a bare spawn flashes a console on Windows.

### Terminals — `docs/pages/development/design/terminals.md`

- `terminal_title.rs` — writes each row's status and name onto its tab, and parses it back (`parse_title`). Titles are the only durable copy of a row's status, so the two halves change together. A `⇄` title is matched against synced rows only. A snapshot older than the last one written stands down.
- `terminals/mod.rs` — the trait, its vocabulary and the pure verdicts.
- `terminals/labels.rs` — writes each row's task into a terminal's own context line, joined to a session by title. `labels::join` and `session_of` are the one join; tints, nesting, closing and typing all use it. A context that is not ours is never touched.
- `terminals/tints.rs` — tints sidebar rows by model or for a `⇄` tab, inside the label pass.
- `terminals/nesting.rs` — nests a worker's tab under its parent's. A placement the user made is never moved.
- `terminals/composite.rs` — several terminals as one adapter.
- `terminals/composer.rs` — finds Claude Code's composer and types a `Command` into it. It types only into an empty composer and presses Enter only once the text reads back exactly.
- `terminals/agterm.rs`, `agterm_facts.rs`, `agterm_wire.rs`, and `agterm.rs` — agterm on macOS: the adapter, the facts it reads, the protocol as pure functions, and the `agtermctl` transport. A close is refused where the session has companions. What `agterm_facts.rs` reads, and the selection watch, are on the Attention page.
- `terminals/agwinterm.rs`, `agwinterm_state.rs`, `agwinterm_wire.rs` — agwinterm on Windows: the control pipe, its state files and the protocol. Pipe reads and writes always carry a deadline.
- `terminals/tmux.rs`, `tmux_wire.rs` — the WSL tmux server holding remote sessions: closes, starts and types into sessions no terminal here shows.
- `terminals/windows.rs`, `wt_tabs.rs`, `console.rs`, `tty.rs` — Windows Terminal, the console title every Windows terminal renders, and the macOS tty title. `windows.rs` and `wt_tabs.rs` are on the Attention page ("Windows Terminal" and the rejected sources after it); reading titles back for a restore is on the Sessions and processes page, and writing them is under `terminal_title.rs`.
- `terminals/snapshot_watch.rs`, `window_files.rs` — the state-directory watch agterm and agwinterm share. Watch the directory, not the file.
- The `*_wire.rs` and `*_state.rs` files are pure and compile for tests on every platform.

### Attention — `docs/pages/development/design/attention.md`

- `attention.rs` — which finished sessions the user has looked at. *Leaving* a session is the primary signal, and only a watch can credit it. Typing in the session already in front is the second, and the only one a poll contributes. Opening or closing a row's history window counts too, as does the other machine reporting a read; arriving at a tab marks nothing. Nothing infers attention from an absence, and every doubt leaves the row showing. `resolve_row` takes the longest matching label and refuses a tie. `resolved_snapshot` stays free of the read stamp, since `/api/agents` reads it; `display_snapshot` adds it. The sync push carries the verdict, never the instant.
- `terminals/stale_check.rs` — the only writer of the stale-tab flag. It compares what a tab shows with the title really in it, both read at one instant, and resolves the row from the real title.

### Other machines and services — `docs/pages/development/design/machines-and-services.md`

- `sync.rs` — sessions shared between machines. Each device writes only its own rows; a push carries metadata and tips, and the receiver pulls the content it lacks, with `since` derived from what it holds. A remote-driven change emits through `emit_sessions_updated_remote`, or two devices push at each other without end. Every route sits behind `sync::guard`, and a new one moves the count in `guard_covers_every_route`. New wire fields are `serde(default)`.
- `tailnet.rs` — asks Tailscale which machine a connection came from. Only `Mismatch` refuses, and the result is never worded "verified".
- `remote_history.rs` — other devices' dialogs, one file per device.
- `peer_message.rs` — relays a message to an agent on another machine. A live local target is refused in favour of `SendMessage`. No credential crosses the wire. A receipt says only what was observed, and a lost answer is `Unknown` with a 200, since a 5xx invites a second write. Message bodies and tokens are never logged.
- `caller.rs` — which local session called the loopback server, from the kernel's connection owner. A `from_agent` in the request is never believed.
- `received_messages.rs` — the receiver's record of each relayed message.
- `local_services.rs` — registered programs that may message their own project's session, each with a revocable token.
- `dev_servers.rs` — dev servers announced by the deploy skill and shown on their session's line, here or on the peer's `⇄` tab. Only the machine a server runs on checks its port.
- `publish_server.rs` — keeps the claude repo's tailnet publish server running.

### Usage and tokens — `docs/pages/development/design/usage-and-tokens.md`

- `usage_limits.rs` — polls Anthropic's usage endpoint. Restarts are what it punishes, so a launch makes no request a cached reading covers, and `Retry-After` is obeyed. An absent 5h bucket means the plan has no such limit; a bucket at 0 with a null `resets_at` is a reset. Ask `UsageLimits::has_reading`, never whether the 5h bucket is there.
- `usage_cache.rs` — the last good reading and the endpoint's deadline, across restarts. `updated` is when the reading was taken, never now.
- `usage_history.rs` — every usage poll, for quota figures and weekly resets.
- `token_history.rs` — one record per API response, for the Work intensity bars. Store the four token components unweighted, and read through `reduce_by_id`, since transcripts repeat each usage object.
- `token_scan.rs` — fills it from every transcript, subagents included.
- `remote_usage.rs`, `remote_tokens.rs` — other devices' records. Tokens are accepted by `seq`, never by `ts`.

### Widget, tray and notifications — `docs/pages/development/design/widget-and-notifications.md`

- `commands.rs` — Tauri commands, the snapshots and the emits. Emits are ordered by the ticket `snapshot_versioned` mints; never serialize them with a lock, which deadlocks the main thread. A row's departure goes through `apply_departure`. Rows reach a webview without their dialog (`for_frontend`).
- `lib.rs`, `setup.rs` — startup and the onboarding panel. State the frontend reads at mount is managed between `build()` and `run()`, never in `.setup()`.
- Windows: `main`, `history`, `about` and `intensity`, all declared in `tauri.conf.json`; one built at runtime has broken IPC on Windows. `App.svelte`'s `finally { showWindow() }` must check every non-main mode flag, or a hidden window shows itself at launch.
- `auto_resize.rs` — fits the window's height to its content and locks vertical edge drags. Skip geometry while the window is minimized; never key that on visibility.
- `tray.rs`, `tray_badge.rs` — the tray menu, and the usage badge with its context alert.
- `notifications.rs`, `telegram.rs`, `idle.rs` — when to ping, the Telegram client, and input idle time. The notifier reads the raw snapshot, so a fact an alert needs lives in `AppState`, not in an emit-time stamp. A send that may have been delivered backs off instead of retrying. Strip the URL from every reqwest error, since it holds the bot token.
- `idle_awake.rs`, `lid_awake.rs` — hold off idle sleep, and lid-close sleep, while an agent works (macOS). The lid hold turns off all sleep, thermal and low-battery included, and survives a reboot, so it is always bounded.
- `logging.rs` — tracing to `widget.jsonl`. `FrontendLogger` writes its lines directly on purpose. Every status-affecting decision logs a stable `decision` tag and a `reason`; the tags about a row's status and who drives it are listed under "Decision log" in `docs/pages/development/classification.md`, the rest in that page's last section or with their feature. Document a tag's fields in one of those places, never two.

## Skills

The project-local `investigate` skill (`.claude/skills/investigate/`) answers "why is agent X in state Y?" from the `decision`-tagged `widget.jsonl` log alone. `investigate.py` resolves the agent (by chat_id, custom display name, or unique substring), reconstructs its current state, and prints the decision chain with reasons; no name lists active sessions to choose from.

The `.claude/skills/tauri-*` skills were vendored from https://github.com/dchuk/claude-code-tauri-skills — they are not a verbatim copy. Five skills (`tauri-architecture`, `tauri-capabilities`, `tauri-plugins`, `tauri-project-setup`, `tauri-testing`) were updated with selective improvements from https://github.com/dchuk/claude-code-tauri-skills/pull/2: action-oriented descriptions with explicit trigger keywords, numbered workflows, and build/verify checkpoints. A few reference examples the PR removed were preserved (platform webview table in `tauri-architecture`, extra window/platform examples in `tauri-capabilities`).

Additional hands-on notes from building this project were layered on top of the vendored content:
- `tauri-project-setup` — warns that `create-tauri-app`'s `svelte-ts` template is SvelteKit, not plain Svelte
- `tauri-capabilities` — documents `core:window:allow-start-dragging` for frameless drag regions
- `tauri-system-tray` — adds a `CheckMenuItem` managed-handle pattern for syncing tray checkboxes with their backing state
- `tauri-app-resources` — explains migrating from an existing `.ico` via Pillow and stripping the `android/`/`ios/` output for desktop-only projects
- `tauri-windows-distribution` — documents GitHub Releases' space-to-dot filename normalization for release assets

Upstream has no LICENSE file yet — tracked in https://github.com/dchuk/claude-code-tauri-skills/issues/3. Attribution is preserved here; the vendored content will be relicensed as soon as upstream publishes terms.

The connection to the upstream repo is not maintained — no submodule, no auto-sync. To refresh, re-clone upstream and re-merge manually.
