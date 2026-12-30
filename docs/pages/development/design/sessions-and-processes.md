---
layout: default
title: Sessions and processes
parent: Design notes
grand_parent: Development
nav_order: 2
---

A session can end without saying so, survive a dashboard restart, or leave processes behind. These modules find the live sessions on this machine, start and close them, and clean up after them.

## `session_registry.rs`

Reads Claude Code's own live session list at `<claude-config>/sessions/<pid>.json` to answer these questions: which process's terminal displays a row (`tab_pid`, for titling), which sessions are live on this machine at all (`live_sessions`, the `/api/agents` roster's second source), the same list with one entry per process instead of one per directory (`live_records`, which the Windows terminal adapter reads console titles by), where a cross-machine message must be written (`inbox_for`, returning an `InboxLookup` of `Found{pid, socket_path, cwd}`/`Ambiguous`/`NoInbox`/`NotFound`/`Unreadable` — five answers rather than an `Option`, because a receipt has to say *which* wall it hit, `Found`'s `cwd` being the record's directory, which both `sync::post_message` and a local `SendMessage`'s arrival in `http_server` hand to `sync::offer_tab`), which live session sent a local `SendMessage` (`sender_of`, returning a `SenderLookup` of `Found(String)`/`Ambiguous`/`NotFound`/`Unreadable` for `prompt_origin`, `Found` carrying the anchored id of the row the sender writes to), and that sender's directory (`sender_cwd`, which `http_server` hands to `sync::offer_tab` to ask whether the sender is a holder session another machine watches), the last two through one match, `sender_record`, and which process carries a session id (`pid_of_session`, of any `kind`, which `session_control` ties a mark to), which directory and session id a live pid's record carries (`record_of_pid`, which `leftovers` remembers a row's members by), and which session the process that called the loopback server runs (`caller_session`, for `caller.rs`).

The terminal readings keep only `interactive` records; the sender lookup and `pid_of_session` keep every `kind`, since a background session sends messages too and a controller can be one.
Each record carries `{pid, sessionId, cwd, kind, name, status, statusUpdatedAt, …}`, `kind` being `interactive` for a session that owns a terminal and `bg`/`daemon`/`daemon-worker` for ones that don't.

This replaced the ancestor walk as the title target because the process tree stops answering the question the moment a conversation runs somewhere other than its tab: a background agent's chain is entirely tty-less, and an unbounded chain climbs out through whichever client spawned the daemon — observed writing one agent's status onto a neighbour's tab 558 times over 21h, while that agent's own tab went untitled.
A daemon hosts several sessions at once, so no walk of any shape recovers the tab.
Matching on cwd is what makes the registry answer *our* question, since a row's identity is already cwd-derived (`adapters::claude::derive_chat_id`, now `pub(crate)`): the session sharing a row's cwd is the one sitting in that row's tab, whether or not the conversation executes there.

Two guards keep it honest — a pid must still be a live Claude Code process (`liveness::process_images` + `is_claude_image`, the same image test the reaper uses, which defeats pid reuse off one process-table snapshot instead of one `ps` per candidate;
a snapshot that could not be taken skips the check rather than blanking every row, since that failure is ours;
the records' `procStart` is the noted stronger upgrade, and a foreign `pidDomain` or a shared config dir stay open holes), and ambiguity is resolved **per reading, not once for both**: only an *unambiguous* cwd yields a title target **or an inbox** (two interactive sessions in one directory, which a `--fork-session --resume` migration leaves, have two tabs and no way to choose, so neither is titled and neither is messaged — the roster's freshest-status tiebreak is tolerable for a title and would here decide which agent reads a stranger's message), while the roster cannot answer silence — dropping the cwd there would hide *both* live sessions, the exact blindness `live_sessions` exists to remove — so it emits one row per cwd (the dashboard's row model anyway), lets the record with the freshest `statusUpdatedAt` speak for it (ties by lowest pid), and reports the collapse as a `sessions` count rather than synthesizing a composite "busy if any is busy" reading present in no record.

Both readings share one cache of the surviving *records* (rebuilt at most every `CACHE_TTL_MS` = 5s, since `terminal_title::sync` runs on every state transition and `/api/agents` is polled), so a roster request costs no extra directory read and no extra process snapshot and the two can't disagree about which processes exist; `chat_id` is derived per query rather than baked into the cache, which also makes a `projects_root` change take effect immediately instead of being masked for a TTL.

The file is an undocumented Claude Code internal, so every failure — missing directory, unparseable record, unknown `kind` — degrades to "no answer" and the caller falls back to the chain; every field beyond `pid`/`cwd` is therefore optional — `messagingSocketPath` included — since one required field upstream renames would empty the registry and take titles down with the roster.
That path is used **verbatim**, never composed from `cc-socks/<pid>.sock`, because Claude Code abandons that shape for a uid-suffixed directory or a moved-aside name in exactly the cases the fallbacks exist for.
Absence from it is better evidence than absence from the hook stream but still not conclusive: a headless `claude -p` session writes no record.

Verified on macOS, and on Windows by the 2026-08-30 relay test, which resolved a target and read its `messagingSocketPath` out of the Windows registry; the fallback still covers a failure on either platform.

## `liveness.rs`

Process-liveness primitives.
The hook reports `agent_pid` — the owning `claude.exe`/`claude` pid, resolved from its ancestor chain by image name — on every event, and `membership` keys each session in a row by it.
`process_table` enumerates running processes with their parent pid and image via one Toolhelp32 snapshot on Windows / `ps -axo pid=,ppid=,comm=` on macOS, `process_images` is its pid→image map (`images_of`), which the reaper builds from the same table it hands `session_leftovers`, and `is_claude_image` confirms an image is the Claude binary — so liveness is *image-confirmed*, which defeats both pid reuse (a recycled pid won't read as a live claude) and the `OpenProcess` access-denied trap an elevated claude would hit.

## `liveness_reaper.rs`

The backstop that drops a row member whose Claude process exited without a `SessionEnd`, and removes the row once its last member is gone — a `SessionEnd` Claude Code fails to deliver on `exit`/Ctrl-D/terminal close, unlike `/clear` (GitHub #69750/#41577), stranding the row; the canonical case is Esc-cancel-then-`exit` (no `SessionEnd`, and the console is gone).
A 2s-tick task takes one process enumeration and judges every pid-keyed member of every row (`Members::pid_members`), in **any** state — every member rather than every row, so a member inside a `/clear` gap, whose row is momentarily gone, is still judged.

A member is dropped only after its pid reads dead for `DEAD_STREAK_TO_REAP` consecutive ticks, counted per (row, pid) pair, so a still-alive slow session keeps its claude process alive and can never be reaped, and one dead process never borrows another's count.
The drop runs off the async runtime under the row's `RowLocks` entry: `Members::drop_dead` removes only the pids judged, so a session that joined since the last read keeps the row, and the outcome goes through the shared `commands::apply_departure`, the path a `SessionEnd` takes — the last member gone removes the row (`reap_exited`, carrying the dead `pids` and the `prior_status`), the session whose state the row shows gone with others present hands the row over, and anyone else leaving logs `member_leave` with `via = reaped`.

Cross-platform.
The same table judges every `session_control` mark's controller (`session_control::lapse_marks`).
The `reap_exited_sessions` config flag (default on) gates only removing a row whose last member died: the dead member is dropped either way, so a dead process never stays in charge of a row and the next event founds a main.
A member keyed by session id is never judged, so the reaper no-ops for node-based installs, which resolve no `agent_pid`.

## `session_restore.rs`

Giving a live session its row back after a restart.
A row is created by a hook event and by nothing else, so a session running before this process started is invisible until it next *acts* — and a session parked on a question cannot act, because it is waiting for the user.
Measured before the fix: nine live local sessions, one row, and a `✋` tab three hours unanswered with nothing in the widget to say so; restarts are routine (every deploy is one), so "empty until each agent speaks again" was the resting state rather than a transient.

### Which source answers what

**The two questions have different authorities, and the split is the whole design.**
*Is an agent alive here?* is `session_registry` — pid-backed and image-confirmed — never the terminal, because a tab **outlives** the agent in it (agterm's `launch` (`terminals::agterm`) starts sessions as `zsh -ilc 'claude; exec zsh -i'` precisely so it does), so a tab-driven restore resurrects rows for agents that have exited, frozen on the glyph they died on.
*What was it doing, and had the user read it?* is the tab title through `terminals::TerminalAdapter`, never the registry, whose `Activity` (`Idle`, `Busy` or `Unknown`) is deliberately never mapped onto a `Status` — verified live, `what-is-next` read `idle` there while its tab read `✋`.

**The tab title is the only durable copy of a row's status:** nothing on disk holds it (`prompt_history.json` persists the dialog, the prompt and the task clock, and no status), so reading the glyph back is not inference from a proxy but this dashboard reading its own last published record from the one place that outlives the process — via `terminal_title::parse_title`, the inverse of `status_glyph` kept beside it so the two halves of one map cannot drift, and shared with `attention::resolve_row`, which used to open-code the same parse.

It carries a second fact for free: titles are written from `commands::display_snapshot`, i.e. *after* `stamp_read`, so `🟢` is finished-and-unread, `⚪` finished-and-read and `⚫` clean — which is why nothing restores `attended_at` (`#[serde(skip)]`, and it would have to be persisted to be restorable) and nothing needs to: the glyph the title is holding already answers it.

**`Working`/`Waiting` are the statuses a title cannot be trusted to assert** (`restored_status`): they claim a turn is in flight *right now* and the glyph is as stale as the downtime, which is unbounded, so they survive only where the registry independently reports `Busy` and otherwise degrade to `Done`, the evidence-free sink — not `Idle`, which asserts there is nothing left to come back to.
That degrade is not a nicety: a phantom `Working` row holds off macOS sleep through `idle_awake` and `lid_awake`, reads blue forever here and on every synced peer, and a phantom `Waiting` can never be settled because `waiting_backstop_armed` is `#[serde(skip)]` too.

`restored_status` second-guesses a third glyph the other way round, for a different reason: a `⚫` comes back `Idle` only where the registry reports the session idle, or busy with no prompt in its transcript since it went busy (`busy_clean_since`: a `!` shell command marks a session busy and fires no hook, and a `!deploy` restarts the dashboard while it still runs, its `<bash-input>` written only once it finishes; such a row is dated from its last transcript entry before the command, so the command does not restart `idle_close`'s hour), and `Done` otherwise, since a prompt sent while the dashboard was down leaves the glyph saying CLEAN.

**A tab carrying no title we recognize is skipped, never guessed at**, and that same rule is the anti-resurrection guard: `terminal_title::sync` blanks the tab when a row is removed, so the blank *is* the record that it went, and a fallback status would undo every reap.
A row inside a `/clear` gap is the exception: its session is still alive and its `SessionStart` recreates the row, so its title is left in place rather than blanked.

### Creating the restored row

**A restored row is created outside every mechanism that exists to remove one** — `membership::Members` (the reaper, the end-signal match) and `waiting_backstop_armed` are in-memory and hook-populated — so the restore seeds the row's members with every record the registry collapsed into it (`LiveSession::records` through `Members::seed`, under the row's `RowLocks` entry together with `restore_row`), so each one's death is judged on its own.
Only a single record is made main: with two collapsed the speaker is merely the freshest, so the row runs with no main, every member driving it, until only one remains, and whichever leaves first hands the row over, since the terminal names no pid for the tab the status was read off.

Where there is exactly one record it registers that pid with `TerminalTitles` as well, mirroring `terminal_title::tab_pid` and `session_registry::inbox_for`, which refuse ambiguity rather than pick, since `terminal_title`'s removal sweep now runs off `last` (every tab this process has titled) rather than `pids` (only the ones a hook reported) and still needs a candidate to write the blank to once the process is gone.
The row id is the **anchored** id where `ChatIdRegistry` has one, the same resolution `agent_roster` performs and for the same reason — a `cd`-ed session derives another row's id, and restoring under the raw derivation would create a second row for one conversation.

Creation goes through `AppState::restore_row`, which checks and inserts under **one** lock and leaves an existing row entirely alone: `apply_set`'s existing-row branch overwrites `status` and resets `state_entered_at` unconditionally, so a restore racing a live hook event would stamp a genuinely `Working` session back to what its tab said before the restart.
Both paths build the row through the shared `state::new_session`, so the separator-terminated-dialog rule and the `Canary::Off`/`origin: None`/`attended_at: None` triple cannot exist in two copies.

`state_entered_at` comes from the registry's own `statusUpdatedAt` (for a restored `Idle` row the later of that and `updatedAt`, since a `/clear` moves only `updatedAt`), not `now`: age is read in three places at once (the widget's elapsed clock, `/api/agents`' `status_age_ms`, the notifier's time-in-state) and a fabricated one is worse than a stale one.
That backdating is also why `notifications::state_observed_here` exists — a restored `Blocked` row arrives already past its reaction backstop, so the first tick after every deploy would ping the whole board, re-announcing states the dashboard that *wrote* those glyphs already had its own chance to announce and whose messages this process can no longer revoke (`outstanding` is in-memory).

No flag marks a restored row and none is needed: `apply_set` stamps `state_entered_at = now` on every status change, so a state older than the process could only have been restored.

### When it runs

**A startup task that stops when it is done**, not a reconcile on a timer — which is what it was first written as, defending a recurring gap that does not exist: over ~90 days of `widget.jsonl` a row is removed while its session still lives exactly never (the 162 `session_clear`s are `/clear`, which recreates the row immediately; the 4 `reap_exited`s are sessions that genuinely ended and must *not* come back; the 5 `clear_ignored`s removed nothing).

The real problem is the *startup* race — the dashboard and the terminal both start at login in no fixed order, so a single pass at `Ready` routinely asks a terminal that is not up yet — so `spawn` retries every `RETRY_MS` (3s) until one pass gets an answer from **both** oracles, then the thread exits and the feature costs nothing for the life of the process, bounded by `MAX_ATTEMPTS` (20) with a `warn` so a terminal that never answers is reported rather than retried forever.
`Pass::Answered` is deliberately *not* conditioned on anything having been restored: the reasons a session is skipped — no title we recognize, never seen by this dashboard — are not ones another attempt would change, so gating on "the gap closed" would be the same infinite poll wearing a bound.

That poll was not free either, `gap_exists` being cheap but sitting downstream of `SessionRegistry::live_sessions`, whose 5s cache is always stale at any sane tick, so every wake paid a directory read and a full process enumeration.
Consequence, matching this app's other start-only settings (`sync.listen`, `listen_port`, `bind_scope`): turning `restore_sessions` or `terminal_titles` on at runtime takes effect at the next start.

Deliberately left: a restored row has no `log_watcher` (that is started only from the hook path, with the hook-supplied `transcript_path`), so no context percentage until its next hook event, which any user action supplies (an Esc-cancel needs no watcher, the `Interrupt` hook reverting the row); and `label` is left empty rather than invented, `AgentSession::row_line` already falling back to the last task in the restored dialog.
Gated by `config.restore_sessions` (default on) and inert where `terminals::for_platform` returns `None`, which is now only Linux.

### Windows

Windows was that gap and `terminals::windows::sessions` closed it from the *stronger* side, because on Windows the title does not live on a tab at all: the Windows adapter's `write_title` writes `SetConsoleTitleW`, so the **console object** holds it and the terminal only renders it.
`terminals::console::read_title` reads it straight back per pid over `session_registry::live_records`, through the `with_console` helper the write shares (one copy of the free→attach→restore dance, the restore step being the part a second copy would drop — `FreeConsole` detaches the whole *process*, so losing it costs an `npm run tauri dev` run its console).

Verified against seven live sessions sharing one window: seven distinct titles, order-independent, with the registry's `<pid>.json` byte-identical before and after.
Three consequences.
It answers for **every** live session at once rather than for the tabs one terminal is showing, so it covers a session in VS Code's terminal or a bare conhost — which is why the adapter's `name()` is `"windows"` and not `"windows_terminal"`, a slug that would be false on those `restore_scan` lines.
It emits one entry per *record*, not per row, so a `--fork-session --resume` migration's two consoles reach `title_status` as two readings and get the same agree-or-refuse treatment two agterm tabs get, instead of this module picking one.

And `None` covers both "the registry could not be read" and "it named live sessions and not one console would answer", since the second is a failure to look rather than a finding, and the caller's whole retry gate turns on that distinction.

One case needs no title and no prior knowledge of the session: a registry record whose `startedAt` is later than the previous run's last heartbeat (`alive_stamp::AliveStamp`, `alive_stamp.json` rewritten every 30s, read once at construction) is a session whose `SessionStart` reached no listener, so `plan` restores it as that event would have (`replayed_status`: `Working` where the registry reports busy, `Idle` where it reports idle and the row's persisted dialog ends at a `/clear`, or the session id was never seen and the row has no persisted dialog at all, since every `SessionEnd` forgets the anchor and a `--continue` of a cleanly exited conversation is otherwise taken for a fresh one, `Done` otherwise), ahead of any glyph on its tab, and without `terminal_titles`.

That is the only restore that works after a Windows reboot, which destroys every console and the title on it while the terminal reopens its sessions before the dashboard starts.
Logged `restore_row`/`restore_scan`.

## `session_launcher.rs`

Starting a first-class terminal session for a project that has none, so `InboxLookup::NotFound` is no longer where a relayed message ends.
It also answers **whether a project exists on this machine at all** (`project_knowledge` → `Known`/`Unknown`/`Unreadable`, over the same `~/.claude.json` index a start resolves the id against), which is what splits the receiving side's single `no_such_session` in two: a session that *ended* is news about an agent, an id nothing here ever derived is news about the *address*, and one slug for both is how a mistyped address was reported to a sending agent as a peer that had gone away — which it then told its user, twice.

`unknown_project` is the second slug, and it is **one slug across both routes**: `StartRefusal::NoSuchProject` carries it rather than a `start_*` name, because "nothing here derives that id" is one fact about a machine and not a sub-reason a start was declined.
`Unreadable` is a third answer rather than folded into `Unknown` for the reason `InboxLookup::Unreadable` is one: not having looked is not a finding, and collapsing it would turn our own failure to read a file into a claim about the caller's address, so that case keeps `no_such_session` and says the existence question went unchecked.

Both slugs are `404` and both are answered to **every** peer, attested or not — what the pair discloses is one bit, whether any project here derives that id, which is the same kind of fact the existing `no_such_session`-versus-`written` difference already tells anyone who can reach the route.
No grant gates a start: any sender that may message a running session may start one, a remote sender only once the receiver's `sync.peer_identity` binds it (`start_unattested` otherwise), since a message already starts a turn with the user's permissions and a start adds only an agent coming into existence unasked, and consent to an agent running in a directory is Claude Code's own trust prompt.

### Resolving the directory

What a start needs is a directory, and the target arrives as a `derive_chat_id` output, which is many-to-one — with `projects_root` unset it is the bare basename and a real tree holds several `web`s — so `check_startable` resolves it against Claude Code's `~/.claude.json` index (`resolve_dir` over `candidates_in`, every existing directory deriving the id, plus the worktrees git records under each indexed main checkout's `.git/worktrees`, since Claude Code writes no index entry for a worktree) and starts only where exactly one does and Claude Code trusts it, by Claude Code's own rule (`trust_scope`, measured on 2.1.341): inside a git repository only the main checkout's own entry counts, a worktree's main checkout found through its `.git` file and `commondir`, and outside one any trusted ancestor does, over the folder's own `false`: none is `unknown_project`, two or more is `start_ambiguous_project` (counted over untrusted directories too, so an untrusted twin is never passed over for a trusted one), one in a repository whose main checkout is untrusted is `start_untrusted_repository`, and any other untrusted one is `start_untrusted_directory`.

The index is read as the set of places an id could mean, never as an allowlist, since it accumulates every directory a session ever ran in, `system32` included.

### The start sequence

`start_in`, behind `start_and_wait`, owns the whole sequence for every caller — the relay hop, the loopback route and the local picker's `open_and_wait` — because each step of it is a way to end up with two agents in one directory and two copies would drift: the absence is **re-confirmed on a fresh read** (`SessionRegistry::invalidate`) because the `NotFound` that got here is served from the 5s cache and that cache is routinely filled *by the starting session itself*, a `SessionStart` hook reaching `terminal_title::sync` a moment before Claude Code writes the `<pid>.json`;
the `StartGuard` claim is **held across the wait**, released on success, when the fresh re-check finds a session, or when the launch itself fails, and kept when a launched session never registers, since a start that never registers (unresolvable `claude`, an onboarding or auth prompt) leaves the project `NotFound` forever and a released claim would open another window per message, whereas holding it lets `START_CLAIM_MS` bound the repeat;
and a launch that produced no *surface* is closed rather than left behind.

Two measured failures are handled rather than waited out, and at different points: an **untrusted directory** is refused *before* any launch, since it stops at Claude Code's trust prompt and writes no registry record at all (180s with nothing), while an **unrealized** agterm session can only be detected *after* the poll expires — it never runs its command at all — `ok:true` means the session exists in agterm's model, and libghostty refuses a surface while the display is asleep, so `TerminalAdapter::launch_unrealized` asks and reports *positive knowledge only*, an unanswerable query being `false` because the caller acts on it by giving up.

A relayed start requires the sender's device be bound in `sync.peer_identity` (not the fail-open `Claimed`), asked only once `project_knowledge` says the project exists here, so an id nothing derives still answers `unknown_project` rather than `403 start_unattested`.
macOS drives, through `AgtermAdapter::launch`, agterm's control socket with `session new --cwd <dir> --no-select --json --command "zsh -ilc 'claude; exec zsh -i'"`, plus the placement flags `agterm_wire::placement_argv` derives from `workspace_memory` and without `--no-select` for a session the local picker opened, and every part is needed: `--command` because agterm's own guidance says `session type` "is not a launcher" (shared line buffer);
`-ilc` not `-lc` because a GUI app inherits the launchd PATH and the user's `claude` lives in `~/.local/bin`, prepended by `.zshrc`, so a non-interactive login shell resolves `claude: none` — `-i` also picks up the user's `claude` *function*, which is what makes the session identical to a hand-started one (`--continue`, its own `--name`, `CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1`);
`exec zsh -i` because bare `--command` closes the session when the command exits and `--wait` only holds a dead one on a press-any-key prompt, so neither leaves anything to walk up to;
`--no-select` so a message never steals focus, verified free since a `--no-select` session is realized immediately;
and **no** agterm `--name`, which would set a `customName` that permanently outranks the OSC title and blank that row for the dashboard's own status writes.

Every `agtermctl` call carries a kill-timeout for the reason `tailnet::whois_uncached` does.

Windows launches through `terminals::tmux::TmuxAdapter`, the composite's only child answering `can_launch`, and only where `config.remote_session_script` names the claude repo's `cc-session.sh` (`None` refuses `start_no_launcher`): it runs `wsl.exe -e <script> <windows dir> windows start detach` through `subprocess::run`, the same creation path cmd+shift+r runs from the Mac minus the ssh hop, so the script owns the holder-down refusal (exit 4), which the sender reads as `start_launch_failed` like any failed launch (agterm not running on the Mac included) rather than `start_no_launcher`, since a later attempt can succeed, the session name (`remote_session_name`, from the directory below `WSL_PROJECT_ROOT`, which only the script knows, hence the Windows path) and the resume command, and `detach` stops it before the attach that fails without a terminal.

The session has no surface, so the launch returns no key and `launch_unrealized` is never asked.
Measured 2026-10-22: the detached `claude.exe` wrote its `sessions/<pid>.json` with `kind: interactive` and a `messagingSocketPath` 2.1s after a 175ms launch, inside `START_DEADLINE_MS`.
Logged `peer_start`.

## `workspace_memory.rs`

`WorkspaceMemory`, `agterm_workspaces.json`: per working directory, the agterm window, workspace id and workspace name its agent was last seen in, written by the agterm adapter's `walk_windows` on every `tree` walk — restore, the label pass (every 15s, on agterm 0.26.0 or newer), idle close and the picker's tab list — from `agterm_wire::agent_tabs`, which counts only sessions whose occupant is the agent; a directory seen in two workspaces in one pass keeps its previous record.
`AgtermAdapter::launch` reads it through `agterm_wire::placement`: the recorded workspace by id where its window is open and still holds it, else `--workspace-name` with `--create-workspace` (in the recorded window when open, the frontmost otherwise), else agterm's current workspace.

Keyed by path, so a renamed project folder starts in the current workspace until its agent is seen again.

The second caller of that placement is `POST /api/session/open` (`http_server::post_session_open` → `session_launcher::open_and_wait`), which the agterm-bound local picker `integrations/pick-local-session.py` calls: the same `start_in` sequence as a relayed start (fresh absence re-check, `StartGuard` claim, unrealized cleanup), minus the id resolution, since the caller names the directory, and with the trust rule applied only to a caller under a Claude Code session (`caller::called_from_claude` → `session_launcher::Opener::Session`, also taken where the caller cannot be judged), refusing `start_untrusted_directory`/`start_untrusted_repository` with the folder to trust named (`trust_root`), since nobody is at that session's prompt and a Windows start runs detached in tmux, while the picker, run from a terminal chord with no session above it (`Opener::Person`, which on Windows also takes in an agent's helper started through a shell script, `worker` for one, whose parent chain breaks at the script's shell), is left the prompt to answer, and selected rather than `--no-select`;
a project already running answers `running` and the picker raises its tab, which it finds, like the "running" mark in its list, through `GET /api/session/tabs` (`terminals::agterm::agent_tabs`, the same walk and `agterm_wire::agent_tabs` the workspace memory is filled from) rather than an agent test of its own, since a second agent test would have to keep agreeing with `agterm_facts::occupant` about an agent run under `node`;
logged `decision = "session_open"`, and on Windows, where the start is a hosted tmux session with no tab, followed by `http_server::place_started_tab`: where the request's optional `requester_dir` names a holder session a terminal on another machine watches (`sync::watched_elsewhere`), `sync::offer_started_tab` asks that machine for the tab and none opens here (logged `tab_route`), and otherwise `attach_started` opens a background agwinterm tab, logged `peer_attach` under the same project id.

## `idle_close.rs`

Ends a local session that has sat `Idle` — CLEAN, the one status set on positive evidence that nothing is outstanding — for `config.idle_close_ms`, default 1h in a deployed build and off in the downloadable one through `built_for_release`: a 60s worker thread finds each due row's session through `terminals::labels::session_of`, the labeller's own title join (`labels::join`) answered for one row, which `POST /api/session/command` shares, over the adapter's `close_targets`, which are its label targets unless it offers close-only ones (the tmux adapter's, which have no context line and no tab here), so wherever a session is labelled the tab closed is the tab the context line is written to, closes it only where the tab's title carries the `Idle` glyph and the row, re-read just before the close, has not moved, and calls `TerminalAdapter::close_session`;
the row then ends through `SessionEnd` or the reaper like any exit.
agterm's close re-reads the session's `tree` node and refuses unless the session's primary pane, whose title agterm reports whichever pane has focus and which the close was decided on, still runs the agent (`agterm_wire::close_refusal`), since a shell left in a tab keeps its exited agent's title.

