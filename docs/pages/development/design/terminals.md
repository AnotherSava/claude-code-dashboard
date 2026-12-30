---
layout: default
title: Terminals
parent: Design notes
grand_parent: Development
nav_order: 3
---

Agents run in several terminals on two platforms, and each exposes different things. Everything the dashboard learns from a terminal or writes to one goes through one trait, so the code behind it names no terminal.

## The adapter seam

**Terminal-specific logic goes behind the `terminals::TerminalAdapter` seam, never beside it.**
There will be more terminals than the ones wired up now — agterm on macOS; Windows Terminal, the Windows console, agwinterm and the WSL tmux server on Windows — so anything this dashboard learns *from* a terminal belongs in an adapter method, and everything downstream must name no terminal at all.

### What an adapter answers

Each entry names what the dashboard asks a terminal and the methods that carry it:

- What the user did (`poll`/`watch` → `Observation`).
- What the terminal is showing (`sessions` → `TerminalSession`).
- What a surface displays versus what is actually in it (`front_readings` → `FrontReading`).
- Where a title write went (`attached_surface` → a `FrontReading::surface` key, asked from inside the write because that is the only moment the mapping is knowable, and defaulting to `None` on every terminal that hands out no handle for the surface rendering a tty).
- How a title reaches a tab (`can_write_title`/`write_title`, handed the pids that may own the session's terminal and the opaque `TitleLanding` the row's last write returned, and answering a `TitleWrite`: whether the title went in, the process it went through, the `attached_surface` answer asked from inside the write, and the landing a blank for a row whose agent has exited goes to first; the Windows adapter writes the console title every Windows terminal renders (`terminals::console`), the macOS adapter an OSC 0 escape to the session's tty (`terminals::tty`, compiled on every platform so a Windows check sees it), and Linux, having no adapter, writes no title).
- What a session's context line should say (`can_label`/`label_targets`/`write_label` → `LabelTarget`/`LabelWrite`, for a terminal whose sessions carry a field of their own beside the console title — agwinterm's context line on Windows, agterm's on macOS;
  a `LabelTarget` carries the session's title, which is what joins it to a row, its context and the budget a write is fitted to, as a `LabelBudget` naming the *unit* as well as the number, since agwinterm counts UTF-16 units and shows a longer write cut while agterm counts UTF-8 bytes and refuses one outright;
  `can_label` is asked separately because `label_targets`' `None` also means "could not look just now" and is retried, and it answers an `Option<bool>` of its own, `None` meaning "could not ask yet" — agterm's answer needs its control socket and at login the two start in no fixed order — which the labeller retries rather than reading as a terminal with no context line).
- How to end a session (`close_targets` listing the sessions that could be ended by title, which defaults to `label_targets` and differs only for a terminal that can close what it cannot label — the WSL tmux server holding the remote sessions that only the Mac's `⇄` tabs show, or nothing does — then `close_session`, with `can_close` saying statically whether it ever can so `idle_close` starts no worker where every close would be refused, addressed by a `CloseTarget::key` because a session is found for closing by the same title join it is labelled by — agterm closes the session and the agent with it, while a terminal whose tab only attaches to an agent hosted elsewhere, agwinterm's onto a WSL tmux pane, must end that agent too).
- How to type an allowlisted built-in command (`/clear`, `/exit`) into a session for `POST /api/session/command` (`type_command`, with `can_type_command` saying statically whether it ever can, addressed by a `CloseTarget::key` like a close;
  agwinterm and the tmux adapter type it through the same composer sequence their closes use, and agterm through `session text` and `session type` on the session's primary pane, refusing the session selected in the window in front, one under an overlay, and one whose primary pane no longer runs the agent;
  after `/exit`, agwinterm and agterm wait for the agent to leave and close the tab as their close does, since agterm's launch leaves a shell behind and agwinterm keeps an `[exited]` tab;
  an agterm pane whose command was `claude` itself leaves no shell, so it counts as gone once `tree` reports it running nothing (`foreground: null`, `agterm_wire::agent_gone`)).
