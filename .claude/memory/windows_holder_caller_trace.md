---
name: windows_holder_caller_trace
description: On CHROME, holder-session claude.exe runs under WSL interop wsl.exe; a helper started through a shell script (`worker`) traces to no Claude session (opener=Person), a direct python call does
metadata:
  type: project
---

On the Windows box, every remote-session holder agent is a Windows `claude.exe --continue` whose parent
chain is `wsl.exe <- wsl.exe <- pythonw.exe <- svchost.exe`: tmux in WSL starts it through interop. Its
direct children are only its MCP servers (`cmd.exe` running npx, `node.exe`). Read 2026-12-28 over SSH
with `Get-CimInstance Win32_Process`.

The same kind of holder session gave two caller verdicts on `POST /api/session/open`. An agent's Bash-tool
run of `python .../worker.py` logged `opener=Session` (2026-12-28 22:14 UTC), and a user-typed `!worker`
logged `opener=Person` (2026-12-29 01:58 and 20:30 UTC). The launches differed: `worker` on PATH is a
`#!/bin/sh` wrapper that does `exec python .../worker.py`. Measured 2026-12-29 from a plain Bash-tool call,
a direct `python` reached `claude.exe` through three `bash.exe`, while the same script behind such a wrapper
read `python.exe <- sh.exe <-` a pid missing from the process table, where `caller::ancestry` stops. Dropping
`exec` does not help: an sh script without it, a `#!/usr/bin/env bash` script and `bash script.sh` all
ended at a missing pid too. So any shell script file makes the caller a Person, for an agent as much as for
a `!` command. Whether `!` also breaks the chain by itself has not been measured.

**How to apply:** do not derive the requesting session from the caller trace on Windows for a helper that
may be started through a shell script or a `!` command.
That is why `requester_dir` travels in the request body (see `http_server::place_started_tab`).
Reading CHROME's `widget.jsonl` from the Mac: `ssh` into its default cmd.exe shell and run
`powershell -NoProfile -EncodedCommand <utf-16le base64>`, since quoting a `|` pattern through cmd fails.
