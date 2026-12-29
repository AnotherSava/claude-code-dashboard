---
created: 2026-12-28 20:18:50
platform: macos
---

# Confirm the agterm project picker still opens a never-trusted folder at its trust prompt

c9a5039 made POST /api/session/open refuse an untrusted folder for a caller under a Claude Code session and waive the check for a caller with none, such as the agterm picker (integrations/pick-local-session.py). Windows checked it with unit tests only. On the Mac: press the picker chord, choose a folder Claude Code has never trusted, then check widget.jsonl's decision=session_open line reads opener=Person with outcome started and the new tab shows the trust prompt. If it reads opener=Session or refuses, the picker has a Claude Code process above it; tell the tauri-dashboard session on CHROME.
