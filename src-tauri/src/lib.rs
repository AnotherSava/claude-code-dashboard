mod adapters;
mod agterm;
mod alive_stamp;
mod attention;
mod auto_resize;
mod caller;
mod chat_id_registry;
mod commands;
mod config;
mod config_watcher;
mod custom_names;
mod dev_servers;
mod http_server;
mod idle;
mod idle_awake;
mod idle_close;
mod json_store;
mod label_policy;
mod leftovers;
mod lid_awake;
mod liveness;
mod liveness_reaper;
mod local_services;
mod log_watcher;
mod logging;
mod membership;
mod nonce_store;
mod notifications;
mod peer_message;
mod proc_env;
mod project_rename;
mod received_messages;
mod prompt_history;
mod prompt_origin;
mod publish_server;
mod remote_history;
mod remote_tokens;
mod remote_usage;
mod session_command;
mod session_control;
mod session_launcher;
mod session_leftovers;
mod session_registry;
mod session_restore;
mod setup;
mod state;
mod subagent_gate;
mod subprocess;
mod sync;
mod tailnet;
mod telegram;
mod terminals;
mod terminal_title;
mod token_history;
mod token_scan;
mod tray;
mod tray_badge;
mod usage_cache;
mod usage_history;
mod usage_limits;
mod waiting_settle;
mod workspace_memory;
mod worktrees;

use config::ConfigState;
use log_watcher::WatcherRegistry;
use state::AppState;
use usage_limits::{UsageLimitsPoller, UsageLimitsState};

// Ties this crate's compilation to the frontend dist fingerprint computed in
// build.rs, so a frontend-only change re-embeds the UI on an incremental local
// build instead of shipping stale assets. See build.rs for the full rationale.
const _: &str = env!("FRONTEND_FINGERPRINT");

/// Tauri serves the frontend from a fixed `index.html` URL, and on Windows
/// WebView2 caches that response in its user-data folder (`EBWebView`). The
/// filename never changes, so a redeploy or app update that only swaps the
/// content-hashed JS/CSS bundle leaves WebView2 serving a *stale* cached
/// `index.html` that still points at the previous bundle — the UI then silently
/// runs old frontend code (e.g. an onboarding panel that predates its fix).
///
/// The staleness is sticky: it recurs on *every* launch (not just the first
/// after an update), survives `--disable-http-cache`, and a build-fingerprint
/// gate doesn't help because it happens *within* a single build. The only thing
/// that reliably forces a fresh fetch is deleting the cache. Since the frontend
/// is embedded in the binary (served from memory, no network), the WebView2
/// cache buys us nothing — so we wipe it on every startup, before the webview is
/// created. Windows-only: the macOS WKWebView custom-scheme handler doesn't
/// exhibit this staleness.
#[cfg(windows)]
fn clear_webview_cache() {
    let Ok(local) = std::env::var("LOCALAPPDATA") else { return };
    // Mirrors `identifier` in tauri.conf.json — Tauri derives the WebView2
    // user-data folder from it.
    let webview = std::path::Path::new(&local)
        .join("com.anothersava.claude-code-dashboard")
        .join("EBWebView");
    let _ = std::fs::remove_dir_all(webview);
}

#[cfg(not(windows))]
fn clear_webview_cache() {}

/// Appended to the autostart launch command (see the plugin init in `run`).
/// Its presence in the process args means this launch was triggered by the OS
/// at login rather than by the user — the gate for honoring "Open to tray".
pub const AUTOSTART_ARG: &str = "--autostarted";

/// True when this process was started by the OS autostart entry (i.e. the
/// `AUTOSTART_ARG` marker is present in the launch arguments).
fn launched_via_autostart() -> bool {
    std::env::args().any(|a| a == AUTOSTART_ARG)
}

