---
created: 2026-12-28 20:18:50
---

# Apply the untrusted-folder check on Windows to an agent that opens a session through a shell script

On CHROME, POST /api/session/open logged opener=Person for a user-typed `!worker` in a remote-session holder session (2026-12-29 01:58 and 20:30 UTC), and opener=Session for an agent's Bash-tool call from the same kind of session (2026-12-28 22:14 UTC). The two were launched differently: the agent ran `python ~/.claude/skills/worker/scripts/worker.py`, while `worker` on PATH is `~/.claude/skills/worker/bin/worker`, a `#!/bin/sh` script that does `exec python .../worker.py`. caller::called_from_claude walks the loopback client's owner pid up to a live claude.exe, stopping at a pid missing from the process table, at a parent created after its child, or at one whose creation time cannot be read.

Measured 2026-12-29 from a plain Bash-tool call, no `!` involved: a direct `python` reached claude.exe through three bash.exe, while the same script behind a `#!/bin/sh` + `exec python` wrapper read python.exe <- sh.exe <- a pid that no longer exists, so the walk ends and the caller reads as a Person. Dropping `exec` does not help: an sh script without it, a `#!/usr/bin/env bash` script and `bash script.sh` all ended at a missing pid too, so any shell script file breaks the chain. Not measured: whether `!` breaks it on its own as well.

Next step: design how session_open recognizes such a caller, then implement it with tests. A missing parent pid cannot simply mean Opener::Session, because a parent that has exited is also normal above a person's own terminal. When it is closed, remove the sentences describing the gap from docs/pages/development/http-api.md (POST /api/session/open) and the `Opener::Person` comment in session_launcher.rs, and recheck the `requester_dir` comment in http_server.rs.

To measure the `!` half first: on CHROME, write a Python probe that prints its own ancestor chain with creation times (Get-CimInstance Win32_Process, from os.getpid() up) and a `#!/bin/sh` script that execs it, then have the user type both forms in a holder session, `!python <probe>` and `!<script>`. A direct run that reaches claude.exe leaves the script as the only cause; one that does not shows a second break under `!`. Do not probe with `!python` alone, which skips the wrapper.

The tab routing no longer depends on the trace (requester_dir), but the trust check for session_open does: any caller started through a shell script, an agent running `worker` included, is waived as a Person. See project memory windows_holder_caller_trace.
