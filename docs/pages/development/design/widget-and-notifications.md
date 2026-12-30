---
layout: default
title: Widget, tray and notifications
parent: Design notes
grand_parent: Development
nav_order: 7
---

These modules cover what the desktop shows and when the dashboard interrupts you: the windows and their sizing, the tray icon, Telegram pings, the holds that keep a Mac awake, and the log that explains each decision.

## `commands.rs`

Tauri commands + event emitters.
Two emits can be in flight at once — each snapshots `AppState` and *then* races the others for the locks downstream — so the one holding the **older** snapshot could publish last and overwrite the newer one.
A later emit would correct it, but a quiet stretch may bring none, so the stale status stays on the widget for as long as nothing moves and stays on a terminal tab title beyond that, since a title outlives this process: a stale glyph sat on a tab for three minutes on 2026-09-18 while the row read `Blocked`, and 1,147 such sub-50ms reversals sit in 93,765 title writes of `widget.jsonl`.

The fix is a ticket, not a lock: `state::AppState::snapshot_versioned` mints a monotonic `seq` **inside** the `sessions` mutex, so lock order is content order, and `terminal_title::sync` compares it against the newest it has written from and stands down when its own is older, logged `decision = "title_seq_stale"` — a line that exists because standing down and never racing are otherwise the same silence.
Minting after the clone instead would order snapshots by how long each took to copy, which a slow clone reverses.

**Serializing the emits was tried, shipped and reverted the same day; do not reconstruct it.**
A `Mutex<()>` taken at the top of `emit_sessions_updated` covers `lid_awake::sync` and `tray_badge::refresh`, both of which block on the Tauri main thread via `run_item_main_thread!`/`window_getter!`, while the main thread enters that same function through the sync commands `set_chat_name`, `open_history` → `attention::observe` and `close_window`/`hide_history` → `mark_history_target_read`, and through the tray menu — a mutual wait that kills the event loop, leaving the widget, tray and history window frozen and the process needing a kill.
Mechanics in `learnings/tauri-main-thread-deadlock.md`.

The frontend `sessions_updated` payload carries the same ticket (`commands::SessionsUpdate`), and `onSessionsUpdated` in `src/lib/api.ts` drops a payload older than one it has already handed over, so a quiescent stretch cannot leave the widget showing a status the row no longer holds.

## `setup.rs` and the app windows

`include_str!`s `integrations/claude_hook.py` and writes it to `app_data_dir/claude_hook.py` on every launch;
builds the `~/.claude/settings.json` snippet for `SetupPanel.svelte`'s copy-to-clipboard button using a `cfg`-gated `python`/`python3` launcher and forward-slash paths so spaces and Windows backslashes survive JSON quoting;
`prompt_history::has_any_entries` is the signal that retires `SetupPanel` once the dashboard has ever received a hook event — and `get_setup_state` returns the correct `has_history` at mount with no re-push, because `PromptHistoryStore` — like every store the frontend reads at mount (`ConfigState`, `FrontendLogger`, the custom-names / usage / remote stores) — is managed in `run()`'s **build()/run() gap**: after `tauri::Builder::build(ctx)` and before `App::run()`, where the `PathResolver` is live (`app.path().app_data_dir()` works) but no webview exists yet (config-defined webviews are created only at the `RunEvent::Ready` that `run()` drives).

Managing frontend-read state there is a structural fix for the whole class of mount-time `State` races — `get_config` latching `Config::default()` (auto_resize `None` → frozen window), `frontend_log` dropping every early log, `get_setup_state` flashing the onboarding panel — so `.setup()` (which runs later at Ready, after the webviews exist) does only window/tray/service wiring and reads config from the already-managed state, never managing frontend-read state itself.
The former `emit_config_updated` / `emit_setup_state` re-pushes and the frontend authoritative re-read were all removed with this fix.
On macOS, `lib.rs` setup() calls `app.set_activation_policy(ActivationPolicy::Accessory)` so the app has no Dock icon or menu bar (mirrors the Windows `skipTaskbar` intent).

### WebView2 cache

