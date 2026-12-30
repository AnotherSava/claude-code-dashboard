---
layout: default
title: Attention
parent: Design notes
grand_parent: Development
nav_order: 4
---

A finished session needs you only until you have read it. The attention sensor watches which sessions you look at in the terminal, dims the ones you have read, and catches tabs whose title no longer follows their session.

## `attention.rs` and `terminals/stale_check.rs`

Per-session attention: which finished sessions the user has actually **looked at**.
The axis `notifications`' `afk_window_ms` structurally cannot reach — `idle.rs` measures input across the whole desktop, so it reads "at the desk, don't ping" while the user types in a *different* session, and "away" the moment they step out after reading a result; neither answer is about the row being judged, at any value of the window.

**`Done` means "a turn ended here"**, read or not, and is also where every absence of evidence lands;
**`Idle` means CLEAN**, a confirmed claim that nothing is left to come back to, settable only on positive evidence (`SessionStart` `clear`/`startup`, a `resume` whose restored dialog ends at a `BoundaryKind::Clear` separator, a clean peer pull, or `session_restore` reading back the `⚫` this dashboard wrote, confirmed by the registry reporting the session idle, or busy with no prompt in its transcript since it went busy, or replaying the `SessionStart` of a session that started while the dashboard was down, that the registry reports idle, and whose row's persisted dialog ends at a `/clear` or, with no persisted dialog, whose session id was never seen) and never as a fallback.

Read-ness rides beside the status as `AgentSession::read` — a paler pill, and `⚪` rather than `🟢` on the tab.
The stamp is `commands::stamp_read`, applied by `commands::display_snapshot` (= `resolved_snapshot` + the stamp) and **not** by `resolved_snapshot` itself, which is what `/api/agents` reads and is the split that keeps that route honest: something asking what this machine's agents are doing must not be told whether a human here has looked at their screen.

### The verdict on the sync push

**The verdict does cross one wire — the sync push, and only as a verdict.**
`SessionSync::attended` carries `s.attention() == Seen` (gated on the sender's own `attention_tracking`, read at push time because `session_restore` re-stamps `attended_at` off a `⚪` tab with no gate of its own), and `sync::ingest` stores it on the remote row's `read` verbatim, like every other field the sender owns.

The *receiver's* `attention_tracking` is a display preference, so both its arms live on the display path (`display_snapshot` → `stamp_read` when on, `commands::forget_read` when off) — gating it at the door in `ingest` was built and then moved, because a push already in flight carries a config snapshot read before the switch moved and re-added a verdict the teardown had just cleared, uncorrected until the next heartbeat; level-triggered at the display there is no window, and `clear_all_attention` clears a synced row's `attended_at` — this machine's own observation, wherever it was made — while leaving its pushed `read`, which the origin would re-advertise on its next push anyway.

So `stamp_read` keeps skipping remote rows, and that skip is now what makes them work rather than what withholds them: a remote row arrives already decided.

**Shipping the verdict rather than `attended_at` is the whole correctness argument, and the first cut had it wrong.**
A receiver handed the raw stamp has to re-derive `attention()` against `content_at`, whose second term reduces over the row's *dialog* — and the push strips the dialog, so the receiver's copy lags by construction while a pull is outstanding; it would then read `Seen` for an answer the origin still calls unread, hiding unread work, which is the one direction this feature refuses.
Five review lenses found that independently.
The origin computes it from its own full dialog, so there is one verdict, one clock, and no term the receiver can contribute.

The push's wholesale replace is what makes it need no bookkeeping either: a withdrawn verdict (a fresh turn, the sender's teardown, its switch going off) simply arrives as `false` on the next cycle, with no merge and no max — a max over the two copies was designed, reviewed and rejected, because it makes the receiver hold a value the single writer never agreed to and leaves the sender's teardown unable to reach it.

### Reading a synced row here

**The reverse direction exists too, and the premise that it could not was wrong.**
"Reading happens in the terminal, which is always the origin's" is false on this setup: agterm on the Mac carries a `remote` workspace whose tabs are `ssh -t <user>@<host> wsl … cc-session.sh <project> mac`, so the other machine's agents are rendered in tabs *here*, the sensor polls and watches them like any other, and leaving one is this machine's observation to make.

Three things dropped it, each defensible where it was aimed and all three wrong for this case: `parse_title` refused the title outright because the leading token was `⇄` rather than a glyph; `resolve_row` considered local rows only; and `person_verdict` refused `Occupant::Other`, which is what `agterm_facts::occupant` correctly reports for an `ssh` foreground (there is a test pinning that exact argv).
The first of those is the **user's own guard**, from `claude/remote-session`, whose README says the badge and the `/` cwd exist "to keep the Mac's own dashboard from taking the tab for one of its sessions" — a real hazard, since both machines hold a `claude` and an `ai-dashboard` row.

Its purpose is narrower than its effect: it stops the tab being claimed for a *local* row, and the badge is precisely the token that says which half of the rows it does belong to.

So `terminal_title::REMOTE_BADGE` is now parsed onto `TitleReading::remote` (read-only — `build_title` has no arm for it, pinned by `the_remote_badge_is_read_and_never_written`), `title_names` takes the scope as a parameter so every call site states which half it means (`session_restore` and `shared_label` refuse a badged title, each for its own reason, and `terminals::labels` matches one against synced rows alone), `resolve_row` answers the badged case **first**, against synced rows only (`attention::remote_labels` offers each one both its de-namespaced id and its local display name, since the title carries the *origin's* display name, delivered as `SessionSync::origin_label` onto `AgentSession::origin_label` because a per-machine rename is not derivable here — a row renamed on one machine and not the other matches through whichever they agree on, each name offered once so one row never competes with itself, which is what keeps a draw meaning two rows) and with **no cwd fallback** for a badged title that parses, since the attach picker opens such a tab in `/` and a hand-started one reports *this* machine's copy of the project (a badged title carrying no status still reaches the cwd, as it always did — `person_verdict` refuses it there, the occupant being the `ssh`).

`NamedBy::RemoteTitle` carries that through to `person_verdict`, which admits `Occupant::Other` under it alone — the agent is at the far end of the transport rather than gone from in front of it — while `Shell` stays refused, which is the original rule's reach kept exactly: once the ssh exits the tab drops to a local prompt with the last title still on it.
The stamp is `AppState::mark_remote_attended`, and **the instant it takes is not the one it stamps**: a synced row's `content_at` is the origin's clock, so what is recorded is the row's own `content_at`, read under the lock that writes it — a value the origin minted, needing no clock agreement, the technique `restore_row` already uses.

Taking no instant at all was the first cut and was a real bug a review round caught before it was committed: stamping `content_at` satisfies `attention()` by construction, so the comparison that *is* the local path's recency test became a tautology and any observation credited the row however stale.

Stale ones are the normal case rather than an edge — `terminals::agterm` mints an input instant as `now - idle` from the **desktop-wide** idle clock, so typing once into a tab and walking away with the terminal in front re-offers that frozen instant every tick (measured in this machine's log: 132 credited input observations, median age 186s, max 594s, all harmless only because the comparison discarded them), and the credit would then have propagated through `report_attention` to revoke the origin's Telegram ping for an answer nobody read.

So the test moved rather than disappearing: `AgentSession::content_seen_at` records, on *this* machine's clock, when this device last saw that row's `content_at` rise (written by `sync::ingest` and `sync::store_pulled_dialog`, the only two paths that can raise it, and carried across the metadata replace like `attended_at`), and an observation older than that arrival is refused — both sides on one clock while the stamped value stays the origin's, with an unrecorded arrival refusing too.
Erring early falls out twice: arrival is necessarily later than production, and this device's dialog copy lags the origin's while a pull is outstanding, so the watermark recorded is at most the origin's and the rest of the turn un-reads the row when it lands.

`ingest` carries `attended_at` across the metadata replace exactly as it carries `dialog`, or the next push 300ms later would wipe it and the pill would flicker.
`commands::stamp_read` then ORs the two halves for a synced row (`s.read || s.attention() == Seen`) and never recomputes the pushed one.
The report back is `POST /api/sync/attention` (`sync::report_attention` → `post_attention`), **the first sync route that writes a local row** — the field `notifications::reconcile` revokes Telegram messages on — so the reported watermark is clamped at the row's own `content_at` (`AppState::content_at_of`), without which `mark_attended`'s forward-only stamp would let one bad value mark a row read for every turn it ever has.

It is fire-and-forget with no retry: a lost report leaves that row showing on the origin, and a retry would need a per-row record of what the far side had taken, which is the stale-watermark guess this protocol removed everywhere else.
Logged `attention_seen` with `source = "peer_read"` and `attention_peer` on the receiving side.
The route count in `guard_covers_every_route` moved 5 → 6.
Reading a synced row through its **history window** here works too, and for free rather than by design: `commands::open_history` already called `observe` with the row's id, which now falls through to the remote path, so the dwell stamps and reports exactly as a tab departure does.

`clear_all_attention` sweeps `attended_at` on synced rows as well as local ones — it is this machine's own observation wherever it was made — while the origin's pushed `read` stays, since the next push would re-advertise it anyway and `commands::forget_read` is what declines to draw it.

### What the notifier does with it

The **notifier reads the same verdict, but as a verdict and not as a status**: `notifications::reconcile` takes `attention_tracking` and computes its own `read` predicate, deliberately *not* calling `stamp_read` on its snapshot.
A verdict must not become a status here, because `idle` is a user-settable rule key (`status_key`, documented in `settings.md`): a configured `states.idle` would then fire *because* the user read the row, so the feature would create the ping it exists to withhold.

What it buys under the shipped defaults is **revocation**, not suppression — `done` is AFK-only and `fire_reason`'s second term (`idle >= time_in_state`) already declines a read row on its own, permanently, since an attention stamp trails real desktop input at or after the row entered `Done`, so `idle` can never overtake time-in-state for a row that was read (pinned by `the_afk_window_already_declines_a_read_row_without_the_verdict`).
A ping that fired while the user was away is deleted when they come back and read the session, instead of sitting on the phone until the agent moves on; the suppression half is the operative one only under `high_alert` or a configured `done.reaction_window_ms`.

The notifier's `read` is also **stricter than the display's**: it additionally requires the turn's reply to be on the row (`AgentSession::reply_arrived`): either the state was settled with its text complete (`reply_complete`: set by `AppState::note_final_reply` where the dialog already held the `Stop`'s `last_assistant_message` as the turn's reply, the usual order, in which nothing later moves `content_at`, the payload read through `adapters::claude::final_reply` and the stored reply through `stored_assistant_text` under one canary template, and where the event settled with no text to come, a `Stop` carrying no final text or a `SessionStart`, an auto-compact's (`source == "compact"`) inside a running turn included, although that turn's text is still to come, so until the watcher promotes the row back to `Working` a read can dismiss its `Done` ping and the arriving text re-raise it;
and by `revert_cancelled_turn`, `hand_over` and `settle_stale_waiting`, which settle a row with no reply still to come), or `content_at() > state_entered_at`, because `Stop` can settle a row `Done` before Claude Code flushes the reply (about one turn in seven), and a read landing in that gap is undone the moment the text arrives — the widget absorbs that by correcting itself on the next emit, while here it would delete a delivered message and then send a second one.

None of this widens what reaches the notifier: it reads `attended_at`, an `AppState` field, so the emit-time stamps (`canary`, `name_shared_by`) still cannot raise an alert, which is why `terminal_stale_at` still has to live in `AppState`.
Deriving it at display time rather than writing `Idle` into `AppState` buys two more things: `state_entered_at` is untouched, so the row keeps counting from when the agent finished rather than restarting from when it was read; and the display needs no machinery for either order: where the reply is written before `Stop`, as in most turns, a read after the `Stop` has seen it, and where it is written after, a read landing in the gap is undone for free the moment the text moves `content_at` past the stamp.

### How the verdict is derived

The verdict itself is `state::Attention` (`Moot`/`Pending`/`Seen`), derived by `AgentSession::attention` from `attended_at` compared against `content_at()` — the later of `state_entered_at` and the newest Assistant dialog timestamp.
That second term is what makes the whole thing reset-free: `Stop` can settle a row `Done` *before* Claude Code flushes the final reply (about one turn in seven) and `apply_text_entries` bumps only `updated`, so without it a read landing in that gap would count as having seen text that had not arrived.
Both terms move forward on their own, so a new turn re-raises attention with **no** attention-clearing code anywhere in the hook path, the watcher, the reaper or the sync ingest.

`attended_at` is `#[serde(skip)]` (this machine's observation of this keyboard, never on the wire or on disk, mirroring `status_before_working`) and `state::Attention` itself is not serialized either — the derived `AgentSession::read` bool is the only form of the verdict any consumer sees, which is what keeps one fact in one field; the single wire it crosses is `SessionSync::attended`.

### The terminal half

**The terminal half sits behind an adapter** (`terminals::TerminalAdapter`), because each terminal answers from somewhere else entirely: Windows Terminal from a window caption, a console object and UI Automation, agwinterm from its control pipe and a per-window state file, and agterm on macOS from a control socket and a state file.
The seam's methods are listed in [Terminals](terminals); the two this page is about return `terminals::Observation`s (what the user did) and the terminal's current `TerminalSession`s (what it is showing, for `session_restore`).

It is narrow on purpose: a session is named by `cwd` and `title` (every terminal has both, and a window id or pane handle would not survive the next adapter), and an observation carries an **absolute instant** rather than "just now" or a duration — converting a terminal's or the desktop's idle *duration* into an instant is the *adapter's* job, and that is exactly why the tick rate does not affect correctness, only how fast the pill catches up.
Everything after the seam — `attention::resolve_row`, the verdict, `observe`, the decision log, the emit — names no terminal.

### Naming the row: `resolve_row` and the shared-name marker

**`resolve_row` takes the longest matching label, not the first**, and answers a three-way `Resolved` rather than an `Option`.
`TitleReading::names` is a token-boundary prefix match, so with a `projects_root` set — which turns `bga/assistant` into the label `bga assistant` — the title `🟢 bga assistant` is named by both that row *and* a sibling row labelled `bga`; taking the first match stamped whichever `AppState` happened to hold first, marking the wrong row read (hiding unread work, the one forbidden direction) and flipping between emits with insertion order.
Refusing every collision would be no better, since it would kill the subproject row's sensor for its whole life — its label never stops being prefixed.

Every match is a prefix of the *same* string and prefixes are totally ordered by length, so the longest is unique unless two rows carry a literally identical label, which is the only genuinely unanswerable case and the only one refused (`Resolved::Ambiguous`, logged `outcome = "ambiguous_title"` rather than `no_target`, because a sensor that is structurally dead for those rows must not read like a stranger's tab).
The refusal is a hard stop rather than a fall-through to the cwd join, which would resolve the tie by reopening the very hazard the title-first ordering exists to close.

That residue is what `AgentSession::name_shared_by` reports: stamped at emit time by `commands::stamp_name_sharing` (after the custom names are applied, since the name at issue is `display_label` — the string `build_title` puts on the tab), it counts how many things answer to a row's name, summing per-row live-session counts across every local row sharing that label through the pure `commands::name_counts`.
One number covers both ways of getting there — several sessions deriving one row (a `--fork-session --resume` migration, or, with `projects_root` unset, two projects whose directory basenames match, where `sync` titles whichever fired the last hook so both tabs end up carrying that one row's caption) and two rows renamed alike, which `custom_names::set` does not prevent.

**A row counts at least once even where the registry knows no session for it**, and that floor is the part to keep: `resolve_row` refuses two identically labelled rows whether or not a live session sits behind either, so summing bare session counts would leave the marker silent on exactly the rows whose sensor had already given up — a warning that lies by staying quiet.
`None` means not established (a remote row, an unreadable registry) and is deliberately not folded into `Some(1)`, which would assert a uniqueness nothing checked.

It renders as a `×N` beside the name in `SessionItem.svelte` — bare rather than a filled pill, so it is not a second badge of the drift `⚠`'s geometry differing only in hue, and wrapped with the name in a `.name` flex box so it stays against the string it is about instead of drifting to the state pill, where `×2` would read as belonging to the status.
The warning is worth more than the attention gap that prompted it: the row follows only one of the sessions behind it (`membership.rs`), and while none is elected every one of them drives it and the dialogs interleave, while `tab_pid` and `inbox_for` refuse outright.

*When* to ask is deliberately not in the seam either: the tick and the `should_poll` gate live in `attention`, so a new adapter inherits "spend nothing while every finished row is already read" rather than re-deciding it.

### Windows Terminal

`terminals::for_platform` returns `None` only on Linux now.
On Windows it returns a `Composite` whose two children each answer attention for their own terminal: `terminals::agwinterm`, whose per-window state file gives a per-switch edge of the same kind agterm's does (its section in [Terminals](terminals) has the rules), and `terminals::windows` for Windows Terminal, from oracles that are not agterm's, described here.

**Which session is on screen** in Windows Terminal is Windows Terminal's *window title*, which WT publishes as its active tab's title and which is the string `terminal_title::build_title` wrote — one `EnumWindows` + `GetWindowTextW` over class `CASCADIA_HOSTING_WINDOW_CLASS`, keyed by **HWND** because one `WindowsTerminal.exe` hosts every window and its pid discriminates nothing.

The *edge* is `SetWinEventHook(EVENT_OBJECT_NAMECHANGE)` **scoped to that pid**, which is what makes it affordable: measured, 986 events in 34s globally (792 of them explorer's tree view) against 6 in 22s pid-scoped, filtered by the OS before reaching this process, delivered under 100ms with no debounce — so the residual blind window the agterm watch still has does not exist here, which matters because measured real visits run 1.7 and 2.2 seconds against a 30s tick.

It needs a thread pumping `GetMessageW` (an out-of-context hook is delivered by posting to the registering thread's queue) with a `SetTimer` so it wakes on a silent desktop to notice WT starting or restarting under a new pid; the `WINEVENTPROC` is a bare `extern "system" fn` with nowhere to carry state, so it reads only the instant-sensitive facts and posts them to a static channel a consumer thread diffs.
Two hazards have no agterm analogue and both would mark a row read that nobody read.

A `NAMECHANGE` is ambiguous between "the user switched tabs" and "**we** rewrote the tab already on screen" — a glyph moving, `[N%]` ticking, a ⚠ appearing, the first two observed live — so identity is `terminal_title::same_row`, which looks for a label both titles would answer `TitleReading::names` for rather than stripping known suffixes: that stripper is what `rest`'s own doc comment refuses, and it would read every context tick as a switch the day `build_title` grows a seventh suffix.

And a tab switch is not always a person — `wt.exe focus-tab` from a script switches tabs with nobody watching — so the watch reports, at the event's instant, whether the window holds the foreground, since when (`EVENT_SYSTEM_FOREGROUND` records the start, trusted only once the hooks have delivered an event, since an elevated Windows Terminal accepts them and delivers nothing) and the desktop's input clock, and `terminals::person_verdict` refuses the switch unless the window was in front, had held the foreground for more than `ACTIVATION_MS` (500ms) before it, and saw input under 2s old at it, every human switch measured having arrived under 50ms since a switch is itself a click or a keystroke.

The poll learns of a switch some time after the fact and reports it `Switch::Unplaced`, which the verdict refuses, so with the hooks lost no departure is credited.
`Input` has no per-tab idle clock to read, so it is `idle::idle_ms` composed with the foreground, credited only when the input instant falls inside a stretch this window had *already* held the foreground for, more than `SWITCH_RELEASE_MS` after it began and after its tab became the one in front (the click or key that arrived is not reading), **and** it still holds it at read time — that last half being what stops a stale stamp crediting an hour of typing in a browser to whatever tab is on screen.

A caption is the tab's *displayed* name, so it names a session as `Naming::OwnTitle` only when one of the panes behind it carries exactly that console title, read through UI Automation while the tab is in front; a renamed tab is `Naming::DisplayedName`, which keeps the verdict's occupant rule in scope and, with Windows Terminal saying nothing about a pane, refuses.
`EVENT_SYSTEM_FOREGROUND` deliberately emits **no** observation of its own: focus leaves a terminal for a UAC prompt, a toast, or this app's own history window, and marking on those would hide finished work.

`cwd` is always `None` on a Windows observation, so `resolve_row` names the row from the title alone, which is the resolution it prefers anyway — and that is why `attention` matches against `local_rows`, the snapshot with `CustomNamesStore::apply` run over it, rather than the raw `AppState`: a title is *written* from a resolved snapshot, so a renamed row carries `bga-assistant` on its tab and `assistant` in the raw state and the two never meet.
That was a real defect on the shared path (macOS had it too), caught the day this adapter first ran, and it presented as a genuine departure logging `no_target` — which is exactly what a working sensor and a quietly broken one both look like.

### Tabs that stopped following their row

The caption the hook already delivers pays for a second thing: **`terminal_title::observe_caption` catches a tab that has stopped following its row**.
Windows Terminal lets a tab carry a custom name and `Tab::_GetActiveTitle` then returns it unconditionally, so `SetConsoleTitleW` keeps succeeding, `GetConsoleTitleW` keeps reading back the new value, and the tab shows the glyph it was frozen at — a row can read `Working` while its tab reads `🟢`, observed in production 2026-09-02.
Nothing outside the terminal can clear it: no `wt.exe` verb, no COM surface, `_runtimeTabText` is in-memory and only the rename action with an empty title resets it, so this reports and never repairs.

The pure `pin_verdict` answers `Following` when the caption equals what we wrote and `Unknown` for everything it cannot rule in — a caption we never wrote, a different row in front, a mismatch inside `GRACE_MS` (2s, ~60x the 5.8–33.7ms measured propagation), or `live_sessions != Some(1)`, since a row several sessions answer to has one console written and a sibling tab holding an older title is *expected*.
The pure `pin_step` then requires a **second** suspicion whose caption has not moved while the title we wrote has, because one sample cannot tell a stuck tab from a write in flight.

**`terminals::stale_check` is the sole writer of that flag**, and the caption path above only observes and logs.
Two writers with no coordination was a real defect: `pin_verdict` answers `Following` on a caption *byte-equal to a string we wrote*, which is exactly what an accidentally pinned tab shows every time its row returns to the status it was pinned on, so the weaker oracle retracted on coincidence a verdict the surface comparison had reached from two independently-sourced readings — deleting the outstanding Telegram message, and letting the next confirmation re-stamp `terminal_stale_at` so the `stale_tab_alert_ms` countdown restarted and a tab stuck for hours could starve its own alert.

Confirmation sets `AgentSession::terminal_stale`, which lives in `AppState` rather than being stamped in `resolved_snapshot` like `canary` and `name_shared_by` for a concrete reason: `notifications::reconcile` reads the *raw* snapshot, so an emit-time fact could never raise an alert.
It surfaces as a bare amber `≠` inside the `.name` box beside the `×N` sharing marker (a different subject from the row, so neither the filled pill nor the name's colour), and it sits there for that marker's own reason: what a stuck tab is stuck on is a *caption*, and a caption is the row's name.
It shipped next to the drift `⚠` after the state pill, where it read as a qualifier on the status — the one thing about the row that is not in doubt, since the row is right and the terminal is wrong.

Every badge on a row sits inside the `.name` box and the state pill is only ever the status, because a mark after the pill reads as a qualifier on the state — the one thing about these rows that is not in doubt, since the row is right and it is something around it that is wrong.
`×N`, the drift `⚠` and the stale `≠` are all facts about the *session*, which the name identifies, and they are ordered by how far the subject sits from the agent itself: the name string, then what the agent produced, then the terminal displaying it.
The `device` chip on a synced row is the one session-fact still outside that box, left there unexamined rather than decided.

Gated on `notifications.telegram.stale_tab_alert_ms` (`null`/`0` disabling so the value is also the switch, and the default chosen by `config`'s `built_for_release` — 10min in a build you deployed, **off** in the downloadable one, since the alert reports a fault this app cannot repair and that is worth knowing to someone who understands the feature and an unexplained buzz to someone who just installed it.

`build.rs::register_release_channel` bakes the flag in from `CCDASH_RELEASE_BUILD`, set by `release.yml`'s Tauri step and nothing else, so every local deploy on every machine gets it right with no per-machine setup; deliberately not `CI` or `debug_assertions`, since a local deploy also builds `--release` and `build.yml` runs in CI while shipping no installer, beside `context_alert_percent` and `limit_reset_percent` because it is an alert knob rather than a feature flag — `high_alert` and `instruction_canary_enabled` sit at the top level for reasons that do not apply here, being a cross-cutting modifier and a feature that injects instructions), a Telegram alert through `stale_reconcile`.

**The delay is not a rate limit**: the badge appears the moment the tab is caught, so the window is the user's chance to notice it on screen and reset the tab before a phone buzzes, which is `reaction_window_ms`'s idea applied to a condition rather than a status.
That is also why the flag is `AgentSession::terminal_stale_at`, an instant rather than a bool — the alert needs to know *when*, the badge only that it is set, and a separate boolean would carry nothing the `Option` does not.
A repeat confirmation leaves the stamp alone, so the clock measures the fault and not the last time it was noticed — a separate reconciler from `drift_reconcile` because both flags can be set at once and one clearing must not delete the other's message.

`sync`'s disabled branch clears the map and calls `state::clear_all_terminal_stale`, since with nothing being written nothing can disagree.
Logged `title_pinned`/`title_unpinned` and `stale_tab_alert`/`stale_tab_dismiss`.

**A second oracle now decides that flag, and this one no longer writes it at all** — it observes and logs, and `terminals::stale_check` is the only thing that sets or clears per row.
Two writers with no coordination was a shipped defect: `pin_verdict` answers `Following` on a caption byte-equal to a string we wrote, which is exactly what an accidentally pinned tab shows whenever its row returns to the status it was pinned on, so the weaker oracle retracted on coincidence a verdict the surface comparison had reached from two independently-sourced readings, deleted the outstanding Telegram message, and let the next confirmation re-stamp `terminal_stale_at` so the alert countdown restarted.

The second oracle exists because this one is structurally blind to the commoner fault: `pin_verdict` requires the caption to be a title this dashboard wrote, so a tab renamed to arbitrary text can never reach `Suspect` at any grace or sample count — measured, zero `title_pinned` lines across 193MB of `widget.jsonl` while a renamed tab sat on screen.

`terminals::stale_check` consumes `TerminalAdapter::front_readings` (the seam's third question) and compares two *positive* readings taken at one instant instead of arguing from absence: `shown`, the surface's displayed name, against `real`, the console titles of the sessions actually in it — on Windows the selected tab's own UIA name against each realized `TermControl`'s UIA `HelpText`, which is `ControlCore::Title()` and which a rename does not touch.

Both sides come from the one UIA pass and the window caption is deliberately unused, even though the adapter already reads it for attention: under `showTerminalTitleInTitlebar: false` every caption is the literal string `Windows Terminal` while each tab keeps its own name, so a caption-based comparison would call every session on the machine stale at once, and two APIs would put the two sides of the comparison at different instants.
Confirmed live 2026-09-03: `shown=ttt` against `real=✋ what-is-next [78%]`, a session blocked on its user behind a tab saying nothing.

**Only `shown` has to hold still**, and the evidence is asymmetric in a way the first cut got backwards.
Requiring the whole `(shown, real)` pair to repeat cannot work, because `real` is the title this dashboard writes and it moves on every glyph change and every `[N%]` tick, so a busy row's pinned tab never repeated a pair, was never reported, and re-read every terminal window every few seconds for as long as it stayed busy.
Agreement is the weak direction, not the strong one: a tab stuck on `⚪ web` agrees for free every time that row finishes, so a suspicion is retracted only when the displayed name is seen to have *moved* and now matches.

That movement is positive proof of following, it is what a `Reset tab title` produces, and it arrives on the caption event the reset itself raises, so no clock is needed on the clearing side.

**The row is resolved from `real`, never from `shown`** — the tab's string is the untrusted one, so it is only ever the object of the comparison.
That discipline is what makes five innocent causes of a mismatch unexpressible rather than gated: whatever owns the console title (a shell's `PS1`, Claude Code's own OSC, a profile's `suppressApplicationTitle`, which acts upstream of both readings) appears on *both* sides and so agrees; a lost reading abstains; a split is *counted* (`sessions.len() > 1`) rather than inferred from window-wide totals.
Only the propagation race keeps a gate, absorbed by the same 2s grace plus a second reading of the same displayed name.

A `live_sessions == Some(1)` guard was added here by analogy with `pin_verdict` and removed again: that comparison is a caption against what *we* wrote, where a sibling console genuinely reads differently, while both sides of this one come from the same surface, so several sessions on a row cannot manufacture a divergence to gate.
It bought nothing and permanently disarmed any row whose sessions the registry does not record.
Two stated limits: only the surface in *front* of each window can be read (XAML realizes one `ContentPresenter`), which is the same limit the caption path has and the moment a stale glyph actually misleads; and a split tab is skipped rather than blamed.

The pure rule is `terminals::read_front`, beside `departure_stamp` for the same reason — a verdict over the seam's vocabulary is tested once for every terminal.
An earlier absence-based design (`elimination.rs`, a pseudo-console/tab count gate, `ours_on_any_tab`) was deleted after the two review rounds aimed at it found 54 defects between them, three introduced by its own fixes, including a false accusation and two never-fires; do not reconstruct it.
Logged `surface_stale`/`surface_following`/`surface_check_abstained`.

Two limits it states rather than hides: the caption is only ever the *active* tab, so a pinned tab is seen only while it is on screen — which is exactly when its stale glyph misleads anyone — and a caption is judged against the row it `same_row`s, and a second window on a lookalike caption used to be judged too until `TerminalAdapter::attached_surface` gave each row a recorded surface (`TerminalTitles::hosts`), so a caption arriving from surface H can now only name a row H renders.

Which row that is, when several answer, is settled the same way `attention::resolve_row` settles it and for a sharper reason: `same_row` is documented as erring toward "the same row", which is safe where a miss costs an observation but not here, where the match *selects which row gets accused* — with a `projects_root` set, `🟢 bga assistant` is `same_row` with both the `bga assistant` row's title and the `bga` row's, and the original first-match over `TerminalTitles::last` therefore flagged an arbitrary one of them, a different one between events since `HashMap` iteration order is unstable.

`same_row` is now `terminal_title::shared_label(a, b).is_some()`, that helper returning the longest label both titles name; every candidate's answer is a token-boundary prefix of the *same* caption, so they are totally ordered by length and the longest is unique unless two written titles name it equally well, which is the one unanswerable case and the only one abstained on.
`live_session_count` likewise counts under the **anchored** row id (`LiveSession::row_id`, as `commands::stamp_name_sharing` does) rather than the registry's fresh cwd derivation, which summed to zero for a `cd`-ed row and so read as "not exactly one session", silently disarming `pin_verdict` for that row's whole life.

That second case is not really a false positive, because "a tab is showing a stale status for this session" is then still true; only the remedy differs, which is why the badge and the alert both describe the observation and name both causes.

### Known limits and rejected Windows sources

Known incomplete and not fixable by tuning: two tabs showing the same row name are one tab to this adapter (no title change, so no event, at any rate); a split pane aliases two sessions into one title; an elevated Windows Terminal accepts the hook, returns a handle and delivers nothing to a lower-integrity process; and attention exists only inside Windows Terminal and agwinterm (`AgwintermAdapter::watch`/`poll`, forwarded by `Composite`), a session in VS Code's terminal or a bare console getting none of it even though `sessions()` still covers it.
Rejected after probing, so do not re-probe *for attention*: the `wt.exe` CLI is fire-and-forget with no query, and nothing reaches disk on a tab switch, so there is no snapshot to watch the way agterm's is watched.

**UI Automation was rejected here too and that judgment was wrong**, so the note is kept rather than deleted: it enumerates every `TabItem` with its selection in 26ms and exposes no cwd, which is indeed useless for naming a session — but "buys nothing the window title does not already give" was the wrong test, because the caption is the *displayed* name and UIA also reaches the pane's **real** console title (`TermControlAutomationPeer::GetHelpTextCore` → `ControlCore::Title()`), which no caption and no console API can.
That is a different question from attention, it is the one `terminals::stale_check` needed, and the rejection stood for a month over a lead the same probe had already found.

The lesson is the rejection's *scope*: a capability dismissed for one question has not been dismissed for the next.
Note the naming: `adapters/` already holds *agent* adapters (hook payload -> status) and is a different axis.

### Departure, input and the person verdict

**The primary signal is departure, not arrival** (`terminals::departure_stamp`, hoisted out of the agterm adapter once a second one needed the same two rules — credit the *previous* reading, and a first sighting is not a departure — with the identity test a parameter, because the adapters do not agree on what the selection key is: agterm's and agwinterm's own session ids under equality, a Windows Terminal tab title under `terminal_title::same_row`): the selected session going S->T means the user *left* S, and leaving is the moment you are done with what was on screen.
Arrival marks nothing — you have not read T yet, and an earlier build did mark on arrival, so merely passing through a finished tab marked it read.

The stamp is the **previous** poll, never `now`: the change is known only to within an interval, and crediting `now` would mark a row that finished *during* it as read by a departure that predated it; erring early only leaves a row showing, which the next observation corrects.
A window's first sighting is not a departure (there is no earlier session to have left).
`ObservationKind::Input`, from the desktop's input clock while the terminal holds the foreground, is the secondary signal covering "read the answer, then type the next prompt without switching away".

**Whether either was a person reading the row is decided once, for every terminal**, by the pure `terminals::person_verdict`, which `attention::apply` runs on each observation after `resolve_row` has named its row — after, because the occupant rule turns on whether the title or the working directory named it (`NamedBy`).
A departure must be `Switch::Placed`, its surface in front and held for more than `ACTIVATION_MS` before the earliest the switch can have been (the activating click's previous selection was behind another window; this also refuses the first click onto a window that was visible but unfocused, an accepted loss since neither platform reports occlusion before the click), with input no more than `SWITCH_INPUT_WINDOW_MS` before the latest it can have been.

Input must reach a surface in front that has held the foreground since before it, come more than `SWITCH_RELEASE_MS` after both the surface's activation and the session's selection, and land on the live selection with no overlay over it.

A session known to be a shell or another program is then refused whatever named it, since a shell left in a tab keeps its exited agent's title; an unknown occupant is refused too, **except** for a row named by the session's own title (`NamedBy::Title` with `Naming::OwnTitle`), which a plain shell carries only where a title outlived its agent: `terminal_title::sync` blanks a removed row's title on the console or tty it was written to (a row inside a `/clear` gap keeps its title until the gap closes, or until the reaper drops a member that died in it), leaving open only two sessions in one directory, where one agent exits while the other keeps the row alive.

That scope is what keeps Windows Terminal crediting departures with nothing to say about a pane, and agwinterm crediting an agent under WSL and tmux, whose root is no shell agwinterm recognizes, while a directory-named agterm session and a displayed Windows Terminal caption both have to show the agent.
Every other unknown refuses, since a refusal leaves a row showing and a wrong credit hides unread work.
Sources are all **positive observations** — nothing infers attention from an absence — and `observe` (called from `open_history` and both history-close paths, which turns a click into a dwell) is the single stamping entry point so the log and the emit cannot drift.

Every poll logs `decision = "attention_poll"` with a stable `outcome` and the `terminal` that looked, and every observation that names a row leaves one more with `outcome = "credited"` or the refusal's slug (`switch_unplaced`, `not_in_front`, `activated_by_switch`, `no_recent_input`, `bare_shell`, `occupant_unknown`, and the rest of `terminals::Refusal`, why a fact was unknown going in `detail`), one vocabulary whichever terminal looked, including the ones that change nothing, because a sensor whose success and whose total failure are both silent is indistinguishable from one that never ran; `attention_seen` carries the `source`.
Gated by `config.attention_tracking` (default on), whose teardown in `config_watcher` calls `AppState::clear_all_attention`.

### agterm: the watch and the facts it reads

**A poll cannot credit a departure.**
Sampling a *level* (which tab is selected) to detect an *edge* (you left it) misses a visit beginning and ending between two ticks — measured in production — and a switch it does find happened at an instant nobody can name, so it is `Switch::Unplaced` and refused: departures come from a watch alone, and every adapter's poll contributes input. agterm's watch is `AgtermAdapter::watch`, which puts a `notify` watcher on agterm's per-window state directory, whose `selectedSessionID` is written on a ~0.3s debounce, so a short visit writes **twice** there where a poll sees it zero times, and a departure reaches the row in well under a second.

Three things that shape it, all from how the file is written rather than what it holds: the save is atomic so the inode is swapped and the *directory* must be watched (a file watch goes deaf after one write, looking exactly like the user having stopped switching tabs);
the same save fires on renames, reorders and sidebar changes, so every write is a re-read-and-diff and only a changed `selectedSessionID` counts toward a departure, while a write that adds a session to a window already read pokes the label worker (`labels::poke`);
and `version` is checked, so an unrecognized layout stands that window down with one warning, crediting no departure from it until it reads again, rather than producing confident wrong departures.

The first and the stand-down are not agterm's own code: the directory watch is `terminals::snapshot_watch` and the per-window bookkeeping `terminals::window_files`, both shared with agwinterm's watch, and what stays in the agterm adapter is the diff (`step`) and the naming.
The snapshot carries per-session `cwd` but **no title**, so a departure costs one edge-triggered `tree` call to name the session (the snapshot's cwd is the fallback) — bounded by how fast a human switches tabs, not by a tick.
What remains is agterm's own 300ms debounce, which coalesces an enter-and-leave inside it;
see `.claude/memory/attention_visit_detection_design.md`. agterm's facts are read by `terminals::agterm_facts`, macOS-only where it asks the system and pure, tested on every platform, where it reads agterm's answers: whether agterm is the frontmost application (`NSWorkspace.frontmostApplication`, through hand-declared `objc_msgSend` calls like the crate's other platform FFI) and the window is its `window list` active one;
since when, recorded from `NSWorkspaceDidActivateApplicationNotification` rather than sampled, so an away-and-back between two samples is still seen;
the desktop's input clock (`idle::idle_ms`);
what runs in the session, from `tree`'s `foreground` argv (Claude Code run directly or under `node`/`bun` is the agent, a shell carrying nothing but flags is `Shell` while a shell *running* something — a script, or a `-c` command — is `Other` like any other program, since `person_verdict` refuses `Shell` under every naming and the Mac's remote tabs hold `claude/remote-session/mac/attach.sh` as their pane leader for the tab's whole life; it deliberately does not claim the shell sits at a *prompt*, a builtin running in the shell process leaving `argv` untouched, and the verdict needs only the weaker claim that no other program is in front; anything else `Other`, and a session the tree does not list or gives no argv unknown);
and overlay cover from `surfaces`/`overlay`/`paneOverlays`, covered on a `surfaces` entry whose `kind` is `scratch` and whose `visible` is true, on an explicit `overlay: true`, or on a non-empty `paneOverlays`, so a node without any of them reads clear.

The scratch half is measured: on agterm 0.25.0, opening a scratch overlay leaves `overlay` at `false` and adds that surface entry, and closing it sets the entry's `visible` to false rather than removing it, so the test is on `visible` and never on the entry's presence, which outlives the overlay.
`overlay` and `paneOverlays` stayed untouched throughout and are read anyway, being how agwinterm spells the same facts; a wrong guess there only marks the session under an overlay read early.
The activation record is the *application's*, and macOS reports no window activation to another process, so the window `window list` marks active is credited with agterm's own activation as its start, however many windows are open.

With several, that start can be earlier than the window's: a click that brings a background agterm window forward while another agterm window was in front raises no notification, so the activation rule does not catch that click, and the session it switched away from can be marked read; accepted, since it is the recoverable direction.
The poll, the departure facts and the activation check read the window list fresh, since which window is active decides who an input or a switch is credited to at its instant.

The activation rule reads a switch's earliest bound, which is the window's previous write, so `confirm_activations` asks agterm `ACTIVATION_MS` after each activation which session the window holds — still the tracked one moves that bound past the activation, another forgets the window's tracking so the late write departs nothing — and the first switch after coming back is not taken for the activating click.
A window brought forward inside agterm raises no activation, so the poll confirms whichever window is active the same way on every tick it reads (`take_reading`), and a switch there is placed after the user's first tick in it.
The poll asks `NSWorkspace` first and spends no subprocess while another application is in front.

An agterm observation carries the session's cwd, so a row it names through the directory alone stays in the occupant rule's scope, which is what stops a plain shell tab in a project directory marking that project's row read.
Uncovered and accepted: read a finished session and then neither type nor switch away.
Every miss leaves the row *showing*, the recoverable direction.