- How to start one (`launch`, with `can_launch` saying statically whether it ever can, since it is asked on every start before the session is looked for, and `launch_unrealized`/`discard_launch` for a launch the terminal gave nothing to run in, addressed by the key `launch` returns; where the session opens is the adapter's business, so agterm's workspace placement lives in its adapter and `session_launcher` names no terminal; a `Launched` result also carries `hosted_name`, the name the claude repo's remote-session scripts attach to a session the terminal hosts, which unlike the key is not opaque because it rides a relay receipt to another machine).
- How to give a session started from here — for an agent, or by `POST /api/session/open` — or one a message from here reached, a tab where its user is (`attach_hosted`, with `can_attach_hosted`, opening a background tab on a hosted session by that name and answering `Attached::AlreadyOpen` instead where it can see a tab already attached — agterm a `⇄` tab running `attach.sh`, gated on `config.remote_attach_script`, after searching every window for an `attach.sh`/`cc-session.sh` argv naming it (`agterm_wire::attached_names`, the rule the claude repo's `skills/shared/remote_tab.py` defines as `remote_project` and its `pick-session.py` uses), and agwinterm a background `session.new` running `cc-session.sh <name> windows start` under WSL, gated on `config.remote_session_script`).
- On the holder's side which hosted session runs in a directory, by the name an attach takes and whether a terminal on another machine is attached to it (`hosted_session_of` → `HostedSession`, with `can_report_hosted`; the tmux adapter asks `cc-session.sh <dir> windows start name` for the names and lists tmux for the clients, so `sync::offer_tab` can ask the peer whose agent sent a message to open a tab through `POST /api/sync/attach`, and `http_server::place_started_tab` can send a `POST /api/session/open` start's tab to the machine watching the session that asked for it).
- How to show a session the dev servers started from it, or started from the other machine's session it renders behind a `⇄` badge, together with the leftover processes (`leftovers.rs`) that session started, named by label (`show_servers`, handed the `ports` and the `daemons` labels and clearing the line only where both are empty, with `can_show_servers`, addressed by the session's own environment address — `AGTERM_SESSION_ID` — which the announcing process carries to the dashboard, so unlike every other key on the seam the adapter did not mint it; it answers `ServersShown::NoSuchSession` as a finding rather than an error, since a closed session is knowledge and a failure to ask is retried; agterm writes its runtime-only `session info` line).
- Which sessions it could show them on (`server_targets` → `ServerTarget`, each session's environment address with the title that joins it to a row, which is how a `⇄` tab is found for a peer's servers, since nothing on this machine announced them; `None` is "could not look just now" and the last pass's tabs are kept; agterm's is its `label_targets` with each key's session half).
- How to tint a session's sidebar row (`can_tint`, answered like `can_label`, and `write_tint`, addressed by a label key, with each `LabelTarget` reporting its current `tint` and `attached_remote`, whether the session runs the claude repo's attach onto another machine's session, read off its foreground argv so a fresh `⇄` tab is known before its title names a row; agterm from 0.39.0, agwinterm wherever its fork serves `session.tint`, asked by a probe since its build numbers name no release; agwinterm paints only the name, so each `LabelTarget` says which parts its terminal paints (`TintSurfaces`) and `tints::plan` compares a wanted tint in that terminal's terms, so a `model` tint configured on the icon is not rewritten there every pass).
- How to nest a worker's sidebar row under its parent's (`can_nest`, answered like `can_tint`, and `nest_session`, handed a label key and the parent's key or `None` for top-level, with each `LabelTarget` reporting the key of the session it is a companion of as `parent`; agterm from 0.44.0, through `session move --parent`/`--top-level`, refusing a parent in another window before asking).

Another capability adds another method; it does not add a `#[cfg]` module beside the trait.

### Several terminals on one platform

Where one platform hosts sessions in more than one terminal, `terminals::Composite` presents them as one adapter, so no consumer learns there are several.
Each method has one stated rule:

- `sessions`, `front_readings`, `label_targets` and `close_targets` are the union of the children that answered, and `None` only when none did, so a child that does not answer restore leaves restore's retry gate where it was.
- `poll` concatenates.
- `watch` hands every child the sink.
- `attached_surface` takes the first answer.
- `prepare_reader` runs on every child.
- `stale_remedy` is the first child's own wording, else the generic one.
- `can_label` is `Some(true)` on any child that labels, `Some(false)` only once every child has answered, and `None` while one has not.
  `can_tint` and `can_nest` answer the same way.
- `can_close` is true when any child can close, and `can_type_command`, `can_launch`, `can_attach_hosted`, `can_report_hosted`, `can_show_servers` and `can_write_title` likewise.
- `write_label`, `write_tint`, `nest_session`, `close_session` and `type_command` route back to the child whose name the key carries, through one shared `child_for`.
  `nest_session` refuses a parent another child owns, and a `LabelTarget::parent` is prefixed like its key.
- `write_title`, `launch`, `attach_hosted`, `hosted_session_of` and `show_servers` go to the first child that can, in the order the set was built.
- `server_targets` asks that same first child that can show servers, so every address it lists is one that child's `show_servers` takes back.

A launch's key is prefixed like a label key.
Its `hosted_name` is not, since that name crosses machines, and neither is `show_servers`' session address, since the dashboard did not mint it.
Surface keys go out unprefixed, so each child must mint its own surface prefix (Windows Terminal's is `hwnd:`; agwinterm mints none).

### Vocabulary and verdicts

The vocabulary is the constraint that makes this hold: a session is named by `cwd` and `title` because every terminal has both, an observation carries an absolute instant rather than a duration, the slug of the terminal that made it (`Observation::terminal`, since under a composite the adapter's own name is the composite's, and the decision log has to say which sensor named nothing), and the facts that decide whether a person made it — for a departure, whether the switch can be placed in time at all (`Switch::Placed`, between an earliest and a latest bound, or `Switch::Unplaced` when two samples merely differ) and, if so, whether its surface was in front (`Front`), since when (`Since`) and the last input (`LastInput`);
for input, those foreground facts plus whether the session is still the live selection (`Selection`), since when, and whether an overlay covers it (`Cover`, all inside `InputFacts`);
and for both, what runs in the session (`Occupant`: the agent, a shell, another program, or unknown) and where its title came from (`Naming`: the session's own title, a name the terminal merely displays, or a label this dashboard placed).

An adapter reports these facts and never judges them, and a fact it cannot obtain is an explicit unknown state, never a sentinel.
The identifiers a terminal mints for itself (`FrontReading::surface`, `LabelTarget::key`, `CloseTarget::key`, the key `launch` returns) are documented opaque — callers may compare them for equality and do nothing else with them, beyond handing a key back to the methods that take it: a label key to `write_label`, `write_tint` and `nest_session` (with a `LabelTarget::parent` as the parent), a close key to `close_session` and `type_command`, and a launch key to `launch_unrealized`/`discard_launch`.

Two things are deliberately **not** on the seam: *when* to ask, which lives in the consumer so a new adapter inherits the existing policy rather than re-deciding it, and the *verdicts*, which are pure functions over the vocabulary (`departure_stamp`, `read_front`, `labels::plan`, and `person_verdict`, which decides from an observation's facts whether a person reading the session made it, with `SWITCH_INPUT_WINDOW_MS`/`ACTIVATION_MS`/`SWITCH_RELEASE_MS` defined once beside it) so they are tested once for every terminal.

The staleness check is the cautionary case: it was first written as a `#[cfg(windows)]` module reaching into the Windows adapter's internals and called by name from `terminal_title::sync`, and it worked — which is exactly why the mistake is worth naming, because it silently turned "add a terminal" into "rewrite the caller".

## `terminal_title.rs`

Mirrors each session's status onto its terminal tab title as `<colored circle> <name>`, with a `[N%]` context-usage suffix appended by the pure `build_title` once the session crosses `config.terminal_title_context_percent` (default 50; reuses `notifications::context_percent`, so the number tracks the token counter and falls off on a new task/`/clear`);
the title target is resolved by the managed `session_registry::SessionRegistry` (see [Sessions and processes](sessions-and-processes)), with the hook's `console_pids` ancestor chain kept only as the fallback for a row the registry cannot place;
the two are never mixed — once the registry names a pid it is the *sole* candidate, since falling through to the chain after a failed write is exactly how one agent's status reaches another's tab — and `sync` — called inside `commands::emit_sessions_updated`, which every state transition already flows through — pushes the title through the adapter's `write_title` (a title's landing is passed back unprefixed under a composite, since one child writes).

Windows (`terminals::console`): the FreeConsole→AttachConsole→SetConsoleTitleW dance, candidates tried far-to-near because hooks are spawned CREATE_NO_WINDOW into a fresh *invisible* console — the transient near-end pids hold that console while the far end fails attach (GUI ancestors) until the first success lands on the user's real terminal (GetConsoleWindow can't discriminate instead: conPTY consoles report no window on current Win11).
macOS (`terminals::tty`): resolve a candidate's controlling tty via `ps -o tty=` and write an OSC 0 escape to `/dev/ttysNNN`, near-to-far since dead transients fail the lookup and Claude's detached hook-side children report no tty, leaving Claude Code itself — the chain's bound — as the tty-bearing candidate.

Successive pid reports are intersected so per-hook transient cmd/python pids drop out and only long-lived ones (Claude itself, the user's shell) survive pid reuse; gated by the `terminal_titles` config toggle, and blank-title cleanup on session disappearance is centralized in `sync` rather than at the Clear call site, and skips a row inside a `/clear` gap (absent while `Members::has_members` holds), since ConPTY drops a title that repeats the one before a blank, so blanking `⚫ claude` and rewriting it on the `SessionStart` left an agwinterm tab untitled and unjoinable by `labels` and `idle_close`.

A write that fails — no candidate would attach, or one attached and refused the title — is not left for the next state change, which for an idle session can be hours: `sync` counts consecutive failures per row (`TerminalTitles::failures`) and the pure `next_retry` asks a background thread (`retry_worker`) for a bare `sync` over a fresh `commands::display_snapshot_versioned` ticket after a doubling 1s→60s delay (`retry_delay`), so the retry is ordered against every emit by the same seq gate and, not being an emit, repaints no frontend and pokes no sync pusher; after `MAX_RETRIES` (10, about five minutes) it logs a `warn` and only the next state change tries again.

On Windows `with_console` returns each candidate's `AttachConsole` refusal with its Win32 error, logged at debug as `console attach refused`, and every `terminal title written` line carries the `chat_id`.

## `terminals/labels.rs`

Writes each row's task (`AgentSession::shown_task`, never the status label, collapsed to one line by `labels::one_line` and cut to the budget the terminal reports by `labels::fit`) into a terminal's own per-session context line — agwinterm's on Windows and agterm's on macOS.
A synced row is labelled too, onto the `⇄` tab rendering it: the far dashboard cannot reach this terminal, so `DesiredLabel::remote` rows (one per name `attention::remote_names` gives the row) are matched only against a badged title and local rows only against an unbadged one, and both emits hand the labeller the full snapshot through `terminal_title::request_labels`, since a push changes a synced row's task without any title write.

The budget carries its unit (`terminals::LabelBudget`) because the two terminals disagree about more than the number: agwinterm's 200 UTF-16 units are a display cap and a longer write is shown cut, while agterm's 256 UTF-8 bytes are enforced and an over-long write is refused outright with the previous context left standing — and `labels::pass` abandons the rest of its pass on the first `Err`, so one row fitted in the wrong unit would starve every row planned after it on a 10s retry loop.
`labels::fit` dispatches to `fit_utf16` or `fit_utf8` on that unit.

Names are not written: each terminal's own label follows a pane's program title — agwinterm's the focused pane's, agterm's the primary pane's whichever has focus — which for an agent is the console title `terminal_title::sync` already writes.
`terminal_title::request_labels`, called from both emits with no seq gate of its own (titles off hands over the empty set), hands the rows into a latest-wins slot that keeps only the newest seq, and never waits, since a write is a cross-process call.

A worker thread, started only where `TerminalAdapter::can_label` answers `Some(true)` — asked on that thread and never in `setup`, since agterm's answer costs a subprocess that at login must be retried (`CAN_LABEL_RETRY` 3s, `CAN_LABEL_ATTEMPTS` 20, `session_restore`'s shape and its reason), and blocking the main thread there is the `commands::emit_sessions_updated` deadlock — debounces 200ms from the latest request (capped at 1s, except that a request which dropped a row still gets its whole 200ms, so a `/clear` late in a busy stretch is never read between its removal and its recreation), skips the read while the set is unchanged until a 15s resync (10s after a failed pass), and runs the pure `plan` against the terminal's live reading.

`plan` joins a session to a row by its title, the string this dashboard wrote, through `terminal_title::title_names`, the rule `attention::resolve_row` uses too: the longest label wins, a draw between identically labelled rows declines `same_label`, and a row two sessions' titles name declines `shared_title`;
on agwinterm a session whose focused pane is a shell beside the agent carries that shell's title and is not joined, while agterm reports the primary pane's title whatever has focus, a session whose agent has exited (`LabelTarget::agent_gone`) is joined by no title (`LabelTarget::join_title`, which the default `close_targets` passes on, so `labels::session_of` skips it too), since a dead agent's last title stays on the shell left behind wherever no blank reached it (the agterm adapter writes a blank as one space, `agterm_wire::title_to_write`, because agterm 0.48.0 ignores an empty OSC 0), and no directory is consulted.

A labelled session's context is the row's, written over whatever it holds with the replaced value logged, and cleared where the row has no task.
A session no row claims has its context cleared only where it is ours: its title is one of this dashboard's naming no live row, a draw, or a shared row; or its context still reads exactly what this process wrote there (`labels::Placed`, by key, in memory, taking in a context found already in place) for a row that has since left, which reaches a session whose title was blanked with its row and every session when `terminal_titles` goes off.

A context on a session whose title is not ours and which this process did not write is never touched, so a context a previous process wrote on a session whose title has since stopped being ours stays until the user clears it; an exited agent's tab counts as such a session whatever title it shows, so one whose agent exited while the dashboard was down, or that shows a row another tab is live on, keeps its context and tint.

## `terminals/tints.rs`

Each session's sidebar-row tint, from this machine's `config.tab_tints`, folded through each target's `TintSurfaces` before it is compared or written, since agwinterm paints only the name, run inside the label worker's pass on the targets it already read and through its `labels::join`: a row whose `AgentSession::model` is off the default takes `model`, else a `⇄` tab takes `remote`, else a claimed agent tab is cleared unless its row's model is not known yet (a restored or just-cleared row), which leaves a model tint standing, and an unclaimed tab only where its title is ours (never an exited agent's tab, whose title joins nothing) or it still shows the tint this process wrote for a row that has left, the withdraw rule `labels::Claim::ours_to_clear` decides for contexts and tints alike;
a row the join declines claims no tab, so a shared row's tabs lose the model tint while the overlap lasts.

`remote` defaults to the gray the claude repo's `attach.sh` sets.
The default is `env.ANTHROPIC_MODEL` in Claude Code's user `settings.json`, read every pass, matched as a substring of the model id; where it cannot be read nothing is written (`no_default`).
The model reaches a row from `SessionStart`'s optional `model`, from `PostModelSwitch` (`AdapterOutput::ModelSwitched` → `AppState::set_model`, main member only, logged `model_switch`) and from the transcript watcher, and rides sync on the row, so a `⇄` tab is tinted here from the other machine's hooks.

A failed tint write ends the tint half of the pass, never the labels'; `labels::poke` asks for a reading after `attach_started` opens a tab, and when agterm's selection watch (`AgtermAdapter::watch`) sees a window's state-file write add a session, which writes a hand-opened `⇄` tab's remote tint at once while its context waits for the badged title and the next resync.
Logged `tint_write` (with `why` of `model`/`remote`/`clear`/`withdraw`) and `tint_pass`.

## `terminals/nesting.rs`

Moves a worker's tab under its parent's tab, `AgentSession::worker_of` on the `DesiredLabel`, run inside the label worker's pass after the tints on the targets it read and through its `labels::join`: a claimed worker tab that is top-level with no companions of its own goes under its parent row's claimed top-level tab, local or `⇄`;
a tab this process nested goes top-level again once its parent tab carries no title of ours (`Claim::Foreign`: the parent's agent exited, its tab joining by no title whatever title agterm kept on it (`LabelTarget::join_title`), or the attach ended), and stays through a `/clear` gap, whose title is ours naming no row;
a user's placement is never moved, and a refused pair is not asked again while the process runs.

Because agterm's plain `session close` ends a parent's companions with it, every agterm close, the idle close's and the one after `/exit`, re-reads the tree and refuses a session with companions (`agterm_wire::companions_refusal`), so a parent going CLEAN never ends a worker nested under it.
Logged `nest_write` and `nest_pass`.

## `terminals/composite.rs`

`Composite`, what `for_platform` returns on Windows: `[WindowsAdapter, AgwintermAdapter, TmuxAdapter]` under the `windows` slug, so the lines every existing consumer logs keep it; the combining rules are in the adapter seam section, and the union rule is what leaves restore unchanged when agwinterm answers `None` to `sessions`.

## `terminals/composer.rs`

Where Claude Code's composer sits on a pane's rows, `composer_in`, and the sequence that types an allowlisted `composer::Command` into it (`/clear`, `/exit`, the enum a new typed command is added to), `type_command`, which types only into an empty composer and presses Enter as a separate write once the composer reads back exactly the command, shared by every adapter that types, each reading the pane its own way with faint runs already dropped;
and the wait after `/exit`, `wait_for_exit`, which looks through a terminal's probe every `EXIT_POLL` until the session or the agent is gone (`ExitSeen`) or `EXIT_WAIT` (30s) passes (`ExitTimeout`), and `close_after_exit` over it, which closes the session a terminal's tab keeps after its agent exits and words the timeout once, used by agterm's and agwinterm's `/exit`, while the tmux close calls `wait_for_exit` alone since its session ends with the agent.

## `agterm.rs`

Transport for agterm's `agtermctl` control socket — the binary lookup, the 2s kill timeout and the JSON envelope, the spawn itself going through the shared `subprocess::run`, called only by `terminals::agterm`, which keeps one binary lookup and one timeout; compiled for macOS and for tests by a module gate, with the transport itself gated to macOS item by item, since there is no Windows counterpart branch to keep compiling and so no `#[cfg(not(macos))]` stub of the kind a macOS `cargo test` never exercises.

`agtermctl_checked` is the second entry point, for the caller that owes a reason rather than a `None`: `agtermctl` collapses a spawn failure, the kill, a non-zero exit and an explicit `ok: false` into one `None` and drops stderr, which is right for a caller that acts on an answer or gives up and wrong for `write_label` and `close_session`, whose `Err` is printed on the `label_write` and `idle_close` lines — so a refusal arrives as agterm's own sentence (`context must be at most 256 UTF-8 bytes`) rather than as a failure with nothing saying which, and no second copy of agterm's rules is kept here.
agterm answers a refusal with exit 0 and `{"ok":false,"error":"…"}` on stdout, so the envelope is read before the exit status is judged.

## `terminals/agterm_wire.rs`

Agterm's `session context` protocol, plus the `session close` argv and `close_refusal`, and for a typed command the `session text`/`session type` argv (`text_argv`/`type_argv`), `composer_text`, `typing_refusal` and `agent_gone`, and for row tints the `session tint` argv (`tint_argv`), the `⇄`-tab test on a session's foreground argv (`attached_name`, the per-node half of `attached_names`) and `TINT_SINCE` (0.39.0, which `can_tint` gates on), as pure functions, compiled for tests on every platform like its agwinterm sibling: the argv each write takes, the `LabelTarget`s a window's `tree` reports, and the release that first served the verb.

Three things in it were measured against the running 0.34.0 rather than read off the Swift, because the source does not imply them — the `--` terminator must come after every option, since a context beginning with `-` is otherwise parsed as a flag and a `--` placed before the options makes `--target` positional; the 256-byte budget is enforced rather than advisory; and an empty text is a refusal (`context must not be empty (use --clear to remove it)`) so a clear is only ever `--clear`.
`CONTEXT_SINCE` is 0.26.0, which `AgtermAdapter::can_label` gates on rather than probing the verb, since 0.25.0 answers `unexpected arguments: 'context'` and a failed write would put that on a log line once per start.

## `terminals/agwinterm.rs`

Agwinterm's control pipe, Windows only: `window.list`, then `tree` per open window, then `session context` and `session context --clear`, and for `idle_close` `session text --styles`, `session type` and `session close`, addressed by window and session id, and for `attach_hosted` a targetless `session new`, and for row tints `session.tint` with the colour alone, agwinterm painting only the name, asked first by a probe whose colour no build accepts, so a build without the verb answers `unknown command` and any other refusal means it serves it.
Joining a session to a row needs the `tree`'s `title`, a field of the fork build; stock agwinterm reports none, so nothing is joined and nothing is written.

Connection state lives on the adapter instance: the label worker, `idle_close` and the attention sensor each keep a long-lived one, while a tab attach and a `POST /api/session/command` open one for that call.
The attention sensor asks `window.list` for the window in front and `tree` for whether a session is the live selection, covered by an overlay, or nothing but an idle shell, and for its title (`agwinterm_wire::view_of`), the shell check since a shell left in a pane after its agent exited keeps the agent's last title.
The pipe is opened for overlapped I/O and every read and write waits on its own event for what is left of its deadline — 3s for reads, 17s for writes, above agwinterm's own 15s UI-queue refusal — and is cancelled past it: agwinterm's pipe has no buffer, so a plain write blocks for as long as a frozen agwinterm stays frozen.

A reply line is capped at 4MB, `ERROR_PIPE_BUSY` is waited out with `WaitNamedPipeW` before anything counts as unreachable, and a failed connect backs off 10s.
The `ping` reply must start `agwinterm ` or the link is `bad_identity`, since the pipe takes the default ACL.
`sessions` answers `None` on purpose: restore brings back only a session Claude Code's registry vouches for, the console adapter already reads each of those titles from the session's own console, and the `tree`'s title is that same console title forwarded, so answering would add only a second, possibly older copy.

Attention comes from the per-window state file rather than the pipe, the only place a session switch is an edge: `watch` diffs each file's `ActiveId` (a Ctrl+Tab preview is `ActiveId != Mru[0]`), names the session left by its own title alone — the `tree`'s `title`, the focused pane's program title, asked when the departure is reported, which for an agent is the console title this dashboard writes, forwarded through WSL and tmux, and so reported as `Naming::OwnTitle` — never by its directory or by the file's `Name`, which a custom name fills, so only a title this dashboard wrote can name a row and a session the tree gives no title names none, and reports with each departure, for `terminals::person_verdict` to judge, whether a library window of this instance (class `AgwintermWin32` *and* caption equal to the app id, which excludes the quick terminal and another build) holds the foreground and is the window `window.list` marks active (asked live because the `windows.json` index saves through the same settling writer;
a pipe that does not answer is `Front::Unknown`, never a scripted switch), since when the foreground hook saw it take the foreground (never seeded at start), and the desktop's input clock.

A session whose profile root is no shell agwinterm recognizes (`profiles.json`, a WSL profile for one) reads busy whatever runs in it, so it is reported as an unknown occupant (`unrecognized_root`), which the verdict does not ask of a row named by the session's own title, so an agent under WSL and tmux is credited while an idle shell is still refused (`bare_shell`).

A departure carries two instants: `at_ms`, the earliest the switch can have been, what the row is marked read at and what the verdict's activation rule reads (the write less agwinterm's 200ms settle, floored to the start of a held rename seen arriving more than `STALL_MS` late, and never later than the newest moment the old selection was known live, which covers a save agwinterm dropped when its rename failed), and `switched_ms`, where the write places it, which the input rule reads since late refuses more there; facts read more than a settle and a stall after it are reported unknown.

`check_activations` asks the pipe `ACTIVATION_MS` after each activation whether the window's file still matches its live selection: a match moves the tracking's `seen_ms` past the activation, so the first switch after the user comes back is not taken for the click that brought the window forward, and a mismatch forgets the tracking, so a dropped save's late write departs nothing.
The input observation `poll` makes is named the same way and carries whether `tree` confirms the file's selection is live (a file behind it is forgotten, so its late write is a first sighting), since when it has been selected, and whether an overlay covers it, which the verdict refuses as `selection_lagging`, `switch_input` and `covered`; the scratch cover is not in the tree.

Reading a file while agwinterm renames over it costs agwinterm that save, which only agwinterm can fix, so a pass opens an unchanged file only for its metadata.

## `terminals/agwinterm_state.rs`

The state-file rules of `terminals/agwinterm.rs` as pure functions, compiled for tests on every platform.

## `terminals/agwinterm_wire.rs`

Agwinterm's control-pipe protocol as pure functions, compiled for tests on every platform: request lines, reply/window/tree parsing, `typing_pane` (the refusals every typed command keeps: the frontmost window's selection, an overlay, a focused pane that is a bare shell or has exited), `close_pane` (which adds to `typing_pane`'s the refusals that keep a close's keystrokes off anything but a CLEAN agent's composer, and off a split whose other pane is busy), `composer_text` (what a pane's Claude Code composer holds, faint placeholder runs excluded, and so is the `│`/`┘` edge and `·` fill tmux draws past its window while a smaller client, the Mac's, is attached too, cut from every row before the rules are matched), `session_node` and `agent_gone`, and `CONTEXT_MAX_UTF16`, agwinterm's 200-unit `SessionContexts.MaxLength`, the budget `labels::fit_utf16` cuts a context to, so a long task is shortened rather than refused, and the `session.tint` request (`tint_req`), its probe (`tint_probe_req`) and the probe's reading (`tint_probe_refusal`);
a tree node's `tint`/`tintOn` is read by `Tint::from_node` in `terminals/mod.rs`, which agterm's tree parse shares, agterm reporting `tintOn` as an array and agwinterm as one string.

## `terminals/tmux.rs` and `terminals/tmux_wire.rs`

The WSL tmux server holding the claude repo's remote sessions, Windows only, as an adapter that answers `close_targets` and `close_session`, and `can_launch`/`launch` where `remote_session_script` is set (see `session_launcher.rs`), the launch's `hosted_name` being the project name `cc-session.sh … detach` prints (`tmux_wire::hosted_name`), and `type_command` for `POST /api/session/command`, refused by `tmux_wire::command_refusal`, and `can_report_hosted`/`hosted_session_of` where `remote_session_script` is set, asking `cc-session.sh <dir> windows start name` for the project and tmux session names (`tmux_wire::parse_name`, a directory the script refuses being no hosted session through `tmux_wire::not_a_project`) and the tmux list for whether a client on another machine watches it (`tmux_wire::hosted`), for `sync::offer_tab` and `sync::watched_elsewhere`, and nothing else.

A remote session can run with no terminal on this machine attached, the Mac's `⇄` tab having started it, and then neither agwinterm nor Windows Terminal has it to close, so without this adapter `idle_close` logs `no_session` and the CLEAN agent runs on.
tmux holds the console title this dashboard writes as the pane title, so `wsl.exe -e sh -c tmux_wire::LIST_SCRIPT` lists each session's pane titles and each client's machine, read from the `REMOTE_SESSION_ORIGIN` the claude repo's attach scripts export into the client's environment;
a session with a client recorded `windows`, or one recorded nothing, is left out, since agwinterm lists it under the same title and two sessions naming one row make the join refuse it (`shared_title`).

The close re-lists, refuses a session a terminal here has since attached to, one whose pane title no longer reads this machine's CLEAN glyph (`terminal_title::shows_clean_here`), or one holding more than one pane, reads the composer from `capture-pane -e` (`tmux_wire::plain_lines`, faint runs dropped, the shared `terminals::composer::composer_in` rule), types `/exit` with `send-keys -l`, presses Enter once the composer reads exactly that, and waits for `has-session` to report the session gone; the Mac's `attach.sh` then exits 0 and closes its own tab.

A Mac asleep or with its ssh dropped at close time misses that exit and reconnects on waking, and what stops the reconnect recreating the session is the clean exit itself: claude exiting 0 in a session pane writes the claude repo's `ended/<session>` marker, and a reconnect (`cc-session.sh … resume`) that finds it exits rather than creating, so the close must end the agent through `/exit`, never `tmux kill-session`, whose non-zero exit writes no marker.
The default distro only.
Every spawn goes through `subprocess::run`, the one spawn-drain-kill copy, which also sets `CREATE_NO_WINDOW`.

## `terminals/snapshot_watch.rs` and `terminals/window_files.rs`

The directory watch and the per-window bookkeeping agterm and agwinterm share: watch the directory, wait for it to exist and re-arm when it is replaced, read and step only files whose write time moved, oldest first, stand a window down once on an unknown shape, forget closed windows, re-arm a watch whose directory listing moved with no event, since notify's Windows backend unwatches silently on an unexpected error, and treat each re-arm as a first sighting.
