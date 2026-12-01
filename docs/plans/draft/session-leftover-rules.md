# Stopping what a session leaves running, by per-repo rules

Status: **built 2026-11-29** (`src-tauri/src/leftovers.rs`, `src-tauri/src/proc_env.rs`). The user decided the behaviour, and a shepherd session reviewed the mechanics.

## Why

A session's leftovers are stopped at its end only while they are still its descendants (`session_leftovers::Tracked`), and a daemon whose spawner exits at once is not. Measured 2026-11-29: an emulator session started BlueStacks' adb server (`HD-Adb.exe … fork-server server`). The adb client that spawned it exited immediately, and `Tracked::record` replaces each agent's set with that tick's current descendants, so the server dropped out of it. The session ended, `session_leftovers` stopped 26 other processes, and the server kept running in the project folder, which blocked renaming the folder.

## How a process is tied to a session

Every process a session's Bash tool starts inherits the session's environment, and a detached child keeps it. Measured on Windows (the BlueStacks adb server, and this dashboard after a deploy) and on macOS (a `nohup` double-forked process, and the deployed dashboard), each carried `CLAUDE_PID` and `CLAUDE_CODE_SESSION_ID`. On both machines another process of the same user could read them: a PEB read on Windows (WOW64 included), `ps eww` on macOS.

A process is related to a row when one of these holds:

- Its `CLAUDE_PID` is a pid that has been a member of the row. Each remembered member is stored as a pid plus that process's creation time, in a small per-row history persisted in app data. A process is attributed to the member with its pid whose creation time is the latest one before the process's own, which settles a pid reused across rows or across reboots.
- It has no `CLAUDE_PID`, and its `CLAUDE_CODE_SESSION_ID` is an id the row has held.

Excluded: this dashboard's own lineage, live Claude Code processes, processes created before the oldest remembered member of any row, processes still below a live Claude Code process, which `Tracked` stops at the session's end as before, the processes of an announced dev server, this dashboard's own hook and what runs under it, since on an exit its `SessionEnd` outlives the agent, and a Windows console host, which exits with the process whose console it hosts.

The environment read extracts only those two variables. The block also holds `CLAUDE_CODE_MESSAGING_TOKEN`, so it is never logged or kept, and a comment and a test at the read say so. A process whose environment cannot be read, being elevated or protected, is logged as "could not read" and treated as unrelated: never as unruled and never as close.

Reading the environment: on Windows, `NtQueryInformationProcess` and `ReadProcessMemory` over the PEB, native and WOW64. On macOS, the `KERN_PROCARGS2` sysctl. Each process is read once, cached by pid and creation time.

## The rules file

`.claude/dashboard.json`, the nearest one above the session's directory, else at the repository root (or the directory itself outside a repository), committed where the folder is a git repository. It holds per-project dashboard data, one section per feature, and leftovers is the first:

```json
{"leftovers": {"rules": [
  {"image": "HD-Adb.exe", "args": "fork-server", "action": "close"},
  {"image": "claude-code-dashboard.exe", "action": "keep", "show": false}
]}}
```

- `image` matches the executable's basename, case-insensitively on Windows. The optional `args` is a substring of the command line.
- `action` is `close` or `keep`. The first matching rule decides, and a process no rule matches is unruled.
- `show` says whether the session's info line lists the process. It defaults to listed for a `close` rule and to not listed for a `keep` rule, and an unruled process is always listed.
- The optional `label` is what that line calls the process, for example `adb`. Without one the line uses the executable's name without its extension.
- The file is re-read on every 15-second pass, so a rule written by a session takes effect at the next pass.

## A pass every 15 seconds

Beside the `dev_servers` worker, for each live row: it lists the related processes with their verdicts, and writes the processes it lists onto the session's info line through `show_servers`, after a `⚙`, by label, each name once, with no pid and nothing to open. A line takes new processes only while its row is DONE or CLEAN; at WORK, WAIT, BLOCK or ERROR it only drops the processes that exit, since a working session starts and ends many. The same entries ride the sync push, so a `⇄` tab on the other machine shows them.

## At each kind of end

| End | What happens |
|---|---|
| `/clear`, from anyone, the shepherd included | Nothing. The session goes on in place. |
| An end the user made: `SessionEnd`, or the reaper after exit, Ctrl-D or a closed tab | `on_session_end` stops close-ruled processes, by pid, after checking the image and creation time are unchanged. Keep-ruled processes are left alone. Unruled processes keep running and are recorded as pending for the project in app data. |
| The next session in that project | As soon as it registers an inbox, the dashboard sends it one message listing the pending processes, which starts a turn; context handed over at `SessionStart` was tried first and waited for the user's first prompt. The agent asks its user about each one with `AskUserQuestion`, whether to close or keep it and whether the line lists it, so the row reads BLOCK, and adds a rule to `.claude/dashboard.json`. The next pass then stops what was ruled close. A pending process that has died is dropped. |
| A dashboard-started close: the idle close, or `/exit` through `POST /api/session/command` | When a related process is unruled, nothing closes. The route answers `refused` with `leftovers_unruled` and the list. The idle close writes one frame into the session's own inbox carrying the same ask-and-record instruction. Once every related process has a rule, the close proceeds as today. The asking turn moves the row off CLEAN, so the idle close waits until the row is CLEAN again. |

The command lines carried into the inbox frame are strings a process chose. They go through the relay's `header_safe` treatment and are fenced, so a command line cannot read as an instruction.

Announced dev servers stay outside the rules. They are stopped by port at a real end, as today.

Every verdict is logged under `session_leftovers`, with an outcome of `stopped`, `stop_failed`, `kept`, `pending` or `unreadable` and the rule or the reason, and every question put to a session with `asked` or `ask_failed`.

## Tests

- The environment parse extracts only the two variables.
- Attribution, including a pid present in two rows' histories.
- An unreadable environment comes out as unrelated.
- Rule matching, and the verdict at each end.
- A dashboard close is refused while a process is unruled.
- The fencing of command lines.