Before the Tauri builder runs, `lib.rs` `clear_webview_cache()` (Windows-only) deletes the WebView2 `EBWebView` cache on every launch: WebView2 caches the fixed-URL `index.html`, so a redeploy/update that only swaps the content-hashed bundle keeps serving stale frontend JS — and the staleness recurs on every launch *within* a single build (so a build-fingerprint gate isn't enough; it must be cleared unconditionally).
Must run before window creation because config-defined webviews start loading immediately.
The embedded frontend is served from the binary, so the cache buys nothing (see `tauri-webview2-cache-staleness` learning).

### History window

A second window (label `"history"`, pre-configured hidden in `tauri.conf.json`) shows full dialog history for a session;
`HistoryApp.svelte` is its root component;
it fetches the one dialog it shows through `commands::get_dialog` (the live row's, local or synced, through `AppState::dialog_of`, else `prompt_history.json`'s, with each queued prompt's second copy folded into the first by `state::without_queued_echoes`, the rule `apply_set` applies on arrival, since a dialog stored before that rule or synced from a peer without it still holds both), whose `HistoryDialog` also carries the prompts another agent wrote read out as sender and body (`state::dialog_messages`, over `peer_message::parse_agent_message`), so the envelope grammar has no TypeScript copy.

Rows reach a webview without their dialog: `commands::for_frontend`, run by `get_sessions` and `publish_sessions`, swaps each for its `AgentSession::dialog_rev` fingerprint, and the history window refetches when its row's moves and follows no row while hidden (`history_hidden`); each row's `task_lines` is cut to the last `state::TOOLTIP_TASKS` the tooltip draws, since a long-lived row's every prompt would otherwise ride each emit.
Every row's whole conversation rode every `sessions_updated` emit until 2026-11-25, about 10MB a payload delivered to the main and history webviews, and the copies WebKit held until delivery grew the macOS app to 25GB in 17 hours.
`HistoryTarget` managed state + `history_target` Tauri event pass the session ID from the dashboard click to the history window.

`history_font_size` config field (5-step enum) persists font size; tray submenu and Ctrl+/- in the history window both write it, the submenu sitting under the tray's "History window" submenu beside the `hide_dashboard_with_history` and `show_dashboard_after_history` checkboxes: the first hides the dashboard when `open_history` shows the window, the second brings it back through `commands::history_closed` on every path that hides it, only where the first hid it (`toggle_main` clears the record).

### About window

A third window (label `"about"`, decorated + `theme: "Dark"` + `alwaysOnTop` for a float-on-top feel) is the About dialog, surfaced via Help → About;
it intentionally does **not** set `parent: "main"` — on macOS NSWindow's `addChildWindow:ordered:` cascades visibility from parent to child, so a parent-child relationship would auto-show About when the main window is first revealed at launch (the App.svelte `aboutMode` gating is sufficient on Windows because Win32 owned windows don't auto-show with their owner, but is insufficient on macOS without removing the parent);
`AboutApp.svelte` renders title + version + release date (embedded by `build.rs` via `chrono::Local::now()` in a `cargo:rustc-env`) + clickable docs URL opened in the user's browser via `open::that`.

### Work intensity window

A fourth window (label `"intensity"`, decorated + `theme: "Dark"`) is the Work intensity chart, opened from the tray's **Work intensity** item;
`IntensityApp.svelte` is its root — it renders `token_history` binned by `commands::get_intensity_week`/`get_intensity_weeks` (each → a `TokenWeekChart`; `local_week_start_ms` aligns weeks to local-time Monday 00:00) onto a `<canvas>`, in a **Days** view (7 day-rows, x = time of day) and a scrollable **Weeks** view (one row per week, newest at the bottom, x = Mon→Sun, buckets downsampled ×3);
bar height is anchored at `axis_max_tokens`, which draws at half height: each halving below it loses `halving_drop` (`config.intensity_halving_drop`) of the height and each doubling above it closes `doubling_drop` (`config.intensity_doubling_drop`) of the gap to the top, so nothing clips;
a bar's colour is the weekly limit left during its slot (`TokenBucket::limit_pct`, from `usage_history::build_bucket_limit_pct`), green down to 25% left, yellow at 12%, red from 2%.

A thin blue vertical line marks each weekly limit reset in both views (`TokenWeekChart::limit_resets_ms`, the `usage_history::seven_day_resets` instants falling inside the week, drawn by `drawResetLines`), and a Weeks-view group such a line crosses takes its colour only from the bars after the one holding the reset, since that bar can carry readings from both windows and shows the spent one's.

The chart plotted percentages of the 5h quota too, behind a Percent/Tokens switch, and that half was **removed**: the percent series exists only where the dashboard's own poller observed it, so `build_week_chart` hatched every stretch the app was closed or the endpoint refused (measured over one week: 10% of polls 429ed plus a nine-hour outage, 28h hatched, and 54 ten-minute buckets carrying 18% of the week's work tokens had no usage record at all), while the token series is rebuilt from Claude Code's own transcripts and so cannot have that gap.

What survived is the *numbers*: `usage_history::build_weekly_quota` (the seven-day roll-up, whose gaps are **not** excluded, because `seven_day_pct` is a slow cumulative counter and its rise across an unobserved span is real account usage) rides on `TokenDaySummary::weekly_pct`, joined in the command so a row's bars and its percentage cannot be paired to the wrong week, and shows in each row's gutter and in the header totals.

