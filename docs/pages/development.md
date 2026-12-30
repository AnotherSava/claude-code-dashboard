---
layout: default
title: Development
nav_order: 2
has_children: true
---

## Setup

### Prerequisites

- **Rust** 1.70+ (`rustup default stable-msvc` on Windows; `rustup default stable` on macOS).
- **Node.js** 24, as `.nvmrc` and `engines.node` both say. The range is enforced rather than advised — `.npmrc` sets `engine-strict=true`, so `npm install` on another major exits `EBADENGINE` instead of warning and carrying on.
- **npm** is pinned by `packageManager` in `package.json`. Run `corepack enable npm` and npm shims itself to that exact version; plain `corepack enable` covers yarn and pnpm only, so without the explicit form the pin is silently ignored. Run it again after every Node upgrade — the upgrade replaces the Node install and takes the shim with it, after which `npm -v` quietly answers with the bundled npm while `package.json` still reads correctly. Comparing `npm -v` against the field is the only check that sees it.
- **Platform toolchain**:
  - **Windows**: Microsoft C++ Build Tools (Visual Studio Installer → "Desktop development with C++") and WebView2 (preinstalled on Windows 10 1803+; the installer fetches it if missing on older machines).
  - **macOS**: Xcode Command Line Tools (`xcode-select --install`). WKWebView ships with the OS — nothing to install.

### Install

```bash
git clone git@github.com:AnotherSava/claude-code-dashboard.git
cd claude-code-dashboard
npm install
```

### Run from source

```bash
npm run tauri dev
```

Compiles the Rust backend, starts Vite, and launches the native window. Frontend edits hot-reload; Rust edits trigger a rebuild on save.

The dev server's port is not written into the repo. Instead `scripts/dev.mjs` settles it at launch and hands the same number to Vite and to the Tauri CLI, so the server and the webview cannot disagree about the address. It prints which of three sources answered:

- **`PORT` from the environment**, if you set one. This outranks the other two.
- **A ports registry outside the checkout**, where the maintainer's machine has one installed.
- **The OS**, which names a free port. This is what a fresh clone gets, and it means `npm run tauri dev` works with nothing else set up. The number changes every run, and because it is claimed about a second after it is picked, something else can take it in between — Vite then stops with `Port <n> is already in use` instead of moving elsewhere, so re-run and a different number is chosen.

A registry that is installed but unreadable stops the run instead of falling back, since a port nothing allocated would collide with whatever that registry has recorded.

To fix the number yourself:

```bash
PORT=1420 npm run tauri dev                      # bash / zsh
$env:PORT="1420"; npm run tauri dev              # PowerShell
set PORT=1420                                    # cmd.exe, then: npm run tauri dev
```

The `devUrl` committed in `src-tauri/tauri.conf.json` is replaced on every dev run through `--config` and is not the port — it is only read by something that bypasses `npm run tauri`.

Running `npm run dev` on its own starts Vite with no port settled, so it refuses rather than binding Vite's own default at an address nothing else was told. It is the `beforeDevCommand` the Tauri CLI invokes, not an entry point of its own.

## Commands

- `npm run tauri dev` — dev build with HMR.
- `npm run tauri build` — release build; bundles land in `src-tauri/target/release/bundle/` (`nsis/` on Windows, `dmg/` on macOS).
- `npm run check` — TypeScript + Svelte check (no build).
- `npm run tauri icon <path/to/1024.png>` — regenerate the Windows / macOS icon set from a source PNG.
- `cargo test --manifest-path src-tauri/Cargo.toml --lib` — Rust unit tests (state machine, transcript parser, merge policy, Claude adapter, label policy).
- `RUSTFLAGS="-D warnings" cargo check --manifest-path src-tauri/Cargo.toml --all-targets` — compile every target, in both configurations, with warnings as errors. The test run above sees only the test cfg, and `--lib --tests` never performs the bin's plain build, so this is the only command that catches an item in `src/main.rs` that is live under `cfg(test)` and dead without it.
- `cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings` — clippy with warnings as errors. The lints this crate turns off are listed with their reasons under `[lints.clippy]` in `src-tauri/Cargo.toml`. CI runs the newest stable clippy, so after a toolchain release it can report lints an older local toolchain does not have; `rustup update` brings the two back in line. CI and the commit gate run it on Windows only, since the macOS baseline has not been triaged, so on a Mac it can fail on lints nobody has cleared yet.
- `bash .claude/commit-checks.sh` — everything CI will run, in CI's order, in under half a minute on a warm cargo cache, plus the checks that read files under `~/.claude/` and so cannot run on a runner at all: the conventions checker, and an assertion that the shared scripts the screenshot capture shells out to still resolve — by path, and on Windows also by the function and parameter names the captures call. Without a `~/.claude` tree those checks print NOT COVERED instead of failing, so the gate runs in a clone that has no dotfiles. It ends with a notice rather than a check: the wire-shape arm exits 0 whatever it finds, and warns when the change set adds a serialized field to `http_server.rs` or `sync.rs`, because `peer_relay.py`, the capture scripts and the other machine's dashboard go on reading the old shape until this machine deploys. Run it before committing.

