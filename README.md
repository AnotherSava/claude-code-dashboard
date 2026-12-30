# Claude Code Dashboard

*A live monitor for your Claude Code sessions.*

A desktop app for Windows and macOS — a compact always-on-top widget that lists your agents with each one's current status and the task it's working on. The header tracks your 5-hour and 7-day Anthropic usage limits.

| Windows | macOS |
| --- | --- |
| ![The widget's agent rows with the 5-hour and 7-day usage bars in the header (Windows)](docs/screenshots/hero-windows.png) | ![The widget's agent rows with the 5-hour and 7-day usage bars in the header (macOS)](docs/screenshots/hero-macos.png) |

## Features

- **Notifications** — Telegram pings you when an agent finishes or is waiting while you're away from your machine — staying quiet when you were there to see it — when a session's context fills past a threshold, when a heavily-used usage limit resets, when a terminal tab stops showing its session's status, or when two sessions keep running in one folder.
- **Color terminal tabs** — each session's status appears as a symbol in its terminal tab — with its context usage once it climbs high — so you see who needs you even without the widget on screen. In agterm (macOS), and in agwinterm builds that can colour a session (Windows), a session running a model other than your usual one also gets a coloured name in the sidebar.
- **Finished, and not yet read** — every finished agent shows DONE, brightly until you've looked at it and dimmed once you have, and any Telegram ping about it is deleted, so the bright rows are exactly what's still waiting for you. Read one on a synced machine and it dims on the others too. A session you've cleared has nothing left in it, and drops off the list on its own.
- **Sessions survive a restart** — update or reboot the widget and your agents are still listed, each at the status it was on, so a session parked on a question isn't invisible until you happen to go looking.
- **Worktree sessions under their project** — a session in a git worktree is listed under its project's session, and the project's terminal tab says when one of them is waiting on you. On the Mac its agterm tab moves under the project's tab too.
- **Multi-device sync** — track sessions running on your other devices the same way as local ones, and let your agents message each other across machines — starting a session on the other side if nothing is running there.
- **Open a project from agterm** (macOS) — bind a chord to a picker of your projects; the one you pick opens in the agterm workspace it was in last time, or its tab comes to the front if it is already running.
- **See and open a running dev server** (macOS) — a dev server started from an agterm session, or by an agent on your other machine you reach through a `⇄` tab, shows on that session's sidebar row while it keeps answering, and a chord opens its page over the session.
- **Keep awake while working** (macOS) — the Mac won't fall asleep out from under a running agent, so stepping away mid-task doesn't kill it. On by default.
- **Keep awake with the lid closed** (macOS) — carry the laptop to another room mid-task without the Mac sleeping and stopping the agent, for a bounded window you set.
- **Focus on the task** — once Claude resumes after a question, the row shows your original request, not the *yes* you typed.
- **Context usage** — each row shows how full the model's context is, colored green → amber → red as it fills, so you can tell at a glance whether `/compact` is due.
- **History window** — a recap of the work so far: your prompts and Claude's reply to each, with session boundaries marked.
- **Work intensity** — a separate window charting how hard your agents have been working over time, by day or by week, with each row's active time, work done and share of your weekly limit beside it.
- **Instruction adherence** — an opt-in tripwire that flags when a long-running agent stops honoring its standing instructions — coloring its name and pinging you — so you can look closer before trusting its output.

---

See full project documentation at **[anothersava.github.io/claude-code-dashboard](https://anothersava.github.io/claude-code-dashboard/)**:

- [Installation](https://anothersava.github.io/claude-code-dashboard/pages/install)
- [Features](https://anothersava.github.io/claude-code-dashboard/pages/features)
- [Settings](https://anothersava.github.io/claude-code-dashboard/pages/settings)
- [Development](https://anothersava.github.io/claude-code-dashboard/pages/development)
  - [Classification](https://anothersava.github.io/claude-code-dashboard/pages/development/classification)
  - [Sticky labels](https://anothersava.github.io/claude-code-dashboard/pages/development/sticky-labels)
  - [Data flow](https://anothersava.github.io/claude-code-dashboard/pages/development/data-flow)
  - [HTTP API](https://anothersava.github.io/claude-code-dashboard/pages/development/http-api)
  - [Design notes](https://anothersava.github.io/claude-code-dashboard/pages/development/design)