`TokenWeekChart::data_min_ms` — how far back the user can navigate — is neither the oldest record nor the oldest *usage* sample, both of which were tried: it is `commands::intensity_floor_ms`, the start of the oldest week holding at least `config.intensity_min_week_tokens` (default `token_history::MIN_WEEK_TOKENS` = 1M, a half-height bar's worth by the axis default; `null` restores the default and `0` trims nothing, which is why `0` means something different here than in the `intensity_axis_max_tokens` beside it — a scale of zero says nothing, a threshold of zero says everything. Deliberately its own field rather than reusing that one, so raising the resolution cannot silently lengthen the history).

Unioning the usage floor in was the first cut and is wrong twice over: the bars are tokens, so a week with no surviving transcript has nothing to draw however much the account spent, and the scanner's own reach begins as a trickle rather than a start — measured across both devices, 327k and 199k work tokens in the two weeks before 33.7M in the first real one, rendering as hatching with a hair of a bar.
Only the *leading* weeks are trimmed (`token_history::oldest_week_with_work` takes the `min` of the qualifying starts), so a quiet week between two busy ones stays; a fresh install where nothing clears the bar falls back to the oldest record rather than showing nothing.

`IntensityApp`'s `rowStats` drops each gutter line that has nothing to say rather than printing a zero, and the header's three totals sit under one scope (`This week:` / `Week average:`) with each value in a grid cell held open by a hidden widest-case string, so the nav buttons and the words `Active`/`Tokens`/`Quota` sit at the same x in both views — measured, not asserted.
The window's `minWidth`/`minHeight` (1000/440 in `tauri.conf.json`) exist because that header cannot give: `.totals` is `white-space: nowrap` and the `.switch` beside it is `flex: none`, so the Days/Weeks control is pushed off the right edge rather than wrapping.

Measured on Windows at 150%, the switch is whole from 940px up, and 1000 is kept rather than the break itself only until macOS is measured too — it lays the same header out in a different font — after which each platform can carry its own minimum through `tauri.macos.conf.json` / `tauri.windows.conf.json`.
The slack is not free: `.spacer` takes every spare pixel, so a minimum above the real break leaves a gap sitting in the middle of the header that the user cannot close — a programmatic `set_size` bypasses the minimum (Windows applies it to user-driven sizing only), which is how those numbers were taken.

### Window routing

`App.svelte` routes between the four roots via `getWindowLabel()` — the `finally { showWindow() }` block must check **all** non-main mode flags (`!historyMode && !aboutMode && !intensityMode`) or hidden secondaries auto-reveal on every launch.
Dynamic `WebviewWindowBuilder` windows were tried first but have broken IPC on Windows — see `tauri-windows-native` learning.
All Rust tests live in `#[cfg(test)]` modules next to the code they cover.

## `auto_resize.rs`

Up/Down content-fit window with edge anchor;
a cross-platform vertical resize lock (`resize_lock`) that keeps a manual edge drag from fighting the content fit while leaving width to the user — its blind spot, maximizing, is closed one level up by `"maximizable": false` on the main window in `tauri.conf.json`, which drops `WS_MAXIMIZEBOX` so a header drag to the top edge can't snap-maximize and makes Tauri's drag-region double-click (`internal_toggle_maximize`, gated on `is_maximizable()`) inert in the maximize direction only, so an already-maximized window can still be restored;
see the `install_resize_lock` doc for why it isn't tied to a fit mode — on Windows a `WM_NCHITTEST`/`WM_NCLBUTTONDOWN` subclass neutralizing the top/bottom/corner hit-tests, on macOS a min == max content-height pin (`set_size_constraints`) rebuilt from the window's `tauri.conf.json` bounds on every apply so the declared `minWidth` survives the four-bounds write, since an undecorated NSWindow keeps `NSWindowStyleMask::Resizable` and stays edge-resizable.

`engage` runs *before* the resize, not after: a pin left from the previous apply would otherwise clamp `set_size` back to the old height, and engaging first is the only ordering that holds whether the platform applies the resize inline (Windows) or defers it to the main queue (macOS).

A minimize guard (`is_minimized`) fronts `apply`: a minimized window reports the OS's iconic rect rather than its own geometry (on Windows `outer_position` reads (-32000, -32000) and `inner_size` reads SM_CXMINIMIZED x SM_CYMINIMIZED, 237x39 at 144 DPI), so the anchor arithmetic, the work-area clamp (which always resolves to a corner, the iconic rect overlapping no monitor) and the carried-over width are all computed from a rect that isn't the window's — which is how a full-screen game, which minimizes the always-on-top widget, left it collapsed to a header sliver.

The same guard fronts `commands::ensure_window_on_screen` (a minimized window is off every monitor by construction, so the off-screen rescue would otherwise fire on every show-while-minimized) and `commands::set_compact_width` (reachable on the usage-poll cadence for as long as the widget stays minimized).
It is keyed on minimized and deliberately NOT on visibility: a window hidden to the tray keeps a real rect, and skipping there would bring the widget back stale on every tray toggle.

Recovery cannot start in the frontend — minimizing never resizes the WebView2 child, so `window.innerHeight` stays frozen at its pre-minimize value across the whole round trip and every viewport-keyed self-heal (the `vh * 2 < desired` collapse heal included) reads the window as already fitting — so `lib.rs`'s `refit_after_restore` folds `WindowEvent::Resized` (emitted for both edges, and for our own resizes) down to the minimized->restored edge via `resized_is_restore` and emits `refit_window`, which `App.svelte` answers with a dedup-disarmed `forceMeasure`.
Inert on macOS, where a miniaturized `NSWindow` keeps its real frame and tao emits no `Resized` on either edge — nothing to corrupt, so nothing to recover.

Windows also does class brush replacement to suppress white flash on horizontal resize, `#[cfg(windows)]`-gated.

## `tray.rs`

Menu + autostart;
the tray icon's left-click and the **Show / Hide** menu item are the only user-reachable show/hide toggle (opening and closing the history window also hides and brings back the widget, through `commands::open_history` and `commands::history_closed`), and both call the shared `commands::toggle_main` -> `reveal`, which un-minimizes before showing and treats a minimized window as not-showing (a private duplicate of this logic once lived here and drifted from the `toggle_window` command, which had no callers, so a fix applied to the command reached nothing the user could trigger; the command has since been removed);
the "Tray usage badge" submenu writes `config.tray_badge`;
the "Sort sessions" submenu writes `config.session_sort` (`recent_update`, newest `state_entered_at` first, or `name`, by `AgentSession::shown_name`; `name` by default in a deployed build and `recent_update` in the downloadable one through `built_for_release`) and `config.group_by_host`, which `commands::sort_rows` applies to the display snapshot in `display_snapshot_versioned`, local rows first and each synced device after them in device-name order when grouped, ties going local first, then by device name, so a change re-emits the rows;
on macOS a Control+click opens the native tray menu — honoring the system secondary-click convention — by recovering the modifier `tray-icon` reports as a plain left click (`control_key_held`, via CoreGraphics `CGEventSourceFlagsState`) and presenting the status item's own menu through `with_inner_tray_icon(|t| t.show_menu())`.

## `tray_badge.rs`

Renders `config.tray_badge` onto the tray icon for a 5h/7d bucket, in two styles.

**Lights**: recolor the app icon's three traffic lights by usage — `render_light_badge` detects each lit lamp by saturation + vertical band and repaints it green→amber→red across 6 intervals (`GGG`→…→`YRR`), all-red at 100% (`LIGHT_LEVELS`/`LEVEL_COLORS`; the amber is shifted to gold to read distinctly from red — the icon assets' own middle light is recolored to the same gold).