The dev profile carries line tables rather than full DWARF (`[profile.dev]` in `src-tauri/Cargo.toml`, with dependencies at `debug = 0`), and that profile is what `cargo check`, `cargo test --lib` and rust-analyzer all build. A backtrace still names its files and lines; what goes is variable and type inspection in a debugger, which nothing here depends on. Full DWARF was 82.8% of the bytes of every object file in the graph and had taken `target/debug` to 38 GB.

## Architecture

The app pairs a Rust backend (Tauri v2) with a Svelte 5 + Vite frontend rendered in the system webview (WebView2 on Windows, WKWebView on macOS). The Rust side owns all state and external I/O; the frontend is a pure view that subscribes to Tauri events and issues invoke-style commands for window control. External tools integrate via an embedded `axum` HTTP server on `127.0.0.1:9077`, bypassing the frontend entirely.

The source-of-truth `AgentSession` state lives behind a `Mutex` in Rust. Hook events reach it through `state::apply_set`, which enforces the sticky-label rules, the working-time accumulator and the task boundary in one place whatever the origin. The other writers each own one narrow transition and never choose a label: the transcript watcher's promotion to working, the `Interrupt` hook's Esc-cancel revert, the WAIT backstop, the liveness reaper's member drop and row removal, the hand-over that settles a row to done when its main session leaves, a restart's restore, and a subagent's permission prompt. Sessions running on another device arrive pre-enriched over sync and live in a separate map; `commands::resolved_snapshot` is the one place the two sets combine.

## Project structure

Under the repo root `claude-code-dashboard/`:

- `src/` — Svelte frontend (Vite)
  - `App.svelte` — top-level layout, subscribes to Tauri events
  - `HistoryApp.svelte` — root component of the history window
  - `AboutApp.svelte` — root component of the About window (Help → About)
  - `IntensityApp.svelte` — root component of the Work intensity window
  - `main.ts` — mount entry point
  - `lib/`
    - `types.ts` — shared TS types and display helpers
    - `api.ts` — invoke / listen wrappers
    - `components/`
      - `SessionList.svelte` — list container, empty-state
      - `SessionItem.svelte` — per-row rendering (status badge, timer, tokens, label)
      - `SetupPanel.svelte` — onboarding panel: bundled hook snippet, copy-to-clipboard, hide affordance
      - `LimitBar.svelte` — header 5h / 7d usage bar (segmented fill, percent + timer caps)
