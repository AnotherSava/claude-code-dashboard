---
layout: default
title: Features
parent: Home
nav_order: 2
---

A compact desktop widget that helps you keep an eye on your Claude Code sessions.

## Session identity

Each Claude Code session becomes one row. The row's `id` is *initially* derived from the working directory of the session's **first** event — if `cwd` sits under the configured `projects_root`, the relative path becomes the id with slashes, dashes, and underscores replaced by spaces. The id is then locked to the session, even if the agent `cd`s into a different folder mid-conversation.

**Renaming a session.** Double-click a row's name to edit it — Enter saves, Esc cancels. The custom name is persisted, so a later Claude session in the same directory shows the same name.

**Two sessions in one folder.** A row belongs to a folder, so a second Claude Code session started in the same folder joins the same row rather than getting its own. The row keeps following the session it was showing, even while you type into the other one. Only when the session it was showing quits while the other keeps running does the row pass to the other one, settling to DONE. Until then the second session changes nothing, so a session a script starts briefly in your project folder can't take the row over, or make it disappear when it exits. Two sessions lasting in one folder is usually a mistake, so after a minute the dashboard sends a Telegram message, when Telegram is set up, asking you to close the one you aren't using — see [Settings](settings#notifications).

**Renaming or moving a project folder.** A row's id comes from the folder, so a renamed folder would otherwise start over as a new row with no history. Once the sessions in that folder have exited and the folder has moved, tell the widget about the move with one call to its [local API](development/http-api#post-apiprojectrename), and the history and custom name follow the project to its new name. Your other synced devices carry their copy of the history, and their own name for the row, over too.

## Live status

The row's status badge tracks the agent in real time:

- **WORK** — Claude is working on your task. Timer accumulates total time spent working on the same prompt across approval cycles.
- **WAIT** — the main turn finished but background work Claude started (a subagent, or a background command like a dev server) is still running, or a scheduled wakeup such as a `/loop` iteration is pending, so the row stays active (light-blue) rather than dropping to DONE while work continues. If you stop that work yourself instead of letting it finish, the row settles to DONE on its own after a while rather than staying stuck.
- **BLOCK** — Claude is blocked on you. The row shows the agent's current question or permission request. A permission request from a subagent Claude started shows BLOCK until it's settled: once it's refused or times out, or once an approved command finishes, the row goes back to what the session was doing.
- **IDLE** — the session is clean: one you've just started, one whose conversation you've cleared, or one that has done nothing since but pull changes for an agent on another machine. Nothing in it is waiting for you, which is why the widget lets the row go after a while — see [Cleared sessions drop out of the list](#cleared-sessions-drop-out-of-the-list).
- **DONE** — a turn ended here and the row is holding the result. Timer shows time since it finished. The badge is green until you've been through the result and grey afterwards — see [Finished, and not yet read](#finished-and-not-yet-read). A task you cancel with Esc settles here too: Claude Code reports the cancel through its `Interrupt` hook, and the dashboard settles the row back on its own — to DONE, or back to a question it was waiting on (on by default, see [Settings](settings#behavior)).
- **ERROR** — the hook reported an error; the row shows the error text.
- **HERD** — another agent is running the session and reading its results, so the badge stands in for its status while that agent holds it — see [Sessions another agent is running](#sessions-another-agent-is-running).

Each badge is color-coded, and BLOCK and ERROR pulse to draw your eye when a session needs attention.

**Rows clear when a session ends.** Quitting a session — typing `exit`, pressing Ctrl-D, or closing the terminal — removes its row, so the dashboard only shows sessions that are still around. Quitting doesn't always announce itself, so such a row could otherwise linger (often stuck on WORK if you quit mid-turn); the dashboard drops it once it confirms the session is gone. Reopen the same project and the row returns with its history. On by default — see [Settings](settings#behavior).

## Cleared sessions drop out of the list

Clear a conversation with `/clear` and the session is still running, but there is nothing left in it — no answer to read, no question waiting, no task in flight. IDLE is the badge for that, and the widget only says it when it knows. Anything it cannot vouch for shows as finished instead — a session whose turn was cut short, or one whose state was still in flight when the widget last restarted.

A session stays clean through one kind of errand. When an agent on another machine asks this one to pull changes — which is what happens after it pushes — the session wakes up, pulls, and has nothing to show you for it. A clean session that does only that goes back to clean, so the row you had cleared does not come back wanting attention it has no reason to want. It counts only where the pull genuinely left nothing behind: anything that conflicted, or that needs you to decide something, is a result, and the row holds it like any other.

A clean row stays on screen for a while (half an hour by default) in case you pick that folder straight back up, then drops out of view so the sessions that do want something have the widget to themselves. Hiding it is only about this widget: the row keeps its terminal tab, still syncs to your other devices, and can still be reached by a message from another machine. Each device decides for its own sessions, so a session cleared on your desktop keeps its row on the laptop that is watching it. When every row on screen has gone that way, the widget says how many clean sessions are behind it rather than claiming nothing is running. See [Settings](settings#behavior) to change the delay or keep every clean row in the list.

When you build the app from source, a session that stays clean for an hour also closes on its own: the agent exits and its terminal tab closes with it. Nothing is lost — the conversation stays on disk, and `claude --continue` in that folder picks it back up. Closing works in agterm on the Mac and in agwinterm on Windows, including a Windows session no terminal on Windows is showing, one you only have open on the Mac or one you detached by closing its tab, and is off in the downloadable app until you set a delay — see [Settings](settings#behavior).

When a session ends, however it ends, the dev servers it started and anything else it left running are stopped, unless you turn that off or the project keeps its dev servers running — see [Settings](settings#behavior). For a program that keeps running on its own, like an emulator's adb server, each project keeps rules saying whether to close or keep it, and a session asks you the first time it meets one with no rule.

## Compact view

Turn on the tray's **Compact view** toggle for a denser widget: each row drops its current prompt and time-in-state, and the 5-hour / 7-day usage bars shrink to just their percentage and reset time — the segmented track giving way to a slim border that fills left-to-right and shifts green → amber → red as each limit climbs. What's left is the state badge, token count, and usage figures — nothing that needs reading, just glanceable numbers. Off by default.

{% include figure.html id="compact-mode" alt="The widget in compact view — rows without prompts or timers, and the usage bars reduced to their percentage" %}

## Session order

The tray's **Sort sessions** submenu lists the rows either by their latest status change, newest first, or by name. Turn on **Group by host** there to keep this machine's sessions at the top, with each synced machine's sessions below them.

## Worktree sessions under their project

A session running in a git worktree of a project works for that project's own session, so the widget draws its row indented under the project's row. Each worktree session keeps its own status, notifications and history. The project's terminal tab adds the most urgent of its worktree sessions' states after its name, such as `[✋2]` while two of them wait on you or `[🔴1]` while one has stopped on an error, and keeps its own glyph. On the Mac, agterm 0.44.0 or newer also moves a worktree session's tab under the project's tab, for a session on either machine, and moves it back out when the project's tab no longer runs its session. A project's tab with worktree tabs under it is not closed for sitting clean, since agterm would close them with it.

## Color terminal tabs

Each session's status is mirrored onto the terminal tab it runs in, next to the session name — 🔵 working, ⏳ background work still running, ✋ blocked on you, 🟢 finished, ⚪ finished and read, ⚫ cleared, 🔴 error, 🐑 run by another agent (see [Sessions another agent is running](#sessions-another-agent-is-running)). The two finished glyphs are the same DONE state twice over: 🟢 marks the ones still waiting on you and ⚪ the ones you've been through — see [Finished, and not yet read](#finished-and-not-yet-read). Three of them deliberately don't mirror the widget's pill: a raised hand for blocked, because an orange and a red circle read too alike at tab size; an hourglass for background work, there being no light-blue circle; and black for a cleared session, there being no grey one. A glance at your terminal tabs shows which session needs attention, even without the widget on screen. The title updates the moment the status changes and clears when the session ends. On by default; the tray's **Color terminal tabs** toggle turns it off.

{% include figure.html id="terminal-tabs" alt_windows="Windows Terminal's tab strip, each tab carrying its session's status glyph — blue for one working, a raised hand for one blocked on the user, green for one finished and not yet read (Windows)" alt_macos="agterm's session sidebar, each session carrying its status glyph — blue working, green for one finished and not yet read, white for one already read, a raised hand for one blocked on the user — two of them carrying their context percentage (macOS)" caption_windows="Windows Terminal" caption_macos="agterm" %}

Once a session's context usage climbs past a threshold (50% by default), the tab title also shows it — `🔵 printlab [67%]` — so a tab that's filling toward a `/compact` stands out among the rest. The number falls off again when a new task or `/clear` frees the context. See [Settings](settings#color-terminal-tabs) to change the threshold or turn the number off.

{% include os_chip.html os="macos" %}

agterm shows each session's current prompt as well, on the context line in the title bar of the window's active session. While the widget tracks a session it owns that line, so a note an agent left there is replaced, and the line is cleared when the session's row leaves the widget. A tab attached to a session on your other machine gets that session's prompt too, from the row the other machine synced here. It needs agterm 0.26.0 or newer, which is the release that gave a session a context line at all; on anything earlier the status glyph still shows and nothing is written beside it.

agterm also colours a session's name in its sidebar, so a session running a model other than your usual one stands out: purple by default while it is off the model your Claude Code settings pin with `ANTHROPIC_MODEL`, and back to normal when it returns. A `⇄` tab showing a session from your other machine gets its own colour the rest of the time. The colours are per machine and come from [Settings](settings#color-terminal-tabs). It needs agterm 0.39.0 or newer.

{% include os_chip.html os="windows" %}

If you run your sessions in agwinterm, its sidebar shows the status too: each session there is named after the title of what runs in it, so it carries the same symbol, context percentage and ⚠ as a terminal tab. A name you give the session yourself takes the place of that title. The session's current prompt goes on the dim line beside its name, in the sidebar and in the title bar. While the widget tracks a session it owns that line, so a note an agent left there is replaced, and the line is cleared when the session's row leaves the widget. Both need an agwinterm build whose sessions are named after their titles; stock agwinterm shows neither. A session off your usual model gets the same name colour it gets in agterm, on agwinterm builds that can colour a session. If Claude Code runs inside tmux there, tmux has to pass the title on: see [the tmux note in Settings](settings#color-terminal-tabs).

One thing can stop a tab keeping up: if you rename a tab yourself in Windows Terminal, it holds that name for good and quietly ignores everything the widget writes to it afterwards. Nothing outside Windows Terminal can undo that. Right-click the tab and choose **Reset tab title** and it starts following again.

It is easier to do by accident than you might expect. Double-click a tab and Windows Terminal opens its rename box already filled in with the name the tab is showing, and clicking anywhere else accepts it. So a slightly-too-fast second click while picking a tab can freeze it, with nothing typed and nothing to notice. If you catch yourself in the rename box, press Esc rather than clicking away.

**The widget notices either way**, and marks the row with a small **≠**, telling you on Telegram too if you have it set up (see [Settings](settings#notifications)). It can tell because it asks your terminal two separate questions about the tab in front of you: what name are you displaying, and what is the session in there actually called. A rename changes the first answer and never the second, so the two stop matching. That holds whether you accepted the offered name (where the tab keeps showing a status that has quietly stopped being true, the more misleading case) or typed something of your own like "build", where the tab shows no status at all.

There is a delay in one case, and it is worth knowing about. If you accepted the name the rename box offered, the tab is stuck on a caption that is still *correct at that moment*, so there is nothing to notice yet: the widget can only see it once the agent's status next changes and the tab fails to follow. Windows Terminal tells nobody that a rename happened when the name did not change, so no amount of watching helps. If you typed a new name, it is spotted the moment you switch to that tab.

It stays quiet in a few cases, on purpose. Only the tab **in front** of each window can be asked, so a stuck tab is flagged once you switch to it, which is also the only time its wrong status is on screen misleading you. A tab split into panes shows the name of whichever pane is active, so the widget says nothing about split tabs rather than blaming a session that is behaving perfectly well. And while your terminal is not answering it says nothing at all, rather than reading silence as a fault.

## Your sessions come back after a restart

Close the widget, update it, or reboot, and the sessions you had running are still there when it comes back — with the status each one was on, how long it has been sitting there, and its conversation. Without this the widget starts empty and a session only reappears when it next does something, which the ones that most need you never will: an agent parked on a question is waiting for *you*, so it will sit unheard for as long as you leave it.

It runs once, at start-up — retrying for a minute in case your terminal is still coming up, then stopping for good. It works because the status was never only in the widget. Every session's tab is already labelled with its state, so on start-up the widget cross-checks what your terminal is showing against the sessions actually running on the machine, and brings back only the ones both agree on — a tab whose agent has since quit does not come back, nor one the widget was never labelling. A session that started while the widget was closed — one your terminal reopened after a reboot, say — comes back without a label to read, as finished, or as cleared where its conversation is fresh or was cleared. A cleared session whose agent is still sitting idle comes back cleared and, where closing is on, still counts toward closing on its own. The read/unread distinction survives too, so a result you had already been through comes back muted rather than asking for you a second time.

Two things stay quiet on purpose. A session that was mid-task when the widget went down only comes back as working if it really is still working — otherwise it comes back as finished rather than claiming a task that may have ended while the widget was away. And nothing that comes back this way sends you a notification: it is a state from before, and you were already told about it at the time.

On macOS with agterm, and on Windows. On by default; see [Settings](settings#behavior).

## Open a project from agterm

On a Mac with agterm you can bind a chord to a picker of your projects: the folders under `~/Projects`, at most two levels down, that are git repositories and have a `.claude` folder in them. Any other folder can still be opened by typing its path. Pick one and its session opens in the agterm workspace it was in last time, or if it's already running, its tab comes to the front. A folder Claude Code hasn't been trusted in opens at its trust question for you to answer. To set it up, add a line like this to agterm's `keymap.conf`, with `/path/to/claude-code-dashboard` replaced by where your clone is:

```
command "Local session"  cmd+shift+o  /usr/bin/env python3 /path/to/claude-code-dashboard/integrations/pick-local-session.py
```

## See and open a running dev server

A script that starts a dev server can tell the dashboard about it, and the agterm session it was started from then shows a green **▶ dev server** line for as long as the server keeps answering. The script makes one request once the server is up, posting `{"port": 5173, "dir": "<project folder>", "session": "$AGTERM_SESSION_ID"}` to `http://127.0.0.1:9077/api/dev-server`. Servers no script announces are not shown. When the agent's session ends, the servers announced for it are stopped with it, unless you turn that off.

With sync on, a dev server an agent starts on your other machine shows the same way on the Mac, on the `⇄` tab you reach that agent through. For that the script also sends the agent's Claude Code session and the tailnet address it published the server at (see the [HTTP API](development/http-api#post-apidev-server)).

{% include figure.html id="dev-server-line" only="macos" alt="agterm's sidebar with the ai-dashboard session row and, under its name, a green play marker followed by dev server" %}

A chord opens the server over its session as an overlay, with its page scripts running and logins kept between openings. Pressing it again hides the page, and once more brings it back. A server from the other machine opens at its tailnet address; one that has no tailnet address is shown but cannot be opened, and the chord says so. Add a line like this to agterm's `keymap.conf`:

```
command "Dev server"  cmd+shift+s  /usr/bin/env python3 /path/to/claude-code-dashboard/integrations/open-dev-server.py
```

## Focus on the task

While Claude is blocked on you (BLOCK), the row shows the question or approval request, so you know what it needs. Once you answer and Claude resumes (WORK), the row goes back to showing your **original request** rather than the *yes* you typed — so a quick approval or a *continue* never replaces your task on screen. The work timer pauses during BLOCK — replaced by a timer counting how long Claude has been blocked on you — and resumes once the agent continues working on the task. A new top-level prompt starts a fresh task from any resting state.

For the full state machine and the rules that pick between the current text and the original request, see [Sticky labels](development/sticky-labels) in the Development section.

## Tracking the conversation flow

The dashboard doesn't just relay raw events — it reads the conversation to keep each row's status and the text it shows accurate. It tells a genuine question apart from a rhetorical sign-off, so a closing *"What's next?"* doesn't flip a finished session into BLOCK. It recognizes permission and plan-approval prompts as blocked states, and a question you haven't answered keeps the row in BLOCK even when Claude is woken in the meantime by finished background work, a notice from another session, or a message from another agent. Compacting the conversation leaves a session in WAIT or BLOCK as it was. It treats short replies like *"continue"* as resuming the current task rather than starting a new one. When another agent starts a session working by sending it a message, the row shows the task that agent was given, not the message's routing details; if that task can't be found, the message's first line stands in. And it cleans up Claude's formatting so the text reads cleanly.

Several of these rules are tunable — see [Settings](settings) — and the full ruleset is documented under [Classification](development/classification).

## Finished, and not yet read

Every finished session says DONE, and the badge says whether you've been through it: green while the result is still waiting for you, a quiet grey once you've read it. So the bright rows are exactly the ones with something on them, and a glance at the widget is a to-do list rather than a history.

Reading is all it takes, and you don't have to type anything: opening the row's history counts, and so does *leaving* that session's terminal tab — switching away is the moment you're done with what was on screen, so that's when it counts. That last part needs a terminal the widget can follow: agterm on macOS, and Windows Terminal or agwinterm on Windows. In agwinterm, switching to another session counts the same way. A switch counts once the terminal is the window you're working in: the single click that brings it to the front and picks another session doesn't count for the one you left, even when that window was already in view beside another one or on a second screen. In agterm, macOS doesn't say when you move from one of its windows to another, so there that click does count. The terminal tab carries the same distinction, 🟢 for a result still waiting and ⚪ for one you've been through, and so does the session's name in agwinterm. Start the agent on something new and the badge brightens again when it finishes, since there's a fresh answer waiting.

This is deliberately not the same question as "are you at your desk". You can be typing away all afternoon in one session while another has sat finished and unopened since lunch — that one still wants you, and only a per-session answer can say so. On by default; see [Settings](settings#behavior).

When you [sync several machines](#multi-device-sync), a session you read on one of them goes grey on the other too, so a row says the same thing wherever you look at it. Each machine watches its own screen and tells the others what it saw, and either one is enough — the one running the agent cannot see your other keyboard, and the other cannot see its.

That second half matters if you reach the far machine's agents from here, over SSH or a shared tmux session. Such a tab is on *this* desk even though the agent is not, so leaving it counts exactly as leaving a local tab does, and the row goes grey on both. The widget tells those tabs apart by a `⇄` in front of the title, and **that mark has to come from whatever you use to attach** — the widget only reads it, and never writes it. Both computers often have a session of the same name, so the mark is what says which of the two you were looking at; without it the widget would have to guess, and the way it guesses wrong is by quietly dimming the one you haven't read. A tab with no such mark is only ever read as this machine's own session, which is the safe way round: an attach that marks nothing simply doesn't count, rather than counting for the wrong row.

Turning the feature off on one machine leaves every row there at full colour, whatever the others have seen.

Your notifications follow it too. If a session finished while you were away and you were pinged about it, reading it deletes that message, so a finished session you have been through stops asking from your phone as well as from the widget. Alerts about a session that is *waiting* on you, like a pending question, are not affected: those keep their own backstop, because reading a question is not answering it.

Occasionally two agents end up answering to the same name — two projects in folders named alike, or two sessions started in one folder. Both of those put the two agents into a *single* row, and their terminal tabs read the same, so the widget marks the row with a small **×2** after the name. It is worth knowing about: a row in that state shows one of the two conversations at a time (see [Session identity](#session-identity)), and the dashboard can no longer tell which of their tabs you looked at. Renaming does not separate them, since there is only one row there to rename; the marker clears when one of the two sessions ends. Setting a **projects root** keeps the first case from arising at all, by giving each project a name that includes its parent folder. You can also arrive at the marker from the other direction, by renaming two separate rows to the same thing, and that one does come apart the moment you rename one of them back.

## Instruction adherence

Over a long conversation an agent can gradually stop honoring its standing instructions. As an early-warning tripwire, the dashboard can hand each session a private one-time token when it starts and ask the agent to end every reply with it. Each time the agent finishes, the dashboard checks that the token is there — if it stays missing, the row is flagged with a ⚠ (on the dashboard, on the terminal tab, and as a Telegram ping), a cue to look closely at that session's output before trusting it, and perhaps to compact or re-anchor the conversation. The flag clears itself as soon as the agent's next reply carries the token again. The agent's name is also tinted by its canary status — green once it's confirmed following, amber if a reply came back without the token before it was ever confirmed, red if it's drifted. A session that hasn't finished a reply yet keeps its usual colour. The token appears as a small, unobtrusive tag at the end of each reply in the agent's terminal; the dashboard strips it from its own history and notifications, so it never clutters what you read there. Off by default; see [Settings](settings#instruction-adherence).

## Context usage

The row shows the session's live context usage, updated as Claude works. The count is colored green → amber → red as it climbs toward the model's context window, so you can tell at a glance whether `/compact` is due.

## History window

Hover a session row for a quick tooltip listing its task prompts so far — one per line, with the current task marked. For the whole story, click the text below a session's name to open a History window — a chronological recap of your prompts and Claude's reply to each, with a separator marking the start of a new session. A message another agent sent the session shows in its own colour, as the name the sender gave and what they wrote, without the routing text around it. Useful for scrolling back through a long-running conversation. The dashboard steps aside while the History window is open and comes back when you close it; both halves can be turned off in the tray's **History window** submenu. The window opens maximized on the dashboard's screen; with **Save window position** enabled it reopens where you last left it.

{% include figure.html id="history-window" alt="The History window, showing prompts and Claude's replies in order" %}

Ctrl+`+` and Ctrl+`-` cycle through five font sizes; Esc closes the window. The choice persists to `config.json`.

## Notifications

Get pinged when a session needs you — for example, when it finishes or sits waiting while you're away from your machine. The widget watches your keyboard and mouse, so a session that finishes while you're sitting right there stays quiet (you already saw it), and you only get a ping once you've stepped away. For things you need to act on, like a pending question, it also pings after a set time even if you're present, so nothing waits on you forever. The delay scales with how much there is to read: reacting to a one-line "push?" is quick, but a page-full answer takes a while to get through, and to your machine reading it looks the same as being away — you're not touching the keyboard either way. So the widget waits longer before pinging when the agent's last message is long, giving you time to finish reading before it decides you've missed it. Once the agent moves on — you answer the prompt and it resumes work — the message is deleted automatically, so your Telegram chat shows only the sessions still waiting on you. You can also get a heads-up when a session's context fills past a percentage you choose, so a long run doesn't quietly run out of room — and like the other alerts, that message clears itself once the context usage drops back down (a new task or `/clear`). And when you've burned through your 5-hour or 7-day usage limit, the widget can ping you the moment that window resets, so you know you're clear to pick back up without watching the bars — it only fires when you'd actually run the window most of the way down, not on every routine reset. It can also tell you when a session's terminal tab has stopped showing its status, which happens if you rename the tab yourself and it keeps that name from then on. That one waits a good while before pinging, because the row is already marked with a **≠** the moment the widget notices — long enough for you to spot it and reset the tab without your phone getting involved. It also tells you when two Claude Code sessions have been running in one folder for more than a minute, since one of them is usually a session you meant to close (see [Session identity](#session-identity)). Each message names the machine it came from, so with the dashboard on more than one computer you know which one to walk over to. Notifications are delivered via Telegram and stay off until you configure them. See [Settings](settings) for setup.

When you want nothing held back — you're watching for anything at all — the tray's **High alert** toggle sends every notification the moment it happens, skipping the away-detection and reading delays entirely. It applies to the session states (finished, blocked, error) and leaves the context-usage and usage-limit pings on their own schedule.

## Sessions another agent is running

When a coordinating agent such as a shepherd session briefs other sessions and reads their results itself, their turns are not yours to hear about. While it holds a session, that session's tab shows 🐑 instead of a status, its row reads **HERD**, and its status sends no notifications (finished, blocked or error); context-usage and other alerts about it still come. When the agent lets the session go, the real status comes back, so a session left waiting on a question for you pings as usual. A hold also ends when the session is cleared or ends, and on its own when the coordinating agent's process exits, or after 12 hours without being renewed.

## Keeping the Mac awake while an agent works

macOS only. Leave an agent running, step away, and the Mac's idle timer can put it to sleep mid-task — the turn dies with "Your computer went to sleep mid-response", and on battery that can happen within a minute of you walking off. The widget holds sleep off for as long as an agent is actually working and lets go once they have all finished. It is on out of the box, under the tray's **Keep awake while working**.

Only the idle timer is held off. The screen still goes dark on its own schedule, and the Mac still sleeps for every other reason — you close the lid, the battery runs low, it gets too hot. It cannot leave a laptop awake in a bag, which is why it needs no setup and leaves nothing behind to undo.

An agent that stops responding rather than finishing does not hold sleep off forever: a session that has gone quiet for long enough is treated as done with. The wait before that is deliberately long, because from the outside a single slow step — a long build, or work handed to a sub-agent — looks exactly like a stuck one. See [Settings](settings#keeping-the-mac-awake-while-an-agent-works) for the timings.

## Keeping the Mac awake with the lid closed

macOS only. Shut the lid on a working agent and the Mac sleeps, taking the agent's task with it — which is exactly what happens when you pick the laptop up and walk somewhere. The tray's **Keep awake with lid closed** submenu holds sleep off while an agent is still working, so a closed laptop keeps going on the way between desks.

Because it's a big lever — a Mac that can't sleep also can't fall asleep to cool down or to save a dying battery — every hold is bounded. The clock starts when you close the lid, not when the work started, so shutting the lid always buys you a full window, and opening it again resets the clock for the next leg. When the window runs out, or the agent finishes, or the battery falls too low, the Mac goes back to sleeping normally on its own.

**Start now** begins a hold immediately whatever else is set — the one to reach for when you're about to pick the laptop up and off is otherwise fine. While it runs it shows the time remaining, and the tick sits on it rather than on the setting underneath, so the menu always tells you whether the Mac is actually being held. Below it, three settings decide how eager it is on its own: **off**; **on battery only**, which skips it while you're plugged in at a desk; and **always**, whenever an agent is working. Picking one of those ends a hold you started by hand. The window is the same either way — the submenu title shows how long it is — and the setting decides *when* a hold starts, never how long it lasts. The window length and the battery cut-off are yours to set — see [Settings](settings#keeping-the-mac-awake-with-the-lid-closed).

macOS has no ordinary way to do this — the setting it needs is one only an administrator can change — so the first hold asks for your password once, and then never again. Turning the feature off doesn't require your password, and the widget puts the setting back the moment it stops needing it, including if it's force-quit or the Mac restarts. If you'd rather not leave that permission in place at all, [Settings](settings#undoing-the-one-time-setup) shows how to take it back out.

## Usage limits

The header shows two bars tracking your Anthropic usage against the rolling 5-hour and 7-day rate limits, so you can see how much headroom is left before you hit a cap. On a plan with no 5-hour limit the header shows the 7-day bar alone, across the full width with twice the segments.

You can also surface a limit right on the tray icon, via the tray's **Tray usage badge** submenu — for the 5-hour or 7-day bucket, in one of two styles: **lights** recolor the dashboard's traffic-light icon, its three lamps stepping from green through amber to red as the bucket fills; or **number** shows the percentage itself, switching to the all-red light at 100%. Either way the icon's hover tooltip shows each limit your plan has. Off by default. On a plan with no 5-hour limit the 5-hour choices leave the submenu, and a badge set to one moves to the 7-day bucket in the same style.

When the badge is on, the tray icon also flags the moment any session's context usage crosses a threshold you set — an at-a-glance warning that an agent is filling its context, right in the tray. The light styles gain a red border; the number style draws the digits over a red background. It's on by default — the tray's **Show high context usage** checkbox turns it off. See [Settings](settings) for the threshold.

{% include figure.html id="tray-badges" alt="The tray icon in each badge style: the traffic light at three fill levels, the percentage in green and then red, the all-red light at 100%, and the context warning on each style, a red border round the light and a red plate behind the digits" %}

## Work intensity

A separate window — opened from the tray's **Work intensity** item — charts how hard your agents have been working over time. Each bar covers a short slice of time and grows taller the busier that slice was, while its colour shows how much of the weekly limit was left at the time — green with plenty to spare, turning yellow and then red as it runs out. A thin blue line marks each moment the weekly limit reset. A **Days** view lays out one week as seven rows, one per day; a **Weeks** view gives one row per week and scrolls back through your history. With [multi-device sync](#multi-device-sync) configured, the chart covers your other devices too, so it shows the work done on the account as a whole rather than just here.

{% include figure.html id="work-intensity" alt="The Work intensity chart in its Days view — one row per day, ten-minute bars, and each row's active time, tokens and share of a day's quota in the right margin" %}

The bars count the work itself, from Claude Code's own records: because that isn't a share of anything, it stays comparable when your quota changes — switching plans or a promotional bump leaves it alone. It reaches back as far as Claude Code's stored history — beginning at the first week with real work in it, because the oldest weeks it can reach are usually a session or two and draw as an empty row — and slices with nothing recorded are marked as unknown rather than shown as idle.

Beside each row are its numbers: how long your agents were busy, how much work that came to, and what it cost of your weekly limit. In the **Days** view that cost is measured against a day's even share of the week, so a heavy day reads past 100%. The last of those comes from the usage counter rather than from the records behind the bars, so it's there for days the bars can say nothing about.

## Multi-device sync

Run the dashboard on more than one computer and each one can show the sessions from all of them. Sessions from another device appear in the same list with a small badge carrying that device's name, with everything a local row has — live status, the task in view, the context usage, the History window recap, and whether you've [already read](#finished-and-not-yet-read) it. Renaming a remote row changes the name on the device where you renamed it, while alerts for a session fire only on the device it runs on, so you never get the same ping twice. When a device goes offline, its rows disappear from the other dashboards shortly after. Each device also shares its usage history and its record of work done, which the others fold into their [Work intensity](#work-intensity) chart — filling the stretches their own app wasn't running, and covering work done on a machine you aren't sitting at. The usage bars share too: when one device has just checked your limits, the others show its figures instead of asking again, so the usage service is asked about once per check interval however many devices you run. Whichever device checked last keeps checking; if it goes to sleep or closes, another takes over.

The devices need to reach each other over the network — the simplest way across different networks is a VPN like [Tailscale](https://tailscale.com/). Sync stays off until you configure it, and once it's on the widget normally listens only on your Tailscale network and your own computer, so a shared cafe or hotel network can't reach it; a shared password is checked on top of that. If the widget starts before your VPN is up it falls back to listening more widely for that session, and says so in its log; it still turns away addresses outside your VPN's range, though on the handful of home and mobile networks that hand out addresses from that same range the shared password is what's protecting you there. If your devices reach each other some other way, `bind_scope` opens it up — see [Settings → multi-device sync](settings#multi-device-sync).

Sync also carries an optional second capability: an agent on one machine can send a **message** to an agent on the other, which starts a turn in that session the way a prompt you typed would. This is off unless you turn on `accept_messages` on the receiving device — deliberately separate from sync itself, because seeing what your sessions are doing and letting the other machine set them working are different things to agree to. In the receiving session's terminal the message shows as a single line naming its sender, which you can expand to read in full. The agent that receives one is told where the message came from and how to answer it, so a reply comes back the same way — as a message that starts a turn on the original machine. There is nothing to wait on or check: an answer either arrives or it doesn't. How much of the sender it can trust depends on you. If you tell the widget which Tailscale machine each of your devices is (see [Settings](settings)), it confirms the message really came from that computer and says so. The sending widget also works out which session sent a message from the program that handed it over, rather than taking a name it was told, and the receiving session can look the message up by its id to check it. That holds against anything that only claims a name, not against software of yours set on pretending to be a session, so a message is never treated as you asking. What the sender gets back says only what was actually observed: that the message was written to the session's inbox. Whether the agent then accepts it isn't visible from the other machine, so nothing claims it was delivered.

A message can only ever reach an agent that's already running, so one sent to a project you don't happen to have open would normally come back saying nothing was delivered. The widget can answer that differently: it starts a session in the project folder. A message from another of your computers is then delivered into it; an agent on the same computer is told the session is up and sends its message itself. The session is an ordinary one. On a Mac it opens in a terminal tab, which stays open after the conversation is over and is waiting when you come back to the machine; on Windows it runs in the background, and you join it from that folder. A session started on Windows also gets a background tab where the agent that asked for it runs — in agwinterm when that agent is on Windows, a `⇄` tab in agterm when it's on the Mac — so it's there for you to read. The same `⇄` tab opens for a Windows session that was already running in the background when a message reaches it from an agent on the Mac, or from a Windows session you're watching in a `⇄` tab, unless a `⇄` tab already shows it.

It starts one only in a folder Claude Code trusts, which includes a git worktree of a trusted project that no session has run in yet, and only where exactly one folder on that machine matches the project's name. Any agent on this computer, or on one of your devices this one knows by its Tailscale name, can start one this way, and [Settings](settings#starting-sessions-on-request) spells out what that covers.

## Configuration

The common toggles — always on top, save position on exit, start with the system, history font size, and more — are right-click items in the tray menu. They're backed by a `config.json` file in the app data directory, which the widget reloads as soon as you save it (no restart needed, except for the server port). The file also holds settings that aren't in the tray, like the usage color palette, notification options, and conversation-parsing tweaks.

See [Settings](settings) for the tray menu and the full `config.json` reference.
