---
created: 2026-12-28 20:18:50
---

# Apply the untrusted-folder check on Windows to an agent that opens a session through a shell script

On Windows, POST /api/session/open skips the untrusted-folder check for any caller started through a shell script, an agent running `worker` included: caller::called_from_claude finds no claude.exe above it, so it reads as Opener::Person. The logged cases, the measured parent chains and what is still unmeasured are in project memory windows_holder_caller_trace.

Next step: design how session_open recognizes such a caller, then implement it with tests. A missing parent pid cannot simply mean Opener::Session, because a parent that has exited is also normal above a person's own terminal.

When it is closed, correct every place that describes the gap:

- docs/pages/development/http-api.md, POST /api/session/open and the `caller_not_in_session` row, if `caller::resolve` changes with it
- the `Opener::Person` comment in session_launcher.rs
- the `requester_dir` comment in http_server.rs, to recheck
- the `workspace_memory.rs` section of docs/pages/development/design/sessions-and-processes.md
- .claude/memory/windows_holder_caller_trace.md and its line in .claude/memory/MEMORY.md

To measure the `!` half first: on CHROME, write a Python probe that prints its own ancestor chain with creation times (Get-CimInstance Win32_Process, from os.getpid() up) and a `#!/bin/sh` script that execs it, then have the user type both forms in a holder session, `!python <probe>` and `!<script>`. A direct run that reaches claude.exe leaves the script as the only cause; one that does not shows a second break under `!`. Do not probe with `!python` alone, which skips the wrapper.
