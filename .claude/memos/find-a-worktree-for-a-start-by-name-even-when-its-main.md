---
created: 2026-12-23 01:48:48
---

# Find a worktree for a start by name even when its main checkout has never had a session

session_launcher::known_dirs finds worktrees only through the main checkouts Claude Code's ~/.claude.json index lists (worktrees::worktrees_of over each indexed main checkout). A worktree whose main checkout has never had a Claude Code session there is invisible, so a relayed start, /api/message's local start or /api/session/notify's start by project id answers unknown_project for it. Next step: decide whether to enumerate worktrees from another source (for example the projects_root tree, scanning each child repo's .git/worktrees), and whether a start there is even wanted, since Claude Code would show its trust prompt for an untrusted main checkout anyway (start_untrusted_repository). Found while building the worktree start on 2026-12-23.
