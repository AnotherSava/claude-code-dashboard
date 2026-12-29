---
name: windows_holder_caller_trace
description: On CHROME, holder-session claude.exe runs under WSL interop wsl.exe; a `!` command's loopback call traced to no Claude session (opener=Person) while a Bash-tool call did
metadata:
  type: project
---

On the Windows box, every remote-session holder agent is a Windows `claude.exe --continue` whose parent
chain is `wsl.exe <- wsl.exe <- pythonw.exe <- svchost.exe`: tmux in WSL starts it through interop. Its
direct children are only its MCP servers (`cmd.exe` running npx, `node.exe`). Read 2026-12-28 over SSH
with `Get-CimInstance Win32_Process`.

The same kind of holder session gave two caller verdicts on `POST /api/session/open`. An agent's Bash-tool
run of `peer_relay.open_session` logged `opener=Session` (2026-12-28 22:14 UTC), and a user-typed
`!worker` logged `opener=Person` (2026-12-29 01:58 UTC). So `caller::called_from_claude` found no
`claude.exe` above a `!` command's process. Why is not known. Finding out needs the process chain
captured during a live `!` run; between runs nothing is left to inspect.

**How to apply:** do not derive the requesting session from the caller trace for a `!` command on
Windows. That is why `requester_dir` travels in the request body (see `http_server::place_started_tab`).
Reading CHROME's `widget.jsonl` from the Mac: `ssh` into its default cmd.exe shell and run
`powershell -NoProfile -EncodedCommand <utf-16le base64>`, since quoting a `|` pattern through cmd fails.