Everything else in the session — the other pane of a split, a scratch terminal, an overlay — ends with it on purpose: closing exists to free what an abandoned session holds, a dev server beside it included.
agwinterm's close cannot end the agent by closing the tab, because there the tab usually only holds a `wsl … tmux attach` client onto the agent's pane, so it types into the session: `/exit`, then Enter as a separate write (a single burst reads as a paste, where Enter is a newline) once the composer reads back exactly `/exit`, waits for the focused pane to read as a bare shell in `foregroundShells` or as exited in `exitedPanes` (`agwinterm_wire::agent_gone`;
`exitedPanes` is a field of the agwinterm fork from 0.20.13.2, and on an older or stock build an exited pane reads as a live agent, so every such close fails after the wait with `neither fallen back to a shell nor exited`), and only then sends `session.close`.

The exited case is the usual one: a tab running `wsl … tmux attach` as its command exits when tmux ends the session, and agwinterm keeps an exited single-pane session on screen as `[exited]`, its `foregroundShells` entry `null` exactly as a live WSL agent's is.
A clean exit is code 0, and the claude repo's session holder keeps only a pane that exits non-zero, so tmux tears the session down; a holder that also kept cleanly exited panes would leave the agent's pane dead and every Windows close refused with `neither fallen back to a shell nor exited`; measured on a live session, the agent, the tmux session and the tab were all gone 1.7s after the call, with no `SessionEnd` delivered and the reaper removing the row.