- `src-tauri/`
  - `Cargo.toml` — Rust deps: tauri, axum, notify, tracing, serde, reqwest, chrono, open
  - `tauri.conf.json` — NSIS + DMG bundle targets, WebView2 bootstrapper, window config
  - `capabilities/default.json` — capability-based permissions for the main window
  - `src/`
    - `main.rs` — entry; calls lib::run()
    - `lib.rs` — Builder: plugins, state, commands, setup hook
    - `state.rs` — AgentSession struct, apply_set sticky-label machine
    - `config.rs` — Config struct, load/save, ConfigState wrapper
    - `config_watcher.rs` — notify watcher for config.json hot-reload
    - `commands.rs` — Tauri commands + event emitters
    - `setup.rs` — embedded Python hook + settings.json snippet builder for onboarding
    - `http_server.rs` — the loopback axum server: `/api/event`, `/api/agents`, `/api/message`, `/api/message/received`, `/api/window`, `/api/session-clean`, `/api/project/rename`, `/api/session/open`, `/api/session/notify`, `/api/session/command`, `/api/session/control`, `/api/session/tabs`, `/api/dev-server`
    - `local_services.rs` — programs registered in `local_services.json` that may message their own project's session through `POST /api/session/notify`, each with its own revocable token
    - `sync.rs` — multi-device session sync: source- and token-gated listener, metadata push, receiver-driven pulls
    - `tailnet.rs` — asking Tailscale which machine a connection came from, instead of trusting its envelope, and removing the tailnet front of a dev server that has stopped
    - `subprocess.rs` — running a helper program to a deadline, with no console window on Windows
    - `peer_message.rs` — relaying one message to an agent on another machine, and the honesty rules around it
    - `caller.rs` — which Claude Code session called `POST /api/message`, and whether a Claude Code session is above the caller of `POST /api/session/open`, both from the kernel's owner of the loopback connection
    - `received_messages.rs` — the receiving side's record of each relayed message written into a session, served by `GET /api/message/received`
    - `session_launcher.rs` — starting a terminal session for a project that has none, for a relayed message or for a caller on this machine through `POST /api/session/open` (the local picker `integrations/pick-local-session.py`, or an agent; a caller found to run under a Claude Code session is held to Claude Code's trust rule); it names no terminal, asking the platform's `terminals::TerminalAdapter` to launch the session (agterm's adapter on macOS, its workspace placement included), so a launcher for another terminal is that terminal's adapter implementing `launch`
    - `session_command.rs` — which local session `POST /api/session/command` types an allowlisted built-in command (`/clear`, `/exit`) into, found by the same title join the idle close uses, and every refusal before the terminal is touched; the typing is the adapter's `type_command`
    - `session_control.rs` — the rows `POST /api/session/control` marks as run by another agent, kept in `controlled_sessions.json` and tied to that agent's process: a marked row shows 🐑 on its tab and HERD in the widget, and sends no per-state notifications
    - `dev_servers.rs` — announced dev servers, checked until they stop answering, when their tailnet front is removed, and shown on the agterm session they were started from, or on the other machine's `⇄` tab for their row through the sync push, in `dev_servers.json`
    - `publish_server.rs` — keeps the claude repo's tailnet publish server running, by running that script's `ensure` at start and every minute where `publish_server_script` names it
    - `workspace_memory.rs` — the agterm window and workspace each project's agent was last seen in, so a started session opens there, in `agterm_workspaces.json`
    - `session_restore.rs` — giving a live session its row back after a restart
    - `alive_stamp.rs` — the previous run's last heartbeat, which tells `session_restore` a session started while the dashboard was down
    - `worktrees.rs` — git worktrees read off the `.git` entries on disk: which repository a folder sits in, a main checkout's worktrees, and the row a worktree's session works for, which the widget draws it under
    - `project_rename.rs` — carrying a project's history, anchors and name over to the id its renamed folder derives, and announcing the rename to peers
    - `log_watcher.rs` — per-session transcript tailing + infer_state + assistant text upsert
    - `membership.rs` — which live sessions belong to a row and which one (its main) drives it
    - `liveness.rs` — process-liveness primitives, and the process table with each process's parent
    - `liveness_reaper.rs` — drops row members whose Claude process exited without a `SessionEnd`, and removes a row once its last member is gone; its process table also records each agent's descendants for `session_leftovers.rs`
    - `leftovers.rs` — the processes a session started that outlive it without staying its descendant, tied to the session by their inherited `CLAUDE_PID` and decided by the project's rules in `.claude/dashboard.json`: closed, kept, or put to the next session to ask about
    - `proc_env.rs` — reading another process's creation time, command line and session variables (PEB on Windows, `KERN_PROCARGS2` on macOS), keeping only the variables that tie it to a session
    - `session_leftovers.rs` — stops what a session left running once its row's last member is gone: the dev servers announced for the row with their tailnet fronts, unless the project's `.claude/dashboard.json` keeps them, and each agent's descendants as the reaper's last process table showed them
    - `waiting_settle.rs` — settles a `waiting` row to `done` once its killed background task can no longer report
    - `idle_close.rs` — closes a session, and the terminal tab it runs in where one on this machine shows it, once it has sat clean past `idle_close_ms`
    - `subagent_gate.rs` — the subagent permission-prompt overlay, and finding the gated call's result that releases it
    - `prompt_origin.rs` — what a row shows for a task another agent began
    - `nonce_store.rs` — per-session marker nonces for the instruction-adherence canary
    - `tray.rs` — TrayIconBuilder, menu handlers, autostart
    - `tray_badge.rs` — the usage badge drawn onto the tray icon, and the context-usage alert over it
    - `notifications.rs` — 1s-tick reconciler + Notifier trait
    - `telegram.rs` — reqwest-based Telegram Bot API client
    - `idle.rs` — system-wide input-idle milliseconds, for the AFK half of the notification rules
    - `idle_awake.rs` — holds off idle sleep while a local agent is working (macOS)
    - `lid_awake.rs` — holds off sleep with the lid closed, for a bounded window (macOS)
    - `usage_limits.rs` — Anthropic OAuth usage poller + refresh (5h / 7d buckets)
    - `usage_cache.rs` — the last good reading and the endpoint's retry deadline, in `usage_cache.json`
    - `usage_history.rs` — appends each successful usage poll to `usage_history.jsonl`
    - `token_history.rs` — one record per Claude API response in `token_history.jsonl`, and the Work intensity chart built from them
    - `token_scan.rs` — 60s scan of Claude Code's own transcripts, which is what fills that file
    - `remote_tokens.rs` — per-device remote token records under `remote_tokens/`
    - `remote_usage.rs` — per-device remote usage samples under `remote_usage/`
    - `prompt_history.rs` — per-session dialog persistence to `prompt_history.json`
    - `remote_history.rs` — per-device remote-session dialog persistence under `remote_history/`
    - `json_store.rs` — loading and atomically saving the JSON files every store keeps in the app data directory, `config.json` excepted
    - `chat_id_registry.rs` — persisted `session_id → chat_id` lock in `session_chat_ids.json`
    - `custom_names.rs` — user-assigned display names persisted to `custom_names.json`
    - `terminal_title.rs` — mirrors session status onto terminal tab titles
    - `session_registry.rs` — finds a row's terminal in Claude Code's live session list, by cwd
    - `attention.rs` — which finished sessions you have actually looked at, and the stamp that dims them
    - `agterm.rs` — transport for agterm's `agtermctl` control socket (macOS)
    - `terminals/` — one adapter per terminal behind the `TerminalAdapter` seam, so nothing downstream names a terminal
      - `mod.rs` — the trait, the shared vocabulary, and the pure verdicts over it (`person_verdict`, `departure_stamp`, `read_front`)
      - `agterm.rs` / `agterm_facts.rs` — agterm's adapter, which also starts sessions and types `/clear` and `/exit` into them, and the facts it reads from agterm and the system (macOS)
      - `agterm_wire.rs` — agterm's `session context` protocol (the argv a write takes, the targets its tree reports, and the release that first served the verb), the `session info` line naming a session's dev servers, its `session close` argv with `close_refusal`, the rule that refuses a close, the `session text` and `session type` argv a typed command takes with `composer_text`, `typing_refusal` and `agent_gone`, and `placement`, which picks the workspace a started session opens in (macOS)
      - `agwinterm.rs` / `agwinterm_state.rs` / `agwinterm_wire.rs` — agwinterm's control pipe, its per-window state files, and its protocol, including `typing_pane`, the rules that refuse any typed command, `close_pane`, which adds the ones that refuse a close, and `composer_text` (Windows)
      - `tmux.rs` / `tmux_wire.rs` — the WSL tmux server holding remote sessions, an adapter that closes and starts them: it offers `idle_close` the sessions no terminal on this machine is showing and types `/exit` into one, or a command `POST /api/session/command` asks for, and starts a detached session through the claude repo's `cc-session.sh` where `remote_session_script` is set (Windows)
      - `composer.rs` — where Claude Code's composer sits on a screen of text, and the allowlisted `Command` (`/clear`, `/exit`) typed into it by `type_command`, shared by every close and by `POST /api/session/command`, and the wait for the agent to leave after `/exit` that comes before a tab is closed
      - `windows.rs` / `wt_tabs.rs` — Windows Terminal and the Windows console, and the UI Automation read of what a tab really holds
      - `composite.rs` — presents several terminals on one platform as one adapter
      - `console.rs` — reads and writes a Windows session's console title, the title every Windows terminal renders
      - `tty.rs` — writes a macOS session's title as an OSC 0 escape to its controlling tty
      - `labels.rs` — writes each row's task into a terminal's own per-session context line
      - `tints.rs` — tints each session's sidebar row, by its model or for a `⇄` tab
      - `nesting.rs` — nests a worktree worker's tab under its parent's tab, on a terminal whose sidebar groups sessions (agterm)
      - `stale_check.rs` — catches a tab that has stopped following its session
      - `snapshot_watch.rs` / `window_files.rs` — the directory watch and per-window bookkeeping two adapters share
    - `auto_resize.rs` — Up/Down content-fit window + vertical resize lock (Win32 hit-test subclass / macOS height pin) + dark class brush
    - `label_policy.rs` — shared (label, original_prompt) decision used by adapters
    - `adapters.rs` — adapter dispatch for /api/event payloads
    - `adapters/claude.rs` — Claude Code lifecycle classifier + chat-id derivation
    - `logging.rs` — tracing subscriber → widget.jsonl + FrontendLogger for IPC log lines
- `scripts/dev.mjs` — fronts `npm run tauri`; settles the dev server's port and hands it to both Vite and the Tauri CLI
- `scripts/check-claude-md.py` — fails when `CLAUDE.md` outgrows its size or line-length limit
- `integrations/claude_hook.py` — thin Claude Code hook that forwards the stdin payload to /api/event
- `integrations/pick-local-session.py` — agterm-chord picker that opens a local project's session through `POST /api/session/open`, or raises its existing tab
- `integrations/open-dev-server.py` — agterm-chord helper that opens the newest dev server the session shows as an overlay through `GET /api/dev-server`, at `localhost` or at the other machine's published tailnet address, or hides and shows the session's page overlay
- `docs/` — this site
- `.github/workflows/`
  - `build.yml` — CI: check + `cargo check --all-targets` with warnings denied + clippy (Windows only, until the macOS baseline is triaged) + cargo test + frontend build on push/PR (Windows + macOS matrix)
  - `docs.yml` — CI: the `CLAUDE.md` size check and the docs figure check
  - `release.yml` — CI: build NSIS + DMG installers on tag push (Windows + macOS matrix)
  - `notify-tap.yml` — CI: on a published release, tells the `AnotherSava/homebrew-tap` repo to bump its cask to the new version

### Where state lives at runtime

- **In-memory** — `AppState` (local and remote sessions) and `ConfigState` (config) via `tauri::State`, alongside the other managed stores the frontend and the HTTP routes read.
- **On disk** — `config.json`, `widget.jsonl`, `prompt_history.json`, `session_chat_ids.json`, `custom_names.json`, `agterm_workspaces.json`, `alive_stamp.json`, `project_renames.json`, `dev_servers.json`, `leftover_history.json`, `pending_leftovers.json`, `leftover_asks.json`, `usage_history.jsonl`, `usage_cache.json`, `token_history.jsonl`, `token_scan_cursor.json`, `local_services.json`, and the `local_services/` (one token file per registered service), `remote_history/`, `remote_usage/` and `remote_tokens/` directories under `app_data_dir()`:
  - Windows: `%APPDATA%\com.anothersava.claude-code-dashboard\`
  - macOS: `~/Library/Application Support/com.anothersava.claude-code-dashboard/`

## Architecture reference

- [Classification](development/classification) — how the Claude adapter turns a raw lifecycle payload into the `(chat_id, status, label)` tuple the widget renders.
- [Sticky labels](development/sticky-labels) — the state machine that keeps a meaningful caption next to a session row across approval cycles, cancellations, and continuation prompts.
- [Data flow](development/data-flow) — end-to-end paths from a Python hook POST or a transcript file change to a rendered pixel.
- [HTTP API](development/http-api) — `POST /api/event` envelope shape, how to write a new adapter for a non-Claude agent, and the read-only `GET /api/agents` roster of every tracked session across devices.
- [Design notes](development/design) — per module: how it works, the designs tried and rejected, and what was measured.

## Testing

Rust tests live inline in `#[cfg(test)]` modules next to the code they cover — most modules carry one. The ones worth knowing where to look for:

- `state::tests` — sticky-label machine, working-time accumulator, error transitions, the subagent-prompt overlay.
- `label_policy::tests` — the `(label, original_prompt)` decision extracted from `apply_set`.
- `log_watcher::tests` — the transcript parser (`infer_state`, `split_complete`), the promote-to-`working`-only merge policy, and the `[Request interrupted by user]` marker that must not promote.
- `sync::tests` — the receive-side `ingest` (namespacing, dialog seeding, the attended verdict), the pulled-dialog merge, and the source/token guard that fronts every sync route.
- `adapters::claude::tests` — `classify` / `classify_stop`, `derive_chat_id`, `clean_prompt`, `is_a_question` / `question_reason` / `evidence_snippet`, and the outer `dispatch`.
- `terminals::*::tests` — the verdicts over the adapter seam's vocabulary, which are pure and so are tested once for every terminal rather than per platform.

CI runs Rust tests on every push and PR (`build.yml`) and again before bundling on every tag push (`release.yml`), so a broken state machine can't ship a release.
