---
name: ci-clippy-follows-latest-stable
description: build.yml runs clippy on dtolnay/rust-toolchain@stable while this machine's toolchain moves only on rustup update, so a newer stable's lints fail CI after a green local gate
metadata:
  type: project
---

`.github/workflows/build.yml` installs `dtolnay/rust-toolchain@stable` and runs `cargo clippy --all-targets -- -D warnings`. No `rust-toolchain.toml` pins the version, so CI always gets the newest stable while a workstation keeps whatever `rustup update` last installed. On 2026-11-27 the local gate passed on 1.95 and CI's Windows clippy failed on lints the newer release added (`chunks_exact` → `as_chunks`, `result_large_err`); fixed in 10c829f after `rustup update`.

**Why:** a green `.claude/commit-checks.sh` does not prove CI's clippy will pass.

**How to apply:** when CI clippy fails on code the local gate passed, run `rustup update` first, then re-run the gate. Pinning the toolchain was offered to the user and left undecided.