Because it types, `agwinterm_wire::close_pane` refuses a session that is the selection of agwinterm's frontmost window, one under an overlay, one whose focused pane is already a bare shell or has exited, one whose title no longer reads `⚫`, and a split whose other pane is neither a bare shell nor exited, since `session.close` ends every pane without confirming.
It also refuses while the composer holds a draft, read from the pane with `session text --styles` (`agwinterm_wire::composer_text`, faint placeholder runs excluded): the frontmost-window check sees only this machine, but tmux mirrors a Mac `⇄` client's typing into the same pane, so the pane shows a draft from either machine without the adapter asking tmux anything.

`session_restore` brings a `⚫` tab back as an `Idle` row, where the registry reports the session idle, or busy with no prompt in its transcript since it went busy (a `!` command), because a session left CLEAN across a restart would otherwise never be closed.
It runs beside the widget-only `clean_hide_after_ms`, which hides a CLEAN row sooner; `Config::warn_on_conflicts` logs a warning at load and on every hot-reload when the hide delay is not shorter than the close delay.
A `⇄` tab mirroring another machine's session is never closed from this side — the join refuses a remote title.
When the owning machine ends the session, the claude repo's `attach.sh` exits 0 and closes its own agterm tab.

Logged `idle_close`, whose outcomes are under [Decision log](../classification#decision-log).

## `session_command.rs`

`POST /api/session/command`, loopback `Host` gate: types `/clear` or `/exit` into a local session's composer for a coordinating agent, which can message a session but cannot make it run a built-in command.

The pure `resolve` names the row by `project`, or by `session_id` through its `ChatIdRegistry` anchor, and refuses a synced row (`not_local`) and one whose main agent is `Working` (`busy`, read through `AgentSession::base_status` so a subagent prompt's BLOCK cannot hide a running turn); `target_key` finds the session through `labels::session_of`, the join `idle_close` uses; the handler re-reads the base status (`AppState::base_status_of`) just before typing, since a prompt can start a turn while the terminal is asked, then calls `TerminalAdapter::type_command`, which refuses a draft, a missing composer and a failed read-back.

An `/exit` is refused `leftovers_unruled` while the session started a process its project has no rule for (`leftovers::hold_close`, which asks the session to record one).
On agterm and agwinterm a `/exit` then waits up to `composer::EXIT_WAIT` for the agent to leave and closes the tab it leaves behind (`composer::close_after_exit`), so the call can block 30s, `typed` means the tab is gone, and a `refused` can come after `/exit` was already typed, an agent still running at the deadline, or a terminal that could not be read to tell, leaving its tab open.
Answers `outcome` of `typed`/`refused` with a `reason` slug, and logs `decision = "session_command"`.

## `session_control.rs`

`ControlMarks`, `controlled_sessions.json`: rows another agent runs and reads, marked and released by `POST /api/session/control` (`{dir, controller_session, controlled}`, loopback `Host` gate) and listed by its `GET`, so the user is not pinged about turns a coordinating agent such as the shepherd is reading.
The row is the id `dir` derives, marked before it exists for a session the controller is starting.

While marked, `ControlMarks::apply` stamps `AgentSession::controlled` (always `false` on a local row in `AppState`, a synced row in `AppState::remote` holding the value its machine pushed) in `commands::resolved_snapshot`, the notifier's copy and the sync push: `terminal_title::build_title` writes `terminal_title::CONTROLLED_GLYPH` (🐑) in place of the status glyph, which `parse_title` reads back as `Glyph::Controlled` and `session_restore` restores as a `Working` the registry must confirm, the widget's pill reads HERD, `notifications::reconcile` neither fires nor keeps a per-state ping (the context, drift, stale-tab and shared-row alerts are untouched), and `idle_close` skips the row.
The status underneath keeps moving, so a release shows it and a row left `Blocked` pings at once.

A mark is tied to the controller's process, resolved once from its session id through `SessionRegistry::pid_of_session`, since the id moves on the controller's own `/clear` and the process does not;
it ends on a release, on its row's removal in `commands::remove_session` (a `/clear` in the marked session is how the controller finishes with it, and a last session leaving leaves nothing to control), when the controller reads dead on `liveness_reaper::DEAD_STREAK_TO_REAP` consecutive readings of the reaper's 2s process table (`session_control::lapse_marks`, called from the reaper's tick so one enumeration and one `liveness::DeadStreaks` rule judge members and controllers alike, a failed read advancing no streak), or `EXPIRY_MS` (12h) after the last call that set it, every call renewing.

Logged `session_control`, whose outcomes are under [Decision log](../classification#decision-log).

## `session_leftovers.rs`

Stopping what a session leaves running once its row's last session ends, gated on `config.stop_session_processes` (default on): `commands::apply_departure` calls `on_session_end` where `left.remaining == 0`, the one place every ordinary end arrives — a `SessionEnd`, the reaper after an `exit`/Ctrl-D/closed tab or terminal, the idle close, an `/exit` through `POST /api/session/command` — and never a `/clear`, whose session goes on.

A dev server the deploy skill started is detached at birth, so it is found by the ports `dev_servers` recorded for the row (`DevServers::servers_of_row`) and its listener killed with its tree, after which the stop wakes the `dev_servers` worker (`DevServers::recheck`), which forgets the server and removes its tailnet front on that early pass where the server has already shut down, and at the next 15s pass where it is still closing after SIGTERM.
A project whose `.claude/dashboard.json` sets `dev_servers.action` to `keep` (`leftovers::keeps_dev_servers`, read from the server's own directory) has its servers spared, their processes too even where `Tracked` recorded them, and logged `kept`.

Where the terminal reports a server's session closed while the server still answers, the record is detached (`DevServers::detach`) rather than forgotten, kept or not, since that pass can run before the row's end, which finds the server by its record, and the front is removed only for a record seen to stop.
Anything else the agent started is orphaned once it exits, so `Tracked` keeps each live member pid's descendants from the liveness reaper's own process table (`liveness::process_table`, which `process_images` is built from), an entry kept while its agent is missing from the table and forgotten once the pid is no member; those still running the same image are killed after the end.
The kills run on their own thread, off the row lock.

The agent itself is left alone, and this process, its ancestors and its children are spared (`own_lineage`), since on Windows a deploy run by an agent starts the dashboard below it, which is also why a recorded process is killed alone rather than with `taskkill /T`.
A refused kill is a failure only where a fresh process table still shows that pid running the image it had before (`still_running`), or where that table cannot be read or the pid was never in the first, since a process that exits between the table read and its kill refuses the kill yet is stopped.
Logged `session_leftovers` with an `outcome` of `stopped`/`stop_failed`/`kept`/`none_left`/`unreadable`.

## `leftovers.rs`

Processes a session started that outlive it without staying its descendant, which `session_leftovers::Tracked` cannot see once their spawner exits: BlueStacks' adb server, 2026-11-29.
Each is tied to a row by the `CLAUDE_PID` it inherited (`proc_env`), matched against `History`, the row's past members as pid plus creation time recorded from the liveness reaper's tick (`note_members`), taking the member with that pid created latest before the process (`attribute`; a process with no `CLAUDE_PID` falls back to a session id exactly one row has held).

A project's rules live in `.claude/dashboard.json` (`rules_file`: the nearest one above the member's directory, else the repository root), `leftovers.rules` of `{image, args?, action: close|keep, show?, label?}`, first match deciding (`verdict`), `label` being what the session's line calls the process (else its image without the extension); the line names neither pids nor ports, a name once, entries split by a muted `·` (`agterm_wire::servers_line`).

A 15s worker scans, settles `Pending` processes against rules written since, and hands `dev_servers` the shown ones as `LocalDaemon`s for the session's agterm line and the sync push (`SyncPush::leftovers`), a line taking new processes only while its row is `Done`/`Idle` (`collects`) and otherwise only losing those that exit (`line_entries`, the listed set in memory), since a working session starts and ends many;
the dashboard's own hook (`setup::HOOK_SCRIPT_FILENAME` on the command line) and what runs under it are never related, since on an exit its `SessionEnd` outlives the agent (a Git Bash one measured hung for 10 hours after its python had exited), nor is a `conhost.exe`, which hosts another process's console, exits with it, and is parented to the console's creator rather than to the hook.

`session_leftovers::on_session_end` calls `at_end`: close-ruled processes are stopped, keep-ruled left, unruled recorded in `pending_leftovers.json` and put to the next session in that row by a message in its inbox as soon as one registers (`ask_pending`, from the worker), which starts a turn, so it asks its user at once and writes the rules; context handed over at `SessionStart` would wait for the user's first prompt.
The idle close and `/exit` through `POST /api/session/command` wait while a process is unruled (`hold_close`, which asks the running session with one inbox frame per session and set of processes, `ask`, whose record of each row's last question is kept in `leftover_asks.json` so a restart does not ask again); a `/clear` touches none of it.

An announced dev server's processes, its listeners with their children and the parents that started them (`served_pids`), are never judged by rule, since `session_leftovers` stops them by port, or, where the project's `dev_servers.action` is `keep` (`keeps_dev_servers`), spares them by design.
Past members are kept in `leftover_history.json` until unseen for 14 days.
Command lines go through `peer_message::header_safe` and a nonce fence.
An unreadable environment is never related.
Gated on `stop_session_processes`; logged `session_leftovers` with `stopped`/`stop_failed`/`kept`/`pending`/`unreadable`/`asked`/`ask_failed`.

## `proc_env.rs`

Another process's creation time, command line and the three session variables, `CLAUDE_PID`, `CLAUDE_CODE_SESSION_ID` and `AGTERM_SESSION_ID`, read from its PEB on Windows (native and WOW64) or `KERN_PROCARGS2` on macOS; `pick` keeps nothing else, since the block holds the session's messaging token.

## `subprocess.rs`

Running a helper program to completion or a deadline: the one spawn, drain and kill copy that `tailnet`, `agterm`, `caller`, `session_leftovers`, `publish_server` and the tmux adapter share, draining both pipes on threads while the child runs and setting `CREATE_NO_WINDOW` on Windows, since a console spawn from this GUI process otherwise flashes a window; `run_checked` is the entry for a caller that needs the run to succeed, answering its output or one string saying why not, built from `failure_text` (stderr, else stdout, where wsl.exe writes its own errors) and `RunFailure::describe`, which names the program and its timeout.