**Number**: draw the zero-padded two-digit percentage rasterized from a bundled font (Bebas Neue, OFL, in `assets/fonts/`) via `fontdue` on a transparent background — only the digits carry alpha, no plate or icon behind them (a solid black plate was tried for contrast, then dropped for the cleaner floating look), sized from text-independent references (tallest glyph + widest 2-char string) so every value shares one height/baseline; at ≥100% it falls back to the all-red light.
All drawn at the exact OS tray pixel size (16px×DPI scale on Windows, 18pt×backing scale on macOS — the `tray-icon` crate pins the menu-bar image to 18pt); also sets the tray hover tooltip to each bucket the reading carries.

On top of either style, `refresh` draws a red context-usage alert when any local session reaches `config.tray_context_alert_percent` of its model's window (reusing `notifications::context_percent`;
gated on `config.tray_context_alert_enabled` (the tray's "Show high context usage" checkbox, on by default;
toggling it off keeps the threshold value intact), plus a badge being active — never on `TrayBadge::None` — and a non-zero threshold): the icon-bearing styles (light, the ≥100% fallback, and the plain-icon-no-reading fallback via `render_plain_icon`) draw a red rounded-rect stroke matched to the app icon's outline (`draw_alert_border`, run post-downscale;
a cheap parametric two-SDF ring — outer minus inner — sized from the `ICON_HALF_W`/`ICON_HALF_H`/`ICON_RADIUS` fractions measured from the source icon plus a small `ALERT_OUTSET`, with the top/bottom segments 1px thinner than the sides since the icon is portrait), while the number styles draw the digits in white over a filled red rounded-rect plate (`render_badge_alert` → `fill_alert_background`).

