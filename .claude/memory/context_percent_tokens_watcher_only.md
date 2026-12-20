---
name: context_percent_tokens_watcher_only
description: input_tokens (hence context_percent and every context-% feature) comes from the transcript watcher, plus a resumed SessionStart's context_tokens; None post-restart until then
metadata:
  type: project
---

`input_tokens` — and therefore `context_percent` and every context-% feature (Telegram/tray context alerts, the terminal-title ` [N%]` suffix) — is populated by the transcript watcher parsing usage lines from the JSONL. The one hook that carries tokens is a `SessionStart` with `source: resume`, whose `context_tokens` (measured on 2.1.353, 2026-12-19) fills it before the watcher reads a reply. A `Stop` (2.1.345+) carries the window size, not the tokens.

Verification/testing consequences:

- **Post-restart it's `None`.** Right after a deploy/app restart, `input_tokens` is `None` for every session until it next produces assistant output, so `context_percent` returns `None` and context-% features render nothing. You cannot observe them immediately after a deploy — wait for a real session to emit, or drive one.
- **Synthetic hook events can drive them only through a resumed start.** A fake-cwd session ([[debug_synthetic_hook_events]]) has no tokens unless its synthetic `SessionStart` says `source: resume` with a `context_tokens`, and needs a `model` with a known window too; so it never shows a percentage. Useful only to force a global `emit_sessions_updated` → `terminal_title::sync` over the *other* (real) sessions.
- To see a context-% feature live, use a real session that has produced output and is above the threshold.

Related gotcha found the same session: config hot-reload (`config_watcher`) does **not** re-sync terminal titles — `terminal_title::sync` runs only inside `commands::emit_sessions_updated`, so a changed `terminal_title_context_percent` / `terminal_titles` takes effect on the next session activity, not the instant the config is saved (same trait as the `terminal_titles` tray toggle).
