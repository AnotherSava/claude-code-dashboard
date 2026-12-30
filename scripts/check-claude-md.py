#!/usr/bin/env python3
"""Fail when CLAUDE.md outgrows its budget, in the whole file or in one line.

Every session here reads the whole file at startup, so its size is a cost each
of them pays. 40,000 characters is the per-file limit at which Claude Code warns
on a 200k-context model. The line limit is for git, which merges by line: two
machines edit this file, and changes to one long line always conflict.
"""
import sys
from pathlib import Path

MAX_CHARS = 40_000
MAX_LINE = 1_000


def problems(text: str) -> list[str]:
    found = []
    if len(text) > MAX_CHARS:
        found.append(f"{len(text):,} characters, over the {MAX_CHARS:,} limit")
    for number, line in enumerate(text.splitlines(), 1):
        if len(line) > MAX_LINE:
            found.append(f"line {number} is {len(line):,} characters, over the {MAX_LINE:,} limit: {line[:60]}...")
    return found


def main() -> int:
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[1] / "CLAUDE.md"
    text = path.read_text(encoding="utf-8")
    found = problems(text)
    for problem in found:
        print(f"{path.name}: {problem}")
    if found:
        print("Move how a module works, and why, to its section under docs/pages/development/design/.")
        print("CLAUDE.md keeps what the module owns and the rules a change must keep.")
        return 1
    longest = max(map(len, text.splitlines()), default=0)
    print(f"{path.name}: {len(text):,} of {MAX_CHARS:,} characters, longest line {longest:,} of {MAX_LINE:,}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
