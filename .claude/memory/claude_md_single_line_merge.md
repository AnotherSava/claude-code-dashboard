---
name: claude_md_single_line_merge
description: CLAUDE.md is a short module map; module detail goes to docs/pages/development/design/, and an edit made against the old one-line module map must be re-applied there, never merged
metadata:
  type: project
---

`CLAUDE.md` holds one short entry per module: what it owns and the rules a change must keep. How a module works, what was tried and what was measured is in that module's section under `docs/pages/development/design/`, written one sentence per line. `scripts/check-claude-md.py` fails the commit gate and the Docs workflow when the file or any one line passes its limit.

**Why:** every session reads the whole file at startup, and git merges by line. The module map was one line until 2026-12-30, had grown to 261,100 characters, and conflicted on nearly every pull between the two machines, since any two edits to it were the same hunk.

**How to apply:** put new module detail in the design page, in the same commit as the code. A clone or stash still holding an edit to the old one-line map cannot merge it: stash the file, `git merge --ff-only origin/main`, then re-apply each changed sentence to the module's design section, and drop the stash. Find the section by grepping the original sentence under `docs/pages/development/design/`. General stash mechanics are in the global learning `git-stash-pull-safety.md`. See also [[feedback_check_remote_before_fixing]].
