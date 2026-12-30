---
layout: default
title: Design notes
parent: Development
nav_order: 5
has_children: true
---

Most of this code's rules exist because a simpler version failed in use. These notes record, module by module, how each part works, which designs were tried and rejected, and what was measured. Read a module's section before changing it.

Each page covers one group of modules in `src-tauri/src/`. Most modules have a section of their own; a small one is described in the section of a module that uses it.

- [Rows and state](design/rows-and-state) — how hook events and transcripts become a row, and which session a row follows.
- [Sessions and processes](design/sessions-and-processes) — finding, starting, restoring and closing sessions, and cleaning up what they leave running.
- [Terminals](design/terminals) — the adapter seam, tab titles, context lines and tints, and each terminal's adapter.
- [Attention](design/attention) — which finished sessions you have read, and tabs whose title stopped following their session.
- [Other machines and services](design/machines-and-services) — sync, messages between machines, local services and dev servers.
- [Usage and tokens](design/usage-and-tokens) — the usage poller, its cache and history, and token counts from transcripts.
- [Widget, tray and notifications](design/widget-and-notifications) — the windows, the tray, Telegram pings, the sleep holds, and the log tags beyond a row's status.

A change to a module updates its section in the same commit. Write one sentence per line: git merges by line, so two edits to different sentences then merge without a conflict.