Both the border stroke and the plate reuse the shared `rounded_rect_sdf`.
`refresh` is the single entry point, called from `commands::emit_usage_limits_updated`, `commands::emit_sessions_updated` (so token-count changes re-evaluate the context border), the tray submenu, and `config_watcher`.
macOS contrast (number mode) and live DPI re-render aren't handled yet — see the `tray_badge_deferred` memory.

## `notifications.rs`

1s-tick reconciler + `Notifier` trait; per-state firing in the pure `fire_reason` — each `config::StateNotify` carries two independent optional windows and fires when *either* trips: `afk_window_ms` (user idle ≥ window **and** idle ≥ time-in-state, the "no input since the state began = saw it" guard — so a `done` row only pings if you were away when it finished and never came back) or `reaction_window_ms` (state outlasted the backstop regardless of presence, for actionable `blocked`/`error`).
AFK is skipped when idle is unknown; defaults make `done` AFK-only, `blocked`/`error` AFK + backstop.

The tray's "High alert" checkbox (`config.high_alert`, top-level, off by default) short-circuits both windows and the reading budget in `reconcile`: any state whose rule still notifies (`rule_notifies` — at least one positive window) fires the instant it's entered, logged `reason = "high_alert"`; a state silenced by zeroing both windows stays silent, and the context-usage / limit-reset reconcilers are untouched.