/// Hostname for `sync.device_name` bootstrapping. Windows always sets
/// COMPUTERNAME; on macOS GUI apps get no HOSTNAME env var, so ask the
/// `hostname` binary instead of pulling in a crate for one call.
fn default_device_name() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "device".into())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "device".into())
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tauri::Manager;

    // Clear the WebView2 cache before any webview is created (they load
    // `index.html` immediately); clearing later is too late for the initial nav.
    clear_webview_cache();

    // Two-phase startup: `build()` the app but don't `run()` it yet. Between
    // `build()` and `run()` the PathResolver is live (`app.path().app_data_dir()`
    // works) while NO webview exists — config-defined webviews are created only by
    // the `RunEvent::Ready` that `run()` drives. That gap (below the builder) is
    // where we manage every store the frontend reads at mount, so no
    // `get_config` / `frontend_log` / `get_setup_state` can ever race an unmanaged
    // `State`: the fix is structural. (Managing frontend-read state inside
    // `.setup()`, which runs AFTER the webviews are created, is exactly the race
    // this avoids — it once froze auto-resize and dropped early logs.)
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            // Tag the login-launch command so startup can tell an autostart
            // launch from a manual one — the "Open to tray" mode only hides
            // the window when the launch actually came from autostart.
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_dialog::init())
        // Handle-independent state — constructible up front, on the Builder.
        .manage(AppState::new())
        .manage(WatcherRegistry::new())
        .manage(UsageLimitsState::new())
        .manage(commands::HistoryTarget(std::sync::Mutex::new(None)))
        .manage(terminal_title::TerminalTitles::new())
        .manage(session_registry::SessionRegistry::new())
        .manage(membership::Members::default())
        .manage(session_leftovers::Tracked::default())
        .manage(commands::RowLocks::default())
        .manage(nonce_store::NonceStore::new())
        .manage(lid_awake::LidAwakeState::default())
        .manage(idle_awake::IdleAwakeState::default())
        .manage(sync::SyncDirty(std::sync::Arc::new(tokio::sync::Notify::new())))
        .manage(sync::SyncListening::default())
        // Read only by the two message routes and the hook route, never by
        // the frontend, so the builder is early enough — the build()/run()
        // gap is for state a webview can race at mount.
        .manage(session_launcher::StartGuard::default())
        .manage(peer_message::MessageDedupe::default())
        .manage(peer_message::MessageIds::default())
        .manage(tailnet::TailnetResolver::default())
        .invoke_handler(tauri::generate_handler![
            commands::get_sessions,
            commands::get_config,
            commands::get_usage_limits,
            commands::refresh_usage_limits,
            commands::get_intensity_week,
            commands::get_intensity_weeks,
            commands::apply_auto_resize,
            commands::frontend_log,
            commands::hide_window,
            commands::show_window,
            commands::quit_app,
            commands::open_history,
            commands::get_window_label,
            commands::get_history_target,
            commands::close_window,
            commands::hide_history,
            commands::set_history_font_size,
            commands::set_chat_name,
            commands::test_telegram_notification,
            commands::get_setup_state,
            commands::open_hook_script_location,
            commands::open_setup_docs,
            commands::open_docs_home,
            commands::get_about_info,
            commands::open_about,
            commands::set_window_size,
            commands::set_compact_width,
            commands::get_dialog,
        ])
        .setup(|app| {
            // Runs at `RunEvent::Ready`, AFTER the webviews exist — so it does
            // only window / tray / service wiring and reads config from state
            // already managed in the build()/run() gap below. It never manages
            // frontend-read state itself (that would reintroduce the mount race).

            // Run as a macOS accessory: no Dock icon, no app menu bar — the
            // tray icon is the only entry point, mirroring Windows where
            // skipTaskbar hides the window from the taskbar / Alt-Tab.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let current_config = app.state::<ConfigState>().snapshot();
            let server_port = current_config.server_port;
            // "Open to tray": suppress the two auto-reveal paths (the frontend's
            // `show_window` and the safety-net timer below) when launched at login
            // in minimized mode. The `SuppressInitialShow` flag itself is managed
            // in the build()/run() gap so `show_window` can't race it.
            let start_minimized = current_config.start_minimized && launched_via_autostart();

            // Apply config to the window
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_always_on_top(current_config.always_on_top);
                match (current_config.save_window_position, current_config.window_position) {
                    (true, Some(pos)) => {
                        // Restore size too if a prior run captured it. Old
                        // configs (or never-resized fresh installs) leave w/h
                        // as None and we keep the conf-default geometry.
                        commands::apply_window_position(&window, &pos);
                    }
                    _ => {
                        config_watcher::apply_default_position(&window);
                    }
                }
                // A saved position is restored verbatim — if the monitor it
                // lived on is gone (unplugged dock, resolution change), pull the
                // window back on-screen so it isn't stranded in dead space where
                // even the tray Show/Hide can't surface it.
                commands::ensure_window_on_screen(&window);
                // Install the WM_NCHITTEST + WM_NCLBUTTONDOWN subclass.
                // Lock is inactive until apply() flips it on, so this is a
                // no-op until the user picks an Up/Down mode.
                auto_resize::install_resize_lock(&window);
                // Windows: force the window class's background brush to the
                // dark theme color, so growing the window via left/right
                // resize doesn't paint a brief flash of white before the
                // webview renders into the new area. macOS: clear the window's
                // background, so the widget's own rounded corners show.
                auto_resize::set_dark_window_background(&window);

                // Safety net: if the frontend never calls `show_window`
                // (broken JS, slow webview), reveal the window anyway — unless
                // we started minimized to tray, where staying hidden is the
                // whole point.
                if !start_minimized {
                    let window_for_timeout = window.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                        if matches!(window_for_timeout.is_visible(), Ok(false)) {
                            // The frontend's own `show_window` didn't run (broken
                            // or slow JS) — reveal the window anyway. No state
                            // re-push needed: every frontend-read store is managed
                            // before the webview exists (see run()), so nothing
                            // raced a default.
                            let _ = window_for_timeout.show();
                        }
                    });
                }
            }

            // Pre-apply the history window's saved maximized state while it's
            // still hidden, so its first open this run reveals it already
            // maximized instead of flashing a normal-size frame then growing.
            // Subsequent reopens are handled in `open_history` (the window
            // keeps its maximized state across hide/show).
            if current_config.save_window_position && current_config.history_window_maximized {
                if let Some(history) = app.get_webview_window("history") {
                    if let Some(pos) = current_config.history_window_position {
                        commands::apply_window_position(&history, &pos);
                    }
                    let _ = history.maximize();
                }
            }

            tray::setup(app.handle())?;
            // Re-resolve the config path via Tauri's resolver (the build()/run()
            // gap owns the canonical one; the watcher just needs a copy).
            let config_path = app.path().app_data_dir()?.join("config.json");
            config_watcher::spawn(app.handle().clone(), config_path);
            notifications::NotificationManager::spawn(app.handle().clone());
            UsageLimitsPoller::spawn(app.handle().clone());
            liveness_reaper::spawn(app.handle().clone());
            waiting_settle::spawn(app.handle().clone());
            idle_close::spawn(app.handle().clone());
            subagent_gate::spawn(app.handle().clone());
            token_scan::spawn(app.handle().clone());
            // Clear any `disablesleep` left set by a crash the deadman missed,
            // before the watcher can arm on top of it. `disablesleep` survives
            // reboot, so a stranded flag would otherwise persist indefinitely.
            lid_awake::clear_on_start();
            lid_awake::spawn(app.handle().clone());
            // The lid-open half of the same question. Nothing to clear at
            // startup: the kernel released any assertion this process held the
            // moment the previous one exited.
            idle_awake::spawn(app.handle().clone());
            attention::spawn(app.handle().clone());
            session_restore::spawn(app.handle().clone());
            app.state::<alive_stamp::AliveStamp>().spawn_heartbeat();
            // Neither worker is gated by the platform or by `terminal_titles`, and
            // both choices are deliberate. Each `spawn` returns early where
            // `for_platform` has no adapter, so a `#[cfg]` here would assert in a third place what the
            // seam already decides — the coupling the adapter refactor removed.
            // And the config flag hot-reloads from the tray while `sync` re-reads
            // it every call, so gating on its start-time value left a user who
            // enabled titles later with checks requested and nothing to receive
            // them, silently.
            terminals::stale_check::spawn(app.handle().clone());
            terminals::labels::spawn(app.handle().clone());
            dev_servers::spawn(app.handle().clone());
            leftovers::spawn(app.handle().clone());
            local_services::spawn(app.handle().clone());
            publish_server::spawn(app.handle().clone());

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                http_server::run(handle, server_port).await;
            });

            // Multi-device sync. Pusher + reaper always run — they no-op
            // without peers/token. The listener needs the opt-in *and* a
            // token (never accept pushes unauthenticated). Like server_port,
            // changing sync.listen/listen_port/bind_scope needs a restart (the
            // bind set is chosen once, at spawn); peers, token and device_name
            // hot-reload via the pusher's per-cycle re-read.
            let dirty = app.state::<sync::SyncDirty>().inner().0.clone();
            sync::spawn_pusher(app.handle().clone(), dirty);
            sync::spawn_reaper(app.handle().clone());
            if current_config.sync.listen {
                if current_config.sync.token.as_deref().is_some_and(|t| !t.is_empty()) {
                    let handle = app.handle().clone();
                    let port = current_config.sync.listen_port;
                    let scope = current_config.sync.bind_scope;
                    tauri::async_runtime::spawn(async move {
                        sync::run_listener(handle, port, scope).await;
                    });
                } else {
                    tracing::warn!("sync.listen is on but sync.token is unset — listener not started");
                }
            }

            #[cfg(debug_assertions)]
            seed_dev_sessions(app.handle());
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Resized(_)) && window.label() == "main" {
                refit_after_restore(window);
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                match window.label() {
                    "main" => save_window_position_if_enabled(window),
                    "history" => {
                        use tauri::Emitter;
                        api.prevent_close();
                        save_history_position_if_enabled(window);
                        let _ = window.hide();
                        let _ = window.emit("history_hidden", ());
                        commands::history_closed(window.app_handle());
                    }
                    "about" => {
                        // About is informational — keep it alive across opens
                        // so we don't pay the webview cold-start each time the
                        // user picks Help → About.
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    "intensity" => {
                        // Keep the chart webview warm across closes, like about.
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    _ => {}
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // ---- Between build() and run(): PathResolver live, no webview yet. ----
    // Resolve app_data via Tauri's OWN resolver (no `dirs` dep, no version-skew
    // possible) and manage every frontend-read / path-derived store here, before
    // run() creates any webview — so a mount-time command can never race an
    // unmanaged State.
    let app_data = app
        .path()
        .app_data_dir()
        .expect("could not resolve app data dir");
    std::fs::create_dir_all(&app_data).ok();

    let config_path = app_data.join("config.json");
    // `!exists()` is the first-run signal; capture it before the save creates it.
    let is_first_run = !config_path.exists();
    let config_state = ConfigState::new(config_path);
    if is_first_run {
        // Persist defaults so external editing works from the first launch.
        let _ = config_state.save_to_disk();
    }
    // Resolve an empty sync.device_name once from the hostname (stable peer badge).
    if config_state.snapshot().sync.device_name.is_empty() {
        config_state.with_mut(|c| c.sync.device_name = default_device_name());
        let _ = config_state.save_to_disk();
    }

    let (log_guard, frontend_logger) = logging::init(&app_data);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "widget starting");
    config_state.snapshot().warn_on_conflicts();

    // Autostart: `config.autostart` records the *intent*, the OS entry is only
    // the mechanism. First run enables it by default; afterwards a missing OS
    // entry is re-created, because the Homebrew cask's `uninstall launchctl:`
    // stanza deletes the LaunchAgent on every uninstall *and* every upgrade,
    // which used to leave autostart silently off with nothing to restore it.
    //
    // Repair is deliberately one-directional. Turning a login item off in
    // System Settings leaves the plist on disk (auto-launch reports enabled
    // purely from file existence), so a `false` here cannot distinguish that
    // from a user opt-out — removing the entry would fight the OS-level choice.
    {
        use tauri_plugin_autostart::ManagerExt;
        let enabled_now = app.autolaunch().is_enabled().unwrap_or(false);
        match config_state.snapshot().autostart {
            // Never recorded: first run wants it on; an existing install
            // inherits whatever the OS already says, so someone who opted out
            // before this field existed is not switched back on.
            None => {
                let want = is_first_run || enabled_now;
                if want && !enabled_now {
                    let _ = app.autolaunch().enable();
                }
                config_state.with_mut(|c| c.autostart = Some(want));
                let _ = config_state.save_to_disk();
            }
            Some(true) if !enabled_now => {
                match app.autolaunch().enable() {
                    Ok(()) => tracing::info!("autostart entry was missing; re-created it"),
                    Err(e) => tracing::warn!(?e, "failed to re-create the autostart entry"),
                }
            }
            _ => {}
        }
    }

    // Drop the embedded Python hook next to config.json so users can point
    // ~/.claude/settings.json at it without cloning the repo.
    if let Err(e) = setup::write_hook_script(&app_data) {
        tracing::warn!(?e, "failed to write claude_hook.py to app data dir");
    }

    // "Open to tray" suppression flag — managed before run() so `show_window`
    // (a mount-time command) can't race it.
    let start_minimized = config_state.snapshot().start_minimized && launched_via_autostart();
    app.manage(commands::SuppressInitialShow(
        std::sync::atomic::AtomicBool::new(start_minimized),
    ));

    // Every store the frontend reads at mount (get_config, frontend_log,
    // get_setup_state, get_sessions' name overlay, …) — all managed here, before
    // any webview exists.
    app.manage(config_state);
    app.manage(log_guard);
    app.manage(frontend_logger);
    app.manage(prompt_history::PromptHistoryStore::new(
        app_data.join("prompt_history.json"),
    ));
    app.manage(remote_history::RemoteHistoryStore::new(
        app_data.join("remote_history"),
    ));
    app.manage(chat_id_registry::ChatIdRegistry::new(
        app_data.join("session_chat_ids.json"),
    ));
    app.manage(custom_names::CustomNamesStore::new(
        app_data.join("custom_names.json"),
    ));
    app.manage(project_rename::RenameLog::new(
        app_data.join("project_renames.json"),
    ));
    app.manage(dev_servers::DevServers::new(
        app_data.join(dev_servers::FILE_NAME),
    ));
    app.manage(session_control::ControlMarks::new(
        app_data.join(session_control::FILE_NAME),
    ));
    app.manage(leftovers::Leftovers::new(&app_data));
    app.manage(local_services::LocalServices::new(&app_data));
    app.manage(received_messages::ReceivedMessages::new(
        app_data.join(received_messages::FILE_NAME),
    ));
    app.manage(std::sync::Arc::new(workspace_memory::WorkspaceMemory::new(
        app_data.join(workspace_memory::FILE_NAME),
    )));
    app.manage(alive_stamp::AliveStamp::new(
        app_data.join("alive_stamp.json"),
    ));
    app.manage(usage_cache::UsageCacheStore::new(
        app_data.join("usage_cache.json"),
    ));
    app.manage(usage_history::UsageHistoryStore::new(
        app_data.join("usage_history.jsonl"),
    ));
    app.manage(token_history::TokenHistoryStore::new(
        app_data.join("token_history.jsonl"),
    ));
    app.manage(token_scan::ScanClock::default());
    app.manage(remote_usage::RemoteUsageStore::new(
        app_data.join("remote_usage"),
    ));
    app.manage(remote_tokens::RemoteTokenStore::new(
        app_data.join("remote_tokens"),
    ));
    // Compact-view width memory (runtime-only). Managed before the webview so
    // the mount-time compact-width command and the close-time save can't race a
    // missing state.
    app.manage(commands::CompactWidth::default());

    app.run(|_app, _event| {});
}

/// Ask the frontend for a fresh measurement once the OS hands the widget's
/// geometry back, i.e. on the minimized → restored edge.
///
/// Recovery cannot start in the frontend. Minimizing does not resize the
/// WebView2 child, so `window.innerHeight` stays frozen at its pre-minimize
/// value for the whole minimized stretch and across the restore — which makes
/// every frontend heuristic keyed on it read the window as already fitting, the
/// collapse self-heal (`vh * 2 < desired`) included. Observed in widget.jsonl:
/// `inner_height: 118` and `heal: 0` on every measure while the real client area
/// was 26px. Rust holds the only honest signal that the window came back, so it
/// is Rust that has to ask. Without this the widget kept whatever height the
/// restore produced until some unrelated session update happened to fire a
/// measure — indefinitely, if the agents were idle.
fn refit_after_restore(window: &tauri::Window) {
    use tauri::{Emitter, Manager};
    let app = window.app_handle();
    let Some(main) = app.get_webview_window("main") else { return };
    if !auto_resize::resized_is_restore(&main) {
        return;
    }
    tracing::debug!("window restored from minimized — requesting re-fit");
    let _ = app.emit("refit_window", ());
}

fn save_history_position_if_enabled(window: &tauri::Window) {
    use tauri::Manager;
    let Some(state) = window.try_state::<ConfigState>() else { return };
    if !state.snapshot().save_window_position { return }
    // Minimized windows report the iconic rect, not their own bounds — the same
    // trap the main window's save guards against. This one is decorated and
    // user-minimizable, so it is reachable without a full-screen app involved.
    if window.is_minimized().unwrap_or(false) {
        tracing::debug!("history window minimized at close — keeping the previously saved position");
        return;
    }
    let maximized = window.is_maximized().unwrap_or(false);
    state.with_mut(|c| c.history_window_maximized = maximized);
    // Only capture bounds while unmaximized. A maximized window's outer rect
    // is inflated by the frame, so saving it would grow the window on reopen;
    // keep the last unmaximized geometry as the restore bounds instead.
    if !maximized {
        if let Ok(pos) = window.outer_position() {
            let size = window.outer_size().ok();
            state.with_mut(|c| {
                c.history_window_position = Some(config::WindowPosition {
                    x: pos.x,
                    y: pos.y,
                    width: size.map(|s| s.width),
                    height: size.map(|s| s.height),
                })
            });
        }
    }
    let _ = state.save_to_disk();
}

fn save_window_position_if_enabled(window: &tauri::Window) {
    use tauri::Manager;
    let Some(state) = window.try_state::<ConfigState>() else {
        return;
    };
    let should_save = state.snapshot().save_window_position;
    if !should_save {
        return;
    }
    // Same rule as `auto_resize::is_minimized` (see its doc comment for why
    // "can't tell" means not minimized): a minimized window reports the OS's
    // iconic rect, so saving here would persist a 237x39 sliver at
    // (-32000, -32000) as the widget's restore bounds — and `apply_window_position`
    // writes that size back on the next launch. The height self-corrects on the
    // first measure, but nothing ever rewrites the width, so the widget would
    // come back clamped to the declared `minWidth` instead of the user's own.
    // Narrow but real. Both quit paths call `std::process::exit(0)` and never
    // reach this; Alt+F4 needs focus, which a minimized window can't have; and
    // shutdown/logoff doesn't reach it either, since tao leaves
    // WM_QUERYENDSESSION deliberately unhandled. What remains is a WM_CLOSE
    // that needs no focus — Task Manager "End task", `taskkill` without `/F` —
    // arriving while a full-screen app has the widget minimized. Keeping the
    // previously saved geometry beats overwriting it with the icon's.
    if window.is_minimized().unwrap_or(false) {
        tracing::debug!("window minimized at close — keeping the previously saved position");
        return;
    }
    let Ok(pos) = window.outer_position() else {
        return;
    };
    let Ok(size) = window.outer_size() else {
        return;
    };
    let (live_w, live_h) = (size.width as i32, size.height as i32);
    // If the widget is currently shrunk to compact width, persist the
    // *non-compact* width instead — reconstructed right-anchored from the width
    // captured on entering compact — so the transient compact width is never
    // saved and a reopen restores the user's real width. Only width and x are
    // reconstructed: compact never touches height, so the live height already is
    // the non-compact height (and this matches the toggle-out restore path).
    let (save_x, save_w) = match window.try_state::<commands::CompactWidth>() {
        Some(cw) => {
            let shrunk = {
                let g = cw.0.lock().unwrap();
                (g.shrunk, g.non_compact_width)
            };
            match shrunk {
                (true, Some(ncw)) => (pos.x + live_w - ncw, ncw),
                _ => (pos.x, live_w),
            }
        }
        None => (pos.x, live_w),
    };
    let save_h = live_h;
    state.with_mut(|c| {
        c.window_position = Some(config::WindowPosition {
            x: save_x,
            y: pos.y,
            width: Some(save_w as u32),
            height: Some(save_h as u32),
        });
    });
    let _ = state.save_to_disk();
}

#[cfg(debug_assertions)]
fn seed_dev_sessions(app: &tauri::AppHandle) {
    use crate::commands::{emit_sessions_updated, now_ms};
    use crate::state::{AgentSession, DialogEntry, DialogRole, RemoteDevice, SetInput, Status};
    use tauri::Manager;

    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let now = now_ms();
    let s = 1000;
    let min = 60 * s;

    state.apply_set(
        SetInput {
            id: "claude-code-dashboard".into(),
            status: Status::Working,
            label: Some("I want to migrate an existing electron project to tauri framework".into()),
            source: Some("claude-code".into()),
            model: Some("claude-opus-4-7".into()),
            input_tokens: Some(75_000),
            reported_window: None,
            dialog_entry: None,
            waiting_backstop_armed: false,
            turn_begun_by: None,
            delegated_task: None,
            message_line: None,
            message_is_reply: None,
        },
        now - 3 * min,
        &[],
        None,
    );

    state.apply_set(
        SetInput {
            id: "auth-service".into(),
            status: Status::Working,
            label: Some("Add pytest coverage for auth module".into()),
            source: Some("claude-code".into()),
            model: Some("claude-sonnet-4-6".into()),
            input_tokens: Some(152_000),
            reported_window: None,
            dialog_entry: None,
            waiting_backstop_armed: false,
            turn_begun_by: None,
            delegated_task: None,
            message_line: None,
            message_is_reply: None,
        },
        now - 4 * min - 12 * s,
        &[],
        None,
    );
    state.apply_set(
        SetInput {
            id: "auth-service".into(),
            status: Status::Blocked,
            label: Some("Can I run bash: pytest -xvs tests/test_auth.py?".into()),
            source: None,
            model: None,
            input_tokens: Some(152_000),
            reported_window: None,
            dialog_entry: None,
            waiting_backstop_armed: false,
            turn_begun_by: None,
            delegated_task: None,
            message_line: None,
            message_is_reply: None,
        },
        now - 45 * s,
        &[],
        None,
    );

    // A fake remote device so the badge + prefix-stripped name render in
    // `cargo tauri dev` without running a second instance.
    state.remote.lock().unwrap().insert(
        "macbook".into(),
        RemoteDevice {
            sessions: vec![AgentSession {
                id: "macbook/bga-assistant".into(),
                status: Status::Done,
                status_before_working: Status::Idle,
                label: "Refactor the move validator".into(),
                original_prompt: Some("Refactor the move validator".into()),
                task_started_at: now - 10 * min,
                dialog: vec![
                    DialogEntry { role: DialogRole::User, text: "Refactor the move validator".into(), timestamp: now - 10 * min, status: Status::Working, task_start: true, boundary: None },
                    DialogEntry { role: DialogRole::Assistant, text: "Done — extracted the rules table.".into(), timestamp: now - 2 * min, status: Status::Done, task_start: false, boundary: None },
                ],
                source: "claude-code".into(),
                model: Some("claude-sonnet-4-6".into()),
                input_tokens: Some(48_000),
                reported_window: None,
                updated: now - 2 * min,
                state_entered_at: now - 2 * min,
                working_accumulated_ms: 8 * min as u64,
                waiting_backstop_armed: false,
                display_name: None,
                origin: Some("macbook".into()),
                instruction_drift: false,
                canary: crate::state::Canary::Off,
                attended_at: None,
                reply_complete: false,
                content_seen_at: None,
                origin_label: None,
                relay_exchange_from: None,
                held_question: None,
                delegated_task: None,
                message_line: None,
                clean_claim_at: None,
                read: false,
                name_shared_by: None,
                controlled: false,
                worker_of: None,
                workers_waiting: None,
                nested: false,
                row_line: None,
                context_window: None,
                task_lines: Vec::new(),
                dialog_rev: 0,
                shown_name: String::new(),
                subagent_gate: None,
                terminal_stale_at: None,
            }],
            last_seen: now,
            origin_addr: "http://127.0.0.1:9078".into(),
            registry_sessions: None,
            identity: crate::tailnet::Attestation::Claimed,
        },
    );

    emit_sessions_updated(app);
}
