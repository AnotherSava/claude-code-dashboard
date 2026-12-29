---
created: 2026-12-28 20:18:50
---

# Find out why a `!` command in a Windows holder session traces to no Claude session

On CHROME, POST /api/session/open logged opener=Person for a user-typed `!worker` in a remote-session holder session (2026-12-29 01:58 UTC), while an agent's Bash-tool call of the same helper from the same kind of session logged opener=Session (2026-12-28 22:14 UTC). caller::called_from_claude walks the loopback client's owner pid up to a live claude.exe, stopping at a parent created after its child or whose creation time cannot be read. Holder claude.exe processes run under WSL interop (wsl.exe <- wsl.exe <- pythonw.exe). Next step: on CHROME, run a long `!` command (e.g. `!python -c "import time; time.sleep(60)"`) in a holder session and, while it runs, dump its ancestor chain with creation times (Get-CimInstance Win32_Process) to see where the walk breaks. The tab routing no longer depends on it (requester_dir), but the trust check for session_open does: a `!` caller is waived as a Person. See project memory windows_holder_caller_trace.