Both windows are additionally deferred by a per-message reading budget (`reading_time_ms` = `read_burden_text`'s char count ÷ `config.reading_speed_cps`, clamped to `READING_CAP_MS` = 6min, `saturating_add`ed to each window inside `fire_reason`) so a present user silently *reading* a long final message — whose idle climbs in lockstep with time-in-state and so always satisfies the AFK "saw it" guard — isn't pinged mid-read;
`read_burden_text` is the last `Assistant` dialog entry (the full answer/summary) for `blocked`/`done`, falling back to `AgentSession::primary_text` — the text the ping itself carries, so a row an agent message began is measured by its settled task rather than the envelope — before any reply is flushed, and `primary_text` for `error`, which there is the short `label` (a `StopFailure` emits no assistant text, so its last dialog entry is the stale prior turn), and `reading_speed_cps` = 0/`null` disables the scaling (fixed windows, defaulting to 10 cps ≈ 100 wpm).

### Condition alerts

Also reconciles Telegram context-usage alerts (`context_reconcile`) the same way: sends when a session crosses `context_alert_percent`, tracks the message handle in a `context_outstanding` id→handle map, and deletes the message once the session drops back below / vanishes / the feature is disabled — re-arming after a drop.
`drift_reconcile` mirrors it for the instruction-adherence canary (sends when a session's `instruction_drift` is set, tracks the handle in `drift_outstanding`, deletes on marker-return / vanish / feature-disable).

`shared_reconcile` reports the membership fault: a row whose `Members::shared_since` is older than `notifications.telegram.shared_row_alert_ms` (default `config::SHARED_ROW_ALERT_MS`, 60s in every build, above the 13s the probe that motivated `membership.rs` lived; `null`/`0` disables) gets a ping asking the user to close the sessions they are not using, tracked in `shared_outstanding` and deleted once the row is back to one member, its members are forgotten, or the feature is disabled.
Whether an alert should exist is read from `shared_since` alone, never from the row being present: a `/clear` removes the row until its start while its members stay, and a tick in that gap would otherwise delete the message and send it again a second later; sending still needs the row, for the text.

Every `send_raw`-based alert (context, drift, stale tab, shared row, and the point-event `limit_reset`) carries the same maybe-delivered read-timeout backoff the per-state path got in e232a6d — via `TelegramNotifier::send_raw_tracked` (preserves `SendError::maybe_delivered`, unlike `send_raw`) plus a per-id `context_backoff`/`drift_backoff`/`stale_backoff`/`shared_backoff` (and per-window `reset_backoff`, since a 5h+7d double-reset drains together) `until_ms` map, so an ACK-lost send backs off 5min instead of re-firing every tick;
the per-id maps are read through `on_hold` inside the shared `send_tracked_alert`, which also records the sent handle or the new hold, and pruned through `prune_holds`, scoped to the *live* alert condition (not just expiry) so a condition that clears then re-arms within the window isn't wrongly suppressed.

These reconcilers revoke through the shared `dismiss_and_forget` helper (delete via `Notifier::dismiss` + drop from the outstanding map; generic over the map's value type via a `handle_of` accessor), differing only in their staleness criteria.

### Usage-window reset ping

Also fires a one-shot `limit_reset` Telegram ping when the account-wide 5h/7d usage window resets after being used past `limit_reset_percent`: `ResetTracker` detects the reset the instant a window's `resets_at` clears to null with its percentage at 0 (the transient keeps the bucket; an absent bucket is a plan without that limit and clears its tracker) *and* its own scheduled `resets_at` has arrived (`now + RESET_ARRIVAL_SLACK_MS >= resets_at`, `now` = the snapshot's `updated`) — the prompt path — with a forward-`resets_at`-jump (> `RESET_JUMP_MARGIN_MS`) fallback for coarse polls that skip the `(0, null)` transient and for early rollovers.

The arrival gate is what makes the null-drop safe as a prompt signal: after a 7d reset, scheduled or mid-window, the endpoint has at times nulled the 7d `resets_at` and often the 5h one with it, so a bare null-drop can't tell which window reached its scheduled reset — one whose scheduled reset is still hours/days out fails the gate and falls through to the jump path (which is immune to the ±1min `resets_at` jitter).
That knowingly includes a real mid-window 7d reset, which keeps its `resets_at` and so is never pinged; the Work intensity chart's `usage_history::seven_day_resets` does count it.
A cleared `resets_at` while the percentage is still a live positive value contradicts a reset, so the prompt path holds fire on it.

After a prompt fire, the window's `resets_at` recovery is consumed silently (`awaiting_recovery`) so one reset never pings twice.
`ResetTracker` tracks each window's `peak_pct` high-water mark for the threshold test, and buffers the point-event send for per-tick retry (it never auto-deletes, unlike the condition alerts); the tracker re-seeds on a creds change so a reset during a Telegram-disabled gap can't fire a stale ping on re-enable.

## `telegram.rs`

Reqwest-based Telegram Bot API client; every reqwest error is stripped of its request URL (`reqwest::Error::without_url`) before it is logged or returned, because the URL carries the bot token and reqwest prints it in the error's `Display`.

## `idle.rs`

System-wide input-idle ms via `GetLastInputInfo` on Windows / `CGEventSourceSecondsSinceLastEventType` on macOS, raw FFI like `auto_resize`/`terminal_title`; `None` on query failure or unsupported platform → reconciler treats presence as unknown and skips the AFK path.

## `idle_awake.rs`

macOS-only: holds off *idle* sleep while an agent works with the lid open, where `lid_awake.rs` covers the lid closed; this is the half that actually bit — nine turns died of `Idle Sleep` in the month to 2026-09-24 across six projects, one stamped to the same second as the `pmset -g log` line.
Claude Code holds its own `caffeinate -i -t 300` and renews it per turn; a lapse sleeps the Mac within the minute on battery, and this dashboard already knows which agents are working, which is the fact that renewal approximates.
Holds one `kIOPMAssertPreventUserIdleSystemSleep` assertion while any local row's `base_status()` is `Status::is_live_work` — the predicate hoisted out of `lid_awake` into `state.rs` so the two holds cannot disagree about what counts as work, a row one protects and the other does not sleeping by whichever rule is laxer.

It defaults **on** where `lid_awake_mode` defaults off, and the whole reason is reach: an assertion stops the idle timer and nothing else, so lid, low-battery and thermal sleep all still fire, and the kernel releases it when the owning process dies — so none of `lid_awake`'s five recovery layers (lease, battery floor, deadman, boot daemon, clear-on-start) has anything to cover, and there is deliberately no `clear_on_start` here because nothing survives a restart to be cleared.
The two never conflict: `disablesleep` outranks every assertion, so an armed lid veto merely makes this one moot while it lasts.

The bound is **silence, not duration** (`config.idle_awake_silence_ms`, default 30min, `null`/`0` uncapped), measured against the *newest* `updated` among busy rows — newest, so one wedged row cannot drop the hold out from under a live sibling — because `liveness_reaper` tests whether the process exists, not whether it is progressing.
Generous on purpose because the errors are asymmetric: an early release causes the exact sleep this prevents, a late one costs battery that the low-battery sleep no assertion can suppress still bounds.

Two kinds of live turn are silent on that clock for their whole duration and neither is rare — a single long tool call (17 intra-turn gaps past 15min in 30 days) and anything running inside a subagent, whose transcripts under `subagents/**.jsonl` the watcher never opens (the same blindness that keeps subagent-held WAITs out of `waiting_settle`'s backstop); a release landing on one is corrected only once the agent itself writes to the tailed transcript, which for a subagent-held row is its next turn rather than the subagent's work — measured 2026-09-26 at 3m16s and 27m46s, so the blindness causing the release also delays the correction.
It writes nothing to `AgentSession`, `updated` being the compare-and-swap guard `settle_stale_waiting` aborts on.
Driven from `commands::emit_sessions_updated` beside `lid_awake::sync` — its lock covers one IOKit call and never a main-thread hop, which is what the reverted `Mutex<()>` there prohibits — plus a 60s tick for the two things that raise no session event, the silence window expiring and a hand edit to `config.json`; the tray's "Keep awake while working" checkbox calls `reevaluate` inline, since `config_watcher` skips the write `save_to_disk` just made.
The `pmset -g assertions` command is the only outside observer, there being no kernel property to read an assertion back from the way an arm is verified against `SleepDisabled`.
Logged `idle_awake_hold`/`idle_awake_release`.

## `lid_awake.rs`

macOS-only: holds off sleep while a local session is `Working`/`Waiting` so closing the lid mid-task — carrying the laptop between locations — doesn't suspend the agent.

**No power assertion can do this**: lid close is a separate kernel path ("Clamshell Sleep"), `IOPMLib.h` says an idle assertion "may still sleep for lid close", and any assertion carrying the private `AppliesOnLidClose` property is refused `kIOReturnNotPrivileged` without the Apple-private `com.apple.private.iokit.assertonlidclose` entitlement — `/usr/bin/caffeinate` doesn't hold it either, so no `caffeinate` flag helps.
The only lever is `pmset -a disablesleep`, which sets the kernel's `userDisabledAllSleep`, checked in `checkSystemSleepAllowed` *before* and independent of the sleep reason.

It's root-only via a hardcoded `getuid() != 0` in `IOPMSetSystemPowerSetting` — **not** an entitlement, so no signing identity would change it — reached through a one-time argument-pinned sudoers grant (Apple's TN2065 pattern, same as Amphetamine's "Power Protect").
Because `disablesleep` is a system-wide kill switch that also suppresses **thermal-emergency and low-battery sleep**, every hold is bounded.
The lease is **anchored to the lid, not the work**: the veto must be pre-armed (a lid close sleeps the Mac instantly, leaving no window to react), but the countdown starts when `AppleClamshellState` goes true and resets when the lid reopens — so `lid_awake_minutes` means minutes of *carrying it shut*, and a 13-minutes-in lid close still gets a full window.

Three *policies* (`config::LidAwakeMode`: `Off`/`OnBattery`/`Always`) govern automatic arming, plus a separate one-shot tray action ("Start now" -> `arm_manual`) that overrides the policy, `Off` included, and is re-anchored to the lid-close edge so it gets the same full window.
It is not a policy *value* (a mode meaning only "don't arm automatically" would be indistinguishable from `Off`), but the tray still shows both in one radio group with the check-mark on whatever is actually in effect -- a running hold, else the policy -- plus a countdown label.

That is only honest because `manual_remaining_ms` gates the countdown on the veto being *armed* rather than merely requested: a check-mark outliving the hold, or shown for an arm that silently failed, would promise a Mac that stays awake when it will sleep the moment the lid shuts.
The release grace applies only to the busy-driven policies -- under `Off` a lapsed request must end at once, since keying off `last_busy_at` would hold for as long as any agent happened to be working.
`Waiting` counts as busy (background shell task/subagent is real work); `Blocked` doesn't (parked on the user).
Both are read off `AgentSession::base_status`, so a workflow running under a subagent's permission dialog still counts as work while its row shows BLOCK.

Arm/release is driven from `commands::emit_sessions_updated` plus a 5s tick for lid edges, lease expiry, and the battery floor.
Arms are verified against the kernel's own `SleepDisabled` — deliberately **not** `AppleClamshellCausesSleep`, which was observed reading `No` on this machine while `pmset -g log` kept recording `Entering Sleep state due to 'Clamshell Sleep'`, so it reflects powerd's derived policy rather than a live guarantee.
Failed arms back off `ARM_RETRY_BACKOFF_MS` (60s) so a missing/declined grant can't fork a `sudo` every tick.

Five independent recovery paths, because `disablesleep` **survives reboot** (powerd's `PMSettings_prime` re-applies it from disk, so "reboot to recover" is false): the lease, the battery floor, a detached `/bin/sh` deadman that clears the flag when this pid dies (surviving `SIGKILL` and the tray's `std::process::exit(0)`, which bypasses `Drop`), a boot-reset LaunchDaemon, and `clear_on_start`.
Teardown is deliberately **not** a menu item -- a once-ever action doesn't earn permanent menu space next to `Always`, where a misclick would tear down the setup behind a surprise password prompt; the removal commands live in `docs/pages/settings.md` instead.

The privileged setup is one `osascript … with administrator privileges` running `platform::install_script` — a **single line**, since AppleScript string literals can't span lines, hence `printf '%s\n' …` rather than a heredoc; the sudoers file name carries **no dot** or sudo silently skips it.
Logged `lid_awake_arm`/`lid_awake_release`.

## `logging.rs`

Tracing setup + `FrontendLogger` that writes IPC log entries directly to `widget.jsonl` matching the tracing JSON envelope — bypasses `tracing::*!` macros because they require static field names.

## The decision log

Every decision line in `widget.jsonl` carries a stable `decision` tag, whose outcomes and fields are listed in one place.
The tags about a row's status and which session drives it are under [Decision log](../classification#decision-log) on the Classification page, with the format of a line.
The tags below move no status.
A tag on neither list is described with its feature, so search these pages for it.

- `context_alert`/`context_dismiss` (the Telegram context-usage alert send/dismiss lifecycle in `notifications.rs`)
- `shared_row_alert`/`shared_row_dismiss` (the same lifecycle for a row two or more sessions have shared past `shared_row_alert_ms`; the alert carries `shared_since`)
- `peer_send`/`peer_relay`/`peer_write`/`peer_refused`/`peer_start`/`peer_attach` (the cross-machine message relay — see `peer_message.rs`;
  older logs also hold `peer_grant`, a standing start permission the removed grant recorded;
  `peer_relay` is the hop;
  `peer_send`, the 9077 entry, is keyed by the *sender's* chat_id since `investigate.py`'s `agent_of` needs one and `peer_write`, the socket write, by the receiving row, `peer_start` by the row a session was started for and `peer_attach` (a background tab opened on a hosted session that was started or messaged from here, `outcome` of `attached`/`already_attached`/`attach_failed`/`no_attacher`, or `refused` for a `POST /api/sync/attach` from an unattested or malformed sender, the one `peer_attach` line keyed by no row, so `investigate` does not show it and a grep for the tag does, also written after a `session_open` start from `POST /api/session/open`, where no message was relayed), `tab_offer` (the holder asking peers to open a tab on a hosted session — a running one a message reached, after a relayed write, to the sending device, and after a local `SendMessage` from a holder session another machine watches, to every peer, or one `POST /api/session/open` started for a requester another machine watches, to every peer — `outcome` of `sent`/`refused`/`failed`/`no_peer`/`lookup_failed`, and at debug `not_hosted`/`watched_elsewhere`/`sender_not_watched_elsewhere`) by the started session's row, `tab_route` (where `http_server::place_started_tab` sent a Windows `session_open` start's tab, `outcome` of `peer`, `lookup_failed`, or at debug `local`, keyed by the started row), and none of them ever carries the message body or a token)
- `model_switch` (a `PostModelSwitch` recorded on the row, with the `model` and whether it `changed`)
- `tint_write`/`tint_pass` (terminal row tints, see `terminals/tints.rs`)
- `label_write`/`label_withdraw`/`label_declined`/`label_pass` (terminal context lines, see `terminals/labels.rs`: `label_write` carries the row's new `value`, empty for a clear, and the value it `replaced`; `label_withdraw` is a clear of a context of ours that no row claims, with no chat_id and the value it `replaced`; `label_declined` (`same_label`/`shared_title`) is logged when a row's verdict changes, not every pass; `label_pass` carries an `outcome` of `applied`/`unchanged`/`unanswered`/`write_failed`, at info when it changes and debug otherwise)
- `agwinterm_link` (agwinterm's pipe state — `connected` with the version, `absent`, `unreachable`, `timeout`, `bad_identity` — on transitions only, with no chat_id)
- `session_leftovers` (what an ended session left running and was stopped, kept, left pending or asked about, see `session_leftovers.rs` and `leftovers.rs`)
- `dev_server` (a dev server announced or forgotten, see `dev_servers.rs`: `outcome` of `announced`/`stopped`/`session_gone`/`show_failed`, the last once per change of reason, keyed by no chat_id, carrying its port or ports and the terminal `session`, absent for a server announced from no terminal session; `announced` also carries the `row` and the tailnet `url`, and `stopped` carries `unpublished`, the front port removed, or `front_error`, why removing it failed)
- `prompt_origin` (how an arriving agent message's row text was settled: `transport` of `local`/`relay`/`service`, `outcome` of `resolved_local`/`resolved_relay`/`body_fallback`, a fallback's `why` of `registry_unreadable`/`sender_not_live`/`sender_ambiguous`/`sender_has_no_row`/`sender_has_no_task`/`sender_task_unresolved`/`relay_carried_no_task`/`relay_task_is_message`/`from_service`, plus `sender`, `shown_chars` and `adopted` — whether the row took the text, `false` where the message did not start a task — and never the text itself)
- `limit_reset` (the account-wide 5h/7d usage-window reset ping in `notifications.rs`; carries `bucket`/`peak_pct`/`threshold`/`fired` and no chat_id, since a usage reset isn't attributable to a single agent)
- `window_command` (`POST /api/window` showed, hid, moved or resized a window; carries the `action`, with no chat_id)
- `compact_width` (the widget narrowed to its header or widened back, at debug, with no chat_id)
