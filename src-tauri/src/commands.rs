use std::collections::{HashMap, HashSet};

use crate::config::{Config, ConfigState, SessionSort};
use crate::custom_names::CustomNamesStore;
use crate::log_watcher::WatcherRegistry;
use crate::membership::{Left, Members, Membership};
use crate::prompt_history::PromptHistoryStore;
use crate::setup;
use crate::state::{AgentSession, AppState, Attention, BoundaryKind, Canary};
use crate::nonce_store::Confirmation;
use crate::telegram::TelegramNotifier;
use crate::usage_limits::{UsageLimitsState, UsageView};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

/// Snapshot local + remote sessions and fill each `display_name` from the
/// custom-names store. The name rides on the session so the frontend renders
/// it without a separate lookup channel. This is the single point where the
/// local and synced-from-peers worlds combine — remote rows get the overlay
/// too (keyed by their namespaced "{device}/{id}"), so renaming a remote row
/// works and stays a local-only decoration.
pub(crate) fn resolved_snapshot(app: &AppHandle) -> Vec<AgentSession> {
    resolved_snapshot_versioned(app).1
}

/// [`resolved_snapshot`] plus the `AppState::snapshot_versioned` ticket for the
/// *local* half, which is the half a terminal title is written from.
///
/// The remote half is deliberately outside the ticket: it comes from a second
/// lock and no surface that outlives an emit is built from it, so ordering it
/// would be bookkeeping nothing reads. A ticket of 0 means there was no
/// `AppState` to ask — the only way to get one — and every consumer treats it as
/// older than anything it has already applied.
fn resolved_snapshot_versioned(app: &AppHandle) -> (u64, Vec<AgentSession>) {
    let Some(state) = app.try_state::<AppState>() else {
        return (0, Vec::new());
    };
    let (seq, mut sessions) = state.snapshot_versioned();
    sessions.extend(state.remote_snapshot());
    if let Some(names) = app.try_state::<CustomNamesStore>() {
        names.apply(&mut sessions);
    }
    // Stamp the canary status for local rows from the live nonce store so the
    // frontend can color the agent name. `Alive` requires the marker to have been
    // *observed* at least once, so the green never over-claims; before that a
    // session is `Awaiting` its first finished turn, or `Missed` once a completion
    // turn has ended without the marker. A disabled
    // feature, a pre-feature session, or a post-restart row (in-memory nonce lost)
    // all read `Off`. Remote rows stay `Off` — this device isn't running the canary
    // for them.
    if let (Some(ns), Some(cfg_state)) = (app.try_state::<crate::nonce_store::NonceStore>(), app.try_state::<ConfigState>()) {
        let enabled = cfg_state.config.lock().unwrap().instruction_canary_enabled;
        for s in sessions.iter_mut().filter(|s| s.origin.is_none()) {
            s.canary = match ns.confirmation(&s.id) {
                Some(_) if enabled && s.instruction_drift => Canary::Dead,
                Some(Confirmation::Seen) if enabled => Canary::Alive,
                Some(Confirmation::Missed) if enabled => Canary::Missed,
                Some(Confirmation::Awaiting) if enabled => Canary::Awaiting,
                _ => Canary::Off,
            };
        }
    }
    if let Some(marks) = app.try_state::<crate::session_control::ControlMarks>() {
        marks.apply(&mut sessions);
    }
    stamp_name_sharing(app, &mut sessions);
    (seq, sessions)
}

/// Count how many live sessions answer to each local row's *name*, for
/// [`AgentSession::name_shared_by`].
///
/// Must run after the custom names are applied, since the name in question is
/// `display_label` — what `terminal_title::build_title` puts on the tab, and
/// therefore the string two tabs can end up sharing.
///
/// Two sources, one number, because both produce the same thing: identically
/// captioned tabs. Several sessions can derive **one** row — a
/// `--fork-session --resume` migration, or, with `projects_root` unset, two
/// projects whose directory basenames match — and `terminal_title::sync` titles
/// whichever of them fired the last hook, so both tabs end up carrying that one
/// row's caption. Separately, two **rows** can be renamed alike, which
/// `custom_names::set` does not prevent. Summing the per-row counts across a
/// shared label covers both without asking which happened.
///
/// This is what `attention::resolve_row` is up against, and it is worth more than
/// the attention gap: everything keyed on a row id is guessing which conversation
/// it means — the transcript watcher restarts on whichever session spoke last,
/// the dialogs interleave, `tab_pid` and `inbox_for` refuse, and the liveness
/// reaper can drop a row a live session still holds.
fn stamp_name_sharing(app: &AppHandle, sessions: &mut [AgentSession]) {
    let Some(registry) = app.try_state::<crate::session_registry::SessionRegistry>() else { return };
    // The config guard is taken and released before the registry call:
    // `SessionRegistry::refresh` does a directory read plus a full process
    // enumeration on a cache miss, and holding `ConfigState` across that would
    // put `config_watcher` behind blocking I/O.
    let root = app.try_state::<ConfigState>().and_then(|c| c.config.lock().unwrap().projects_root.clone());
    let anchors = app.try_state::<crate::chat_id_registry::ChatIdRegistry>();
    let anchored = |sid: &str| anchors.as_ref().and_then(|r| r.anchored(sid));
    // Unreadable stays unreadable: leaving every row `None` says "not
    // established", where writing 1 everywhere would assert a uniqueness nothing
    // checked.
    let Some(live) = registry.live_sessions(root.as_deref(), now_ms()) else { return };
    // Keyed by the *anchored* row id, the same resolution `agent_roster` and
    // `session_restore` perform: a `cd`-ed session derives another row's id, and
    // counting under the raw derivation files it against a row it is not in.
    let mut per_row: HashMap<String, usize> = HashMap::new();
    for s in &live {
        *per_row.entry(s.row_id(&anchored)).or_default() += s.sessions();
    }
    let per_name = name_counts(sessions, &per_row);
    for s in sessions.iter_mut().filter(|s| s.origin.is_none()) {
        let shared = per_name.get(s.display_label()).copied();
        s.name_shared_by = shared;
    }
}

/// How many things answer to each local row's display label, given how many live
/// sessions the registry maps to each row.
///
/// Pure, because the floor is the subtle part: **a row counts at least once even
/// where the registry knows no session for it**. That is what keeps the number in
/// step with `attention::resolve_row`, which refuses two rows sharing a label
/// whether or not either has a live session behind it. Summing bare session counts
/// would leave the marker silent on exactly the rows the sensor had already given
/// up on — a warning that lies by staying quiet, which is worse than no warning.
fn name_counts(sessions: &[AgentSession], per_row: &HashMap<String, usize>) -> HashMap<String, usize> {
    let mut per_name: HashMap<String, usize> = HashMap::new();
    for s in sessions.iter().filter(|s| s.origin.is_none()) {
        *per_name.entry(s.display_label().to_string()).or_default() += per_row.get(&s.id).copied().unwrap_or(0).max(1);
    }
    per_name
}

/// The snapshot everything the *user* looks at is built from: [`resolved_snapshot`]
/// plus [`stamp_read`] and each row's [`AgentSession::row_line`] and
/// [`AgentSession::task_lines`].
///
/// The split is the point. `resolved_snapshot` answers "what is each agent doing",
/// which is what `/api/agents` and the sync push report; this answers "what should
/// this person see", which additionally depends on whether they have already read
/// it. Only the frontend and the terminal titles want the second question.
pub(crate) fn display_snapshot(app: &AppHandle) -> Vec<AgentSession> {
    display_snapshot_versioned(app).1
}

/// [`display_snapshot`] carrying the [`resolved_snapshot_versioned`] ticket.
pub(crate) fn display_snapshot_versioned(app: &AppHandle) -> (u64, Vec<AgentSession>) {
    let (seq, mut sessions) = resolved_snapshot_versioned(app);
    // `attention_tracking` is a *display* preference — "show me which finished
    // rows I have been through" — so both arms of it are decided here, which is
    // the only place that sees every row whatever machine ran it. A local row
    // arrives unstamped and the first arm supplies its verdict; a synced row
    // arrives carrying its origin's, and the second arm is what lets this
    // dashboard decline to draw it. Deciding the second arm at the door instead
    // (in `sync::ingest`) was tried and dropped: a push in flight carries a
    // config snapshot read before the switch moved, so it re-added a verdict
    // the teardown had just cleared and nothing corrected it until the next
    // heartbeat. Level-triggered here, there is no window at all.
    if app.try_state::<ConfigState>().is_some_and(|c| c.config.lock().unwrap().attention_tracking) {
        stamp_read(&mut sessions);
    } else {
        forget_read(&mut sessions);
    }
    let cfg = app.try_state::<ConfigState>().map(|c| c.snapshot());
    for s in sessions.iter_mut() {
        s.row_line = s.row_line();
        s.task_lines = s.task_lines();
        s.shown_name = s.shown_name().to_owned();
        s.context_window = cfg.as_ref().and_then(|cfg| crate::notifications::session_window(s, &cfg.context_window_tokens));
    }
    if let Some(cfg) = cfg {
        sort_rows(&mut sessions, cfg.session_sort, cfg.group_by_host);
    }
    let sessions = stamp_workers(sessions);
    (seq, sessions)
}

/// Draw each worker under its parent: a row whose [`AgentSession::worker_of`]
/// names a row in `rows` is marked [`AgentSession::nested`] and moved directly
/// beneath that row, the workers of one parent keeping the order [`sort_rows`]
/// gave them, and the parent is stamped with [`AgentSession::workers_waiting`].
/// A worker whose parent is absent stays where it was sorted, unmarked, so a
/// worktree session with no session in its main checkout is an ordinary row.
///
/// `Blocked` outranks `Error` in the roll-up because a blocked worker is
/// waiting on the user, while an errored one has stopped on its own. A
/// controlled worker ([`AgentSession::controlled`]) is left out of it, since
/// the agent running it answers its turns, not the user.
pub(crate) fn stamp_workers(rows: Vec<AgentSession>) -> Vec<AgentSession> {
    use crate::state::{Status, WorkerAlert};
    let parents: HashSet<String> = rows.iter().filter(|s| s.worker_of.is_none()).map(|s| s.id.clone()).collect();
    let parent_of = |s: &AgentSession| s.worker_of.clone().filter(|p| parents.contains(p));
    let mut workers: HashMap<String, Vec<AgentSession>> = HashMap::new();
    let mut tops = Vec::with_capacity(rows.len());
    for mut s in rows {
        match parent_of(&s) {
            Some(p) => {
                s.nested = true;
                workers.entry(p).or_default().push(s);
            }
            None => tops.push(s),
        }
    }
    let mut out = Vec::with_capacity(tops.len() + workers.values().map(Vec::len).sum::<usize>());
    for mut top in tops {
        let mine = workers.remove(&top.id).unwrap_or_default();
        let count = |status: Status| mine.iter().filter(|w| !w.controlled && w.status == status).count();
        top.workers_waiting = [Status::Blocked, Status::Error].into_iter().map(|status| WorkerAlert { status, count: count(status) }).find(|a| a.count > 0);
        out.push(top);
        out.extend(mine);
    }
    out
}

/// Put the rows in the order the widget lists them. With `group_by_host` the
/// local rows come first and each synced device's rows follow as a block, the
/// blocks in device-name order; `order` then ranks the rows inside each block.
/// Rows `order` cannot tell apart go local first, then by device name, then by
/// the shown name and the id, so two rows never swap places between emits.
///
/// A synced row's `state_entered_at` is its origin's clock, so under
/// `RecentUpdate` with rows mixed, a skewed peer clock shifts that device's
/// rows by the skew.
pub(crate) fn sort_rows(rows: &mut [AgentSession], order: SessionSort, group_by_host: bool) {
    rows.sort_by_cached_key(|s| {
        // `None` sorts first, which puts this machine's rows ahead of every
        // device's.
        let host = s.origin.as_ref().map(|d| d.to_lowercase());
        let name = s.shown_name().to_lowercase();
        let primary = match order {
            SessionSort::RecentUpdate => (std::cmp::Reverse(s.state_entered_at), String::new()),
            SessionSort::Name => (std::cmp::Reverse(0), name.clone()),
        };
        (group_by_host.then(|| host.clone()), primary, host, name, s.id.clone())
    });
}

/// Mark the finished local rows the user has already looked at.
///
/// This used to rewrite `status` to `Idle` instead, which worked while `Done`
/// meant finished-*and-unread*. It does not now: `Done` covers both halves and
/// `Idle` is a confirmed claim that there is nothing to come back to, so writing
/// it here would say a row was wrapped up because somebody glanced at it.
///
/// Stamped at display time rather than stored in `AppState`, which buys three
/// things. A machine reading `/api/agents` learns what the *agent* did and
/// nothing about whether a human at this keyboard has looked at their screen —
/// the sync push does carry the verdict, deliberately and to this user's own
/// peers alone, but it reads `attention()` for itself rather than this flag, and
/// the observation behind it travels nowhere.
/// `state_entered_at` is untouched, so the row keeps counting from when
/// the agent finished instead of restarting from when it was read. And the
/// late-flush case needs no machinery: where `Stop` settles a row `Done` before
/// Claude Code writes the final reply (about one turn in seven), a read landing
/// in that gap is undone for free the moment the text arrives and moves
/// `content_at` past the stamp.
///
/// **Remote rows are skipped, and that is what makes them work.** They arrive
/// with `read` already set — `sync::ingest` writes the origin's own verdict from
/// `SessionSync::attended` — so a row reads the same on both dashboards
/// whichever machine was in front of it. Judging one here instead would mean
/// re-deriving `attention()` against a `content_at` whose dialog term is this
/// device's lagging copy, which answers `Seen` for an answer the origin still
/// calls unread: hiding unread work, the one direction this feature refuses.
/// Overwriting the pushed value with a `false` would be the same mistake with a
/// simpler shape.
pub(crate) fn stamp_read(sessions: &mut [AgentSession]) {
    for s in sessions.iter_mut() {
        match s.origin {
            // A local row's verdict is decided here and nowhere else.
            None => s.read = s.attention() == Attention::Seen,
            // A synced row arrives carrying its origin's verdict, and this
            // machine may additionally have observed a read of its own — an SSH
            // or tmux tab here rendering that agent. Either is enough, so the
            // two are OR-ed rather than one overwriting the other: the origin
            // cannot see a tab on this machine, and this machine cannot see the
            // keyboard over there.
            //
            // Not symmetric with the arm above, and deliberately: the pushed
            // half is never recomputed here, because re-deriving it would compare
            // the origin's stamp against a `content_at` built from this device's
            // lagging dialog copy and could call unread work read. The local half
            // is derived, because the observation behind it was made here.
            Some(_) => s.read = s.read || s.attention() == Attention::Seen,
        }
    }
}

/// Draw every finished row the same way — the other arm of
/// `config.attention_tracking`, for a dashboard whose user turned the feature
/// off.
///
/// It exists because the two kinds of row arrive differently. A local row is
/// `false` in `AppState` and simply never gets stamped, so leaving it alone
/// would do; a synced row arrives carrying its origin's verdict, and that
/// machine's switch is not this one's to inherit. Both are swept rather than
/// just the remote ones, so "off" means one unconditional statement about the
/// whole snapshot instead of a claim about which half could have held a value.
fn forget_read(sessions: &mut [AgentSession]) {
    for s in sessions.iter_mut() {
        s.read = false;
    }
}

#[tauri::command]
pub fn get_sessions(app: AppHandle) -> Vec<AgentSession> {
    let mut sessions = display_snapshot(&app);
    for_frontend(&mut sessions);
    sessions
}

/// Reduce rows to what the frontend's row list carries: each dialog swapped for
/// its [`dialog_rev`](crate::state::dialog_rev), since the widget draws none of
/// it and the history window fetches the one it shows through [`get_dialog`].
/// Shared by `get_sessions` and `publish_sessions`, the two ways rows reach a
/// webview.
fn for_frontend(sessions: &mut [AgentSession]) {
    for s in sessions.iter_mut() {
        s.dialog_rev = crate::state::dialog_rev(&s.dialog);
        s.dialog = Vec::new();
    }
}

#[tauri::command]
pub fn get_config(app: AppHandle) -> Config {
    // ConfigState is managed in the builder chain before `.setup()` and before
    // any webview exists (see lib.rs run()), so it is always present by the time
    // a `get_config` IPC can run. No `unwrap_or_default` fallback — that used to
    // hand back `Config::default()` (auto_resize None) when the webview beat
    // setup()'s late `.manage()`, which the frontend latched and stayed stuck on.
    app.state::<ConfigState>().snapshot()
}

#[tauri::command]
pub fn get_usage_limits(state: State<UsageLimitsState>) -> UsageView {
    state.view()
}

#[tauri::command]
pub fn refresh_usage_limits(state: State<UsageLimitsState>) -> bool {
    state.request_refresh()
}

/// Resolve the start of a week in **local time** (Monday 00:00) as ms-epoch.
/// `week_offset` is relative to the current local week: `0` = this week, `-1` =
/// last week, etc. Keeping week alignment here (vs. the client) means the pure,
/// tz-free chart builders never have to know about timezones.
///
/// DST caveat: the bucket grid is a fixed 7×24×6 layout, so a week containing a
/// clock change is off by ±1h in its final bucket. Acceptable for a personal
/// dashboard.
fn local_week_start_ms(week_offset: i32) -> Result<i64, String> {
    use chrono::{Datelike, Duration, Local, TimeZone};
    let today = Local::now().date_naive();
    let monday = today - Duration::days(today.weekday().num_days_from_monday() as i64);
    let target_monday = monday + Duration::weeks(week_offset as i64);
    let naive_midnight = target_monday.and_hms_opt(0, 0, 0).ok_or("invalid week start")?;
    let dt = Local
        .from_local_datetime(&naive_midnight)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive_midnight).latest())
        .ok_or("could not resolve local week start")?;
    Ok(dt.timestamp_millis())
}

/// Local usage samples unioned with every synced peer's, sorted ascending by
/// `ts`. The 5h/7d counter is account-wide, so a peer's polls during the
/// windows this device's app was closed describe the same timeline — merging
/// them completes the quota figures beside the chart (`build_weekly_quota`
/// walks the combined timeline and clamps each step to a non-negative delta, so
/// the extra interleaved points are harmless where coverage overlaps). Tolerant
/// of either store being absent.
fn merged_usage_records(app: &AppHandle) -> Vec<crate::usage_history::UsageHistoryRecord> {
    let mut records = app
        .try_state::<crate::usage_history::UsageHistoryStore>()
        .map(|s| s.read_all())
        .unwrap_or_default();
    if let Some(remote) = app.try_state::<crate::remote_usage::RemoteUsageStore>() {
        records.extend(remote.all_records());
    }
    records.sort_by_key(|r| r.ts);
    records
}

/// Every token record this device holds, reduced to one row per `message.id`.
///
/// Reduction is mandatory rather than defensive: Claude Code writes one
/// transcript line per content block of a response, each repeating the whole
/// usage object, so summing the stored rows inflates a total by ~2x.
/// Unions this device's records with every peer's, since the chart is meant to
/// show account-wide work and transcripts are per-machine.
fn merged_token_records(app: &AppHandle) -> Vec<crate::token_history::TokenRecord> {
    let mut all = match app.try_state::<crate::token_history::TokenHistoryStore>() {
        Some(store) => store.read_all(),
        None => Vec::new(),
    };
    if let Some(remote) = app.try_state::<crate::remote_tokens::RemoteTokenStore>() {
        all.extend(remote.all_records());
    }
    // Reducing after the union matters: the same `message.id` can arrive from
    // two devices (one scanned it, one received it), and only a reduction over
    // the combined set collapses that.
    crate::token_history::reduce_by_id(&all)
}

/// The chart's steepness below and above its reference, each falling back to
/// its default when unset or outside `(0, 1)`.
fn token_scale_drops(app: &AppHandle) -> (f64, f64) {
    let cfg = app.try_state::<ConfigState>().map(|c| c.snapshot());
    let valid = |v: Option<f64>, default: f64| v.filter(|v| *v > 0.0 && *v < 1.0).unwrap_or(default);
    (
        valid(cfg.as_ref().and_then(|c| c.intensity_halving_drop), crate::token_history::DEFAULT_HALVING_DROP),
        valid(cfg.as_ref().and_then(|c| c.intensity_doubling_drop), crate::token_history::DEFAULT_DOUBLING_DROP),
    )
}

/// Half-height value for one 10-minute token bar, from config.
fn token_axis_max(app: &AppHandle) -> f64 {
    app.try_state::<ConfigState>()
        .and_then(|c| c.snapshot().intensity_axis_max_tokens)
        .filter(|v| *v > 0.0)
        .unwrap_or(crate::token_history::DEFAULT_AXIS_MAX_TOKENS)
}

/// How far back the chart lets the user go: the start of the oldest week that
/// holds real work.
///
/// Not the oldest record, and deliberately not the oldest *usage* sample either.
/// The bars are token counts, so a week with no transcripts left to scan has
/// nothing to draw however much the account spent that week — and the first
/// weeks the scanner can reach are a trickle rather than a start, one or two
/// sessions whose whole week renders as hatching with a hair of a bar in it.
/// [`token_history::oldest_week_with_work`] trims those leading weeks; anything
/// after the floor is kept, quiet weeks included.
///
/// Falls back to the oldest record when no week clears the bar, so a fresh
/// install shows what it has instead of nothing.
fn intensity_floor_ms(records: &[crate::token_history::TokenRecord], min_tokens: f64) -> Result<Option<i64>, String> {
    let Some(oldest) = records.iter().map(|r| r.ts).min() else {
        return Ok(None);
    };
    let starts = week_starts_back_to(oldest)?;
    let floor = crate::token_history::oldest_week_with_work(records, &starts, min_tokens);
    Ok(Some(floor.unwrap_or(oldest)))
}

/// Local week starts from the current week back to the one holding `bound_ms`,
/// newest first — the grid both intensity commands walk, one to weigh each week
/// and one to build it.
///
/// The 520 is not a limit on how much history may be shown: every caller passes
/// a bound drawn from real records, so it is only a refusal to loop forever on a
/// clock that reads 1970.
fn week_starts_back_to(bound_ms: i64) -> Result<Vec<i64>, String> {
    let mut starts = Vec::new();
    for offset in 0..=520i32 {
        let week_start_ms = local_week_start_ms(-offset)?;
        starts.push(week_start_ms);
        if week_start_ms <= bound_ms {
            break;
        }
    }
    Ok(starts)
}

/// How much work a leading week must hold to be worth showing, from config.
/// `null` restores the default; `0` trims nothing. Negatives are clamped rather
/// than refused — every week clears a threshold of zero, which is the same
/// answer a negative one was asking for.
fn min_week_tokens(app: &AppHandle) -> f64 {
    app.try_state::<ConfigState>()
        .and_then(|c| c.snapshot().intensity_min_week_tokens)
        .map(|v| v.max(0.0))
        .unwrap_or(crate::token_history::MIN_WEEK_TOKENS)
}

fn scanned_until(app: &AppHandle) -> Option<i64> {
    app.try_state::<crate::token_scan::ScanClock>().and_then(|c| c.covered_until())
}

/// Build the work intensity chart for one week (see `local_week_start_ms`):
/// token bars from the transcript scan, plus each day's share of the 7-day
/// quota and each bar's colouring limit percentage from the usage poller.
#[tauri::command]
pub fn get_intensity_week(week_offset: i32, app: AppHandle) -> Result<crate::token_history::TokenWeekChart, String> {
    let week_start_ms = local_week_start_ms(week_offset)?;
    let (halving_drop, doubling_drop) = token_scale_drops(&app);
    let records = merged_token_records(&app);
    let usage = merged_usage_records(&app);
    let quota = crate::usage_history::build_weekly_quota(&usage, week_start_ms);
    let limit = crate::usage_history::build_bucket_limit_pct(&usage, week_start_ms);
    let resets = crate::usage_history::seven_day_resets(&usage);
    Ok(crate::token_history::build_token_week_chart(
        &records,
        week_start_ms,
        token_axis_max(&app),
        halving_drop,
        doubling_drop,
        &quota,
        &limit,
        intensity_floor_ms(&records, min_week_tokens(&app))?,
        scanned_until(&app),
        &resets,
    ))
}

/// Build a chart for every week from the current one back to the oldest week
/// worth showing (see `intensity_floor_ms`), newest first. Powers the "by week"
/// overview (one row per week). Reads both histories once and reuses them across
/// weeks.
#[tauri::command]
pub fn get_intensity_weeks(app: AppHandle) -> Result<Vec<crate::token_history::TokenWeekChart>, String> {
    let records = merged_token_records(&app);
    let usage = merged_usage_records(&app);
    let Some(data_min) = intensity_floor_ms(&records, min_week_tokens(&app))? else {
        return Ok(Vec::new());
    };
    let axis_max = token_axis_max(&app);
    let (halving_drop, doubling_drop) = token_scale_drops(&app);
    let scanned = scanned_until(&app);
    let resets = crate::usage_history::seven_day_resets(&usage);
    Ok(week_starts_back_to(data_min)?
        .into_iter()
        .map(|week_start_ms| {
            let quota = crate::usage_history::build_weekly_quota(&usage, week_start_ms);
            let limit = crate::usage_history::build_bucket_limit_pct(&usage, week_start_ms);
            crate::token_history::build_token_week_chart(&records, week_start_ms, axis_max, halving_drop, doubling_drop, &quota, &limit, Some(data_min), scanned, &resets)
        })
        .collect())
}

/// Resize the main window to fit `physical_height` physical px. The frontend
/// sizes against the webview's own `devicePixelRatio` (the ratio it rasterizes
/// content at), which — unlike Rust's `window.scale_factor()` — tracks the
/// window landing on a different-DPI monitor, so nothing round-trips back here.
#[tauri::command]
pub fn apply_auto_resize(physical_height: f64, app: AppHandle) {
    let Some(window) = app.get_webview_window("main") else { return };
    let mode = app
        .try_state::<ConfigState>()
        .map(|s| s.snapshot().auto_resize)
        .unwrap_or_default();
    if let Err(e) = crate::auto_resize::apply(&window, mode, physical_height) {
        tracing::warn!(?e, physical_height, "apply_auto_resize failed");
    }
}

/// Diagnostic ping from the frontend — writes a single JSONL line to
/// widget.jsonl in the same envelope shape as backend tracing events. See
/// `logging::FrontendLogger` for why this bypasses the tracing macros.
#[tauri::command]
pub fn frontend_log(
    level: String,
    message: String,
    data: serde_json::Value,
    logger: State<crate::logging::FrontendLogger>,
) {
    logger.log(&level, &message, data);
}

#[tauri::command]
pub fn hide_window(window: WebviewWindow, app: AppHandle) -> Result<(), String> {
    window.hide().map_err(|e| e.to_string())?;
    // The About window has no parent, so hiding main leaves it open; hide it
    // too so it doesn't linger after the user dismisses the dashboard.
    if let Some(about) = app.get_webview_window("about") {
        let _ = about.hide();
    }
    Ok(())
}

/// Set when the app was auto-launched at login in "Open to tray" mode. While
/// it stays set, the two automatic reveal paths — the frontend's mount-time
/// `show_window` call and the safety-net timer in `lib.rs` — keep the main
/// window hidden, so the app lives in the tray. The tray "Show / Hide" entry
/// goes through `toggle_main` -> `reveal`, which doesn't consult this flag, so
/// the user can still surface the window whenever they ask for it.
pub struct SuppressInitialShow(pub std::sync::atomic::AtomicBool);

#[tauri::command]
pub fn show_window(window: WebviewWindow, app: AppHandle) -> Result<(), String> {
    if let Some(suppress) = app.try_state::<SuppressInitialShow>() {
        if suppress.0.load(std::sync::atomic::Ordering::SeqCst) {
            // Started minimized to tray: swallow the frontend's auto-reveal.
            return Ok(());
        }
    }
    reveal(&window)?;
    // No state re-push: every store the frontend reads at mount (ConfigState,
    // PromptHistoryStore, …) is managed before the webview exists (see lib.rs
    // run()'s build()/run() gap), so get_config / get_setup_state can't race a
    // default. The former config/setup_state re-emit backstops are gone.
    Ok(())
}

/// Bring a window fully back into view.
///
/// `show()` alone is not enough for a *minimized* window: on Windows it maps to
/// `ShowWindow(SW_SHOW)`, which redisplays the window in its current state — so
/// an iconic window is revealed as the iconic rect, a header-sized strip. That
/// is what the tray's Show produced after a full-screen game had minimized the
/// widget. Un-minimize first, which also gives `ensure_window_on_screen` a real
/// rect to judge instead of the off-every-monitor iconic one.
pub(crate) fn reveal(window: &WebviewWindow) -> Result<(), String> {
    if crate::auto_resize::is_minimized(window) {
        window.unminimize().map_err(|e| e.to_string())?;
    }
    ensure_window_on_screen(window);
    window.show().map_err(|e| e.to_string())?;
    window.set_focus().map_err(|e| e.to_string())
}

/// Whether a window is on screen, `None` where its visibility could not be read,
/// so each caller states what an unreadable answer means for it.
///
/// A minimized window still reports itself visible — minimizing doesn't clear
/// WS_VISIBLE — so the bare visibility check reads a widget some full-screen app
/// had minimized as "already showing", and `toggle_main` would hide it, costing
/// two tray clicks to get it back (the second one only revealing the icon, since
/// `show()` alone doesn't un-minimize). Minimized counts as not showing.
fn main_is_showing(window: &WebviewWindow) -> Option<bool> {
    if crate::auto_resize::is_minimized(window) {
        return Some(false);
    }
    window.is_visible().ok()
}

/// Show or hide the widget — the one implementation behind both entry points.
///
/// This deliberately lives here rather than next to either caller, because there
/// used to be two copies of it: this one behind the `toggle_window` command, and
/// a private twin in `tray.rs`. They drifted, and the drift was invisible — the
/// command has no frontend caller, so every real click went through the tray's
/// copy, and a fix applied here reached nothing the user could trigger.
pub(crate) fn toggle_main(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    // A visibility that could not be read counts as showing: the user asked
    // for a toggle, and a hide is the answer a second click undoes.
    let showing = main_is_showing(&window).unwrap_or(true);
    // The user has taken the widget's visibility into their own hands, so a
    // history window closing later must not undo it.
    MAIN_HIDDEN_FOR_HISTORY.store(false, std::sync::atomic::Ordering::SeqCst);
    if showing {
        let _ = window.hide();
        // Carry the About modal with the dashboard — leaving it visible after
        // the tray hides main produces a stray floating window.
        if let Some(about) = app.get_webview_window("about") {
            let _ = about.hide();
        }
    } else if let Err(e) = reveal(&window) {
        tracing::warn!(error = %e, "toggle_main: reveal failed");
    }
}

#[tauri::command]
pub fn quit_app(_app: AppHandle) {
    tracing::info!("quit_app invoked");
    std::process::exit(0);
}

/// Information the onboarding panel needs from Rust: the path to the deployed
/// hook script, the ready-to-paste settings.json snippet, and whether any
/// hook event has ever been received (the panel hides as soon as one has).
#[derive(Serialize, Clone)]
pub struct SetupState {
    pub hook_script_path: String,
    pub settings_snippet: String,
    pub has_history: bool,
}

#[tauri::command]
pub fn get_setup_state(app: AppHandle) -> SetupState {
    let hook_path_display = app
        .path()
        .app_data_dir()
        .map(|d| setup::path_for_snippet(&d.join(setup::HOOK_SCRIPT_FILENAME)))
        .unwrap_or_default();
    let settings_snippet = setup::build_settings_snippet(&hook_path_display);
    let has_history = app
        .try_state::<PromptHistoryStore>()
        .map(|s| s.has_any_entries())
        .unwrap_or(false);
    SetupState {
        hook_script_path: hook_path_display,
        settings_snippet,
        has_history,
    }
}

#[tauri::command]
pub fn open_hook_script_location(app: AppHandle) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    open::that(dir).map_err(|e| e.to_string())
}

/// Open the GitHub Pages install / Claude-Code-setup guide in the user's
/// default browser. URL is hard-coded so the command can't be abused as a
/// generic URL opener from the frontend.
#[tauri::command]
pub fn open_setup_docs() -> Result<(), String> {
    open::that("https://anothersava.github.io/claude-code-dashboard/pages/install")
        .map_err(|e| e.to_string())
}

/// Open the GitHub Pages documentation home in the user's default browser.
#[tauri::command]
pub fn open_docs_home() -> Result<(), String> {
    open::that("https://anothersava.github.io/claude-code-dashboard/")
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
pub struct AboutInfo {
    pub version: String,
    pub release_date: String,
    pub docs_url: String,
}

/// Convert the build-time ISO date `YYYY-MM-DD` (embedded by `build.rs`) into
/// the human-facing form `Month D, YYYY` (e.g. "May 28, 2026"). Empty input
/// or a parse failure returns an empty string so the About dialog hides the
/// line gracefully.
fn release_date_pretty() -> String {
    let raw = env!("APP_RELEASE_DATE");
    if raw.is_empty() {
        return String::new();
    }
    match chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        Ok(d) => {
            use chrono::Datelike;
            format!("{} {}, {}", d.format("%B"), d.day(), d.year())
        }
        Err(_) => raw.to_string(),
    }
}

#[tauri::command]
pub fn get_about_info(app: AppHandle) -> AboutInfo {
    AboutInfo {
        version: app.package_info().version.to_string(),
        release_date: release_date_pretty(),
        docs_url: "anothersava.github.io/claude-code-dashboard".to_string(),
    }
}

#[tauri::command]
pub fn open_about(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("about") {
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Move a window to a persisted `WindowPosition`, and resize to it when the
/// saved geometry included a size (older configs stored only x/y). Best-effort
/// — restoration errors are swallowed.
pub fn apply_window_position(window: &WebviewWindow, pos: &crate::config::WindowPosition) {
    let _ = window.set_position(tauri::PhysicalPosition::new(pos.x, pos.y));
    if let (Some(w), Some(h)) = (pos.width, pos.height) {
        let _ = window.set_size(tauri::PhysicalSize::new(w, h));
    }
}

/// Minimum overlap (physical px, per axis) between the window and some
/// monitor's work area for the window to count as reachable — enough that the
/// user can both see it and grab its drag region. A window narrower/shorter
/// than this can't be asked to overlap by more than its own span.
const MIN_ONSCREEN_OVERLAP: i32 = 64;

/// Rescue a window that has drifted entirely off every connected monitor.
///
/// A saved `window_position` is restored verbatim (`apply_window_position`),
/// and a window that was on-screen keeps its physical coordinates across a
/// monitor unplug / resolution / DPI change. Either way it can end up floating
/// in dead space where it's invisible *and* immovable — its drag region is
/// off-screen too — so the tray Show/Hide just toggles a window nobody can see.
/// Detect that and pull the window back onto the monitor it overlaps most (the
/// primary when it overlaps none), clamped fully into that work area. Returns
/// true if it moved. Call after any position restore and on every show path.
pub fn ensure_window_on_screen(window: &WebviewWindow) -> bool {
    use crate::auto_resize::WorkAreaBounds;
    // A minimized window is off every monitor by construction — the OS parks it
    // at the iconic rect, (-32000, -32000) on Windows — so the rescue below
    // would fire on every show-while-minimized and write a position derived
    // from a rect that isn't the window's. There is nothing stranded: the real
    // position comes back with the restore.
    if crate::auto_resize::is_minimized(window) {
        return false;
    }
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return false;
    };
    let (w, h) = (size.width as i32, size.height as i32);
    let Ok(monitors) = window.available_monitors() else {
        return false;
    };
    if monitors.is_empty() {
        return false;
    }
    let bounds: Vec<WorkAreaBounds> = monitors.iter().map(WorkAreaBounds::from_monitor).collect();

    // Reachable if some work area overlaps the window by a usable patch on both
    // axes — a thin sliver poking onto a screen isn't grabbable, so it doesn't
    // count as on-screen.
    let reachable = bounds.iter().any(|b| {
        b.overlap_x(pos.x, w) >= MIN_ONSCREEN_OVERLAP.min(w)
            && b.overlap_y(pos.y, h) >= MIN_ONSCREEN_OVERLAP.min(h)
    });
    if reachable {
        return false;
    }

    // Off-screen — prefer the monitor it already overlaps most; fall back to the
    // primary when it overlaps none at all, then to the first connected one.
    let target = bounds
        .iter()
        .copied()
        .filter(|b| b.intersection_area(pos.x, pos.y, w, h) > 0)
        .max_by_key(|b| b.intersection_area(pos.x, pos.y, w, h))
        .or_else(|| window.primary_monitor().ok().flatten().map(|m| WorkAreaBounds::from_monitor(&m)))
        .unwrap_or(bounds[0]);
    let (x, y) = target.clamp(pos.x, pos.y, w, h);
    tracing::info!(
        label = %window.label(),
        from = ?(pos.x, pos.y),
        to = ?(x, y),
        size = ?(w, h),
        monitors = monitors.len(),
        "ensure_window_on_screen: window was off every monitor, pulled back",
    );
    let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
    true
}

/// Right-edge padding (physical pixels) preserved when an anchored window
/// (e.g. the bottom-right main widget) grows. Mirrors
/// `config_watcher::apply_default_position`'s margin so the resized window
/// keeps the same standoff from the work-area edge.
const RESIZE_RIGHT_MARGIN: i32 = 16;

/// Resize a window to (`logical_width`, `logical_height`) CSS pixels.
/// `recenter`:
///   - `false` (e.g. main widget): if the new right edge would intrude into
///     the reserved right margin, shift left so the standoff is preserved.
///     Y is left alone except by the work-area clamp.
///   - `true` (e.g. modal About): re-center the window on its current
///     monitor along both axes, so growth doesn't slide it off-center.
///
/// Ordering: we call `set_position` BEFORE `set_size`. The reverse causes a
/// visible flicker on macOS — `set_size` grows the window past the work-area
/// floor/edge, then `set_position` shifts it back into view a frame or two
/// later. Moving first means the intermediate state (new position, old size)
/// is always on-screen.
///
/// Sizing: we compute the new outer rect from `requested × scale` instead of
/// reading `outer_size()` — pre-resize that gives the *old* size (wrong for
/// growth), and post-resize on macOS it can lag by several frames (the bug
/// that left the window off-screen before this rewrite). On Windows the DWM
/// non-client frame adds ~7px even on `decorations: false`, so the actual
/// right edge after `set_size` may land that far past where we computed —
/// well within `RESIZE_RIGHT_MARGIN` (16px), so still inside the work area.
/// Caller is responsible for clamping the requested dimensions to sensible
/// upper bounds.
#[tauri::command]
pub fn set_window_size(
    label: String,
    logical_width: f64,
    logical_height: f64,
    recenter: bool,
    app: AppHandle,
) -> Result<(), String> {
    let Some(window) = app.get_webview_window(&label) else {
        return Ok(());
    };
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let pos = window.outer_position().map_err(|e| e.to_string())?;
    let Some(monitor) = window.current_monitor().ok().flatten() else {
        // No monitor — just size and bail (can't compute work area).
        window
            .set_size(tauri::LogicalSize::new(logical_width, logical_height))
            .map_err(|e| e.to_string())?;
        return Ok(());
    };
    let work = monitor.work_area();
    let bounds = crate::auto_resize::WorkAreaBounds::from_monitor(&monitor);
    let new_w = (logical_width * scale).round() as i32;
    let new_h = (logical_height * scale).round() as i32;

    let (raw_x, raw_y) = if recenter {
        let work_center_x = work.position.x + (work.size.width as i32) / 2;
        let work_center_y = work.position.y + (work.size.height as i32) / 2;
        (work_center_x - new_w / 2, work_center_y - new_h / 2)
    } else {
        let allowed_right = work.position.x + work.size.width as i32 - RESIZE_RIGHT_MARGIN;
        let actual_right = pos.x + new_w;
        let overflow = actual_right - allowed_right;
        let x = if overflow > 0 { pos.x - overflow } else { pos.x };
        (x, pos.y)
    };
    let (new_x, new_y) = bounds.clamp(raw_x, raw_y, new_w, new_h);
    tracing::debug!(
        label = %label,
        logical = ?(logical_width, logical_height),
        scale,
        new_size = ?(new_w, new_h),
        pos = ?(pos.x, pos.y),
        target = ?(new_x, new_y),
        moved = new_x != pos.x || new_y != pos.y,
        "set_window_size",
    );

    // Position first (always on-screen intermediate state), then resize.
    if new_x != pos.x || new_y != pos.y {
        let _ = window.set_position(tauri::PhysicalPosition::new(new_x, new_y));
    }
    window
        .set_size(tauri::LogicalSize::new(logical_width, logical_height))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Runtime-only state for compact-view width. The widget's width in compact
/// view is a transient display width; the user's real (non-compact) width is
/// remembered here so leaving compact restores it and so the save-on-close path
/// never persists the compact width. Not persisted — captured on the first
/// shrink and cleared on restore, so it only ever holds a value while shrunk.
#[derive(Default)]
pub struct CompactWidth(pub std::sync::Mutex<CompactWidthState>);

#[derive(Default, Clone, Copy)]
pub struct CompactWidthState {
    /// The window is currently shrunk to compact width.
    pub shrunk: bool,
    /// Outer width in physical px captured the moment compact was entered — the
    /// width to restore on exit and to persist (right-anchored) on close. Only
    /// the width is remembered: the compact transform touches width and x only;
    /// height is a separate auto-managed axis, so the save keeps the live height.
    pub non_compact_width: Option<i32>,
}

/// Fit the main window's width to compact view, or restore the remembered
/// non-compact width. Driven by the frontend when `compact_mode` changes, and
/// re-fired while compact whenever the header content (e.g. the usage numbers)
/// changes so the fit stays tight.
///
/// `header_inner_width_phys` is the header's natural content width in physical
/// px, measured in the DOM; `None` on the restore path.
///
/// Width is anchored to the window's right edge — the widget shrinks from the
/// left and keeps its corner. The compact width is never saved: it's a
/// transient transform over the non-compact geometry captured on entry, which
/// the close-time save reconstructs (see `save_window_position_if_enabled`).
#[tauri::command]
pub fn set_compact_width(
    compact: bool,
    header_inner_width_phys: Option<f64>,
    app: AppHandle,
) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };
    // Same invariant as `auto_resize::apply`: never derive geometry from a
    // minimized window, which reports the OS's iconic rect instead of its own.
    // This is genuinely reachable rather than theoretical — the frontend's
    // width `$effect` keys on `usage`, so a usage poll re-fires it on its own
    // cadence for as long as the widget stays minimized (widget.jsonl recorded
    // exactly that during the incident: `cur_inner_w: 215`, the iconic client
    // width, with `new_x: 0` from the clamp). The width is re-fitted on the
    // restore edge along with the height, so nothing is lost by skipping.
    if crate::auto_resize::is_minimized(&window) {
        tracing::debug!(compact, reason = "minimized", "set_compact_width skipped");
        return Ok(());
    }
    let state = app.state::<CompactWidth>();
    let (Ok(pos), Ok(outer), Ok(inner)) =
        (window.outer_position(), window.outer_size(), window.inner_size())
    else {
        return Ok(());
    };
    // The invisible resize border on frameless Windows makes outer > inner; keep
    // width math in outer space for the right-edge anchor, but set the inner
    // (client) size — the unit `set_size` writes and the frontend measured.
    let frame_w = outer.width as i32 - inner.width as i32;
    let cur_outer_w = outer.width as i32;
    let cur_inner_w = inner.width as i32;
    let cur_inner_h = inner.height;
    let outer_h = outer.height as i32;
    let right_edge = pos.x + cur_outer_w;

    let mut guard = state.0.lock().unwrap();

    if compact {
        let Some(hdr) = header_inner_width_phys else {
            return Ok(());
        };
        // Relax the min-width floor first so the narrow set_size isn't clamped
        // back up. Idempotent — safe to re-assert on every re-measure.
        crate::auto_resize::set_compact_min_width(&window, true);
        // Capture the non-compact width once, on the transition into compact.
        if !guard.shrunk {
            guard.non_compact_width = Some(cur_outer_w);
            guard.shrunk = true;
        }
        let target_inner = (hdr.round() as i32).max(1);
        // Already fitted (a re-measure with unchanged header) — nothing to do.
        if (target_inner - cur_inner_w).abs() <= 1 {
            return Ok(());
        }
        let target_outer = target_inner + frame_w;
        let raw_x = right_edge - target_outer;
        let (new_x, new_y) =
            crate::auto_resize::clamp_to_work_area(&window, raw_x, pos.y, target_outer, outer_h);
        window
            .set_position(tauri::PhysicalPosition::new(new_x, new_y))
            .map_err(|e| e.to_string())?;
        window
            .set_size(tauri::PhysicalSize::new(target_inner as u32, cur_inner_h))
            .map_err(|e| e.to_string())?;
        tracing::debug!(target_inner, cur_inner_w, new_x, decision = "compact_width", "shrunk to header width");
    } else {
        // Restore path: no-op unless we actually shrank.
        if !guard.shrunk {
            return Ok(());
        }
        let ncw = guard.non_compact_width.unwrap_or(cur_outer_w);
        let target_outer = ncw;
        let target_inner = (ncw - frame_w).max(1);
        let raw_x = right_edge - target_outer;
        let (new_x, new_y) =
            crate::auto_resize::clamp_to_work_area(&window, raw_x, pos.y, target_outer, outer_h);
        window
            .set_position(tauri::PhysicalPosition::new(new_x, new_y))
            .map_err(|e| e.to_string())?;
        window
            .set_size(tauri::PhysicalSize::new(target_inner as u32, cur_inner_h))
            .map_err(|e| e.to_string())?;
        guard.shrunk = false;
        guard.non_compact_width = None;
        // Restore the floor after widening (a 300 floor under an already-wider
        // window can't clamp it).
        crate::auto_resize::set_compact_min_width(&window, false);
        tracing::debug!(restored_outer = ncw, new_x, decision = "compact_width", "restored non-compact width");
    }
    Ok(())
}

/// The history window's OS title bar: the user's custom name for the chat, or
/// the chat_id when unnamed.
fn history_title(app: &AppHandle, chat_id: &str) -> String {
    app.try_state::<CustomNamesStore>()
        .and_then(|names| names.get(chat_id))
        .unwrap_or_else(|| chat_id.to_string())
}

#[tauri::command]
pub fn open_history(id: String, app: AppHandle) -> Result<(), String> {
    if let Some(target) = app.try_state::<HistoryTarget>() {
        *target.0.lock().unwrap() = Some(id.clone());
    }
    // Opening a row's history *is* the act of looking at it — the app's only
    // per-session user action. Stamped at both ends (see `hide_history` /
    // `close_window`) so a read spanning a mid-read transcript flush still ends
    // attended rather than being re-raised by its own arriving text.
    let _ = crate::attention::observe(&app, &id, now_ms(), crate::attention::AttentionSource::HistoryOpened);
    // Remote sessions accumulate dialog from push deltas, which a dashboard
    // restart discards — catch up from the origin device now so the window
    // fills in once the fetch lands (it re-emits and the window re-renders).
    // No-op for local ids: no remote device prefix matches.
    crate::sync::fetch_remote_dialog(app.clone(), id.clone());
    if let Some(window) = app.get_webview_window("history") {
        let _ = window.set_title(&history_title(&app, &id));
        let _ = window.emit("history_target", &id);
        let snap = app.try_state::<crate::config::ConfigState>().map(|cfg| cfg.snapshot()).filter(|snap| snap.save_window_position);
        let saved = snap.as_ref().and_then(|s| s.history_window_position);
        let want_maximized = snap.as_ref().is_some_and(|s| s.history_window_maximized);
        // Closing the window only hides it — a maximized window stays maximized
        // while hidden. So on reopen it's usually already in the right state;
        // touching geometry only when it differs avoids flashing a normal-size
        // frame before re-maximizing (unmaximize → resize → maximize).
        let already_maximized = window.is_maximized().unwrap_or(false);
        match (saved, want_maximized) {
            (Some(pos), false) => {
                let _ = window.unmaximize();
                apply_window_position(&window, &pos);
            }
            (Some(pos), true) if !already_maximized => {
                // Set the unmaximized bounds first so they become the
                // restore-rect for a later un-maximize, then maximize.
                apply_window_position(&window, &pos);
                let _ = window.maximize();
            }
            (Some(_), true) => {} // already maximized — leave it, no flash
            (None, _) if !already_maximized => {
                // No saved bounds: open maximized on the dashboard's monitor.
                if let Some(monitor) = app.get_webview_window("main").and_then(|m| m.current_monitor().ok().flatten()) {
                    let _ = window.set_position(*monitor.position());
                }
                let _ = window.maximize();
            }
            (None, _) => {} // no saved bounds, already maximized
        }
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
        hide_main_for_history(&app);
    }
    Ok(())
}

/// Whether the dashboard is hidden because the history window opened, so
/// `history_closed` brings back only a dashboard this hid, never one the user
/// had hidden to the tray themselves. `toggle_main` clears it, and nothing else
/// does: a show or hide through `POST /api/window` or the tray's setup
/// instructions while the history window is open leaves it set, so closing that
/// window then runs `reveal` on a dashboard already showing, which only moves
/// focus to it.
static MAIN_HIDDEN_FOR_HISTORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Hide the dashboard behind an opening history window, where
/// `hide_dashboard_with_history` asks for it and the dashboard is showing.
fn hide_main_for_history(app: &AppHandle) {
    if !app.try_state::<crate::config::ConfigState>().is_some_and(|cfg| cfg.snapshot().hide_dashboard_with_history) {
        return;
    }
    let Some(main) = app.get_webview_window("main") else { return };
    // An unreadable visibility leaves the dashboard alone: this hide is one the
    // user did not ask for.
    if main_is_showing(&main).unwrap_or(false) && main.hide().is_ok() {
        MAIN_HIDDEN_FOR_HISTORY.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Bring back a dashboard `hide_main_for_history` hid, where
/// `show_dashboard_after_history` asks for it. Called from every path that
/// hides the history window: `close_window`, `hide_history` and the window's
/// own close button in `lib.rs`. The record is cleared either way, so a
/// dashboard left hidden here is the user's to bring back from the tray.
pub(crate) fn history_closed(app: &AppHandle) {
    if !MAIN_HIDDEN_FOR_HISTORY.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if !app.try_state::<crate::config::ConfigState>().is_some_and(|cfg| cfg.snapshot().show_dashboard_after_history) {
        return;
    }
    if let Some(main) = app.get_webview_window("main") {
        if let Err(e) = reveal(&main) {
            tracing::warn!(error = %e, "history_closed: reveal failed");
        }
    }
}

pub struct HistoryTarget(pub std::sync::Mutex<Option<String>>);

#[tauri::command]
pub fn get_history_target(state: State<HistoryTarget>) -> Option<String> {
    state.0.lock().unwrap().clone()
}

#[tauri::command]
pub fn get_window_label(window: WebviewWindow) -> String {
    window.label().to_string()
}

#[tauri::command]
pub fn close_window(window: WebviewWindow) -> Result<(), String> {
    use tauri::Emitter;
    window.hide().map_err(|e| e.to_string())?;
    if window.label() == "history" {
        let _ = window.emit("history_hidden", ());
        mark_history_target_read(window.app_handle());
        history_closed(window.app_handle());
    }
    Ok(())
}

#[tauri::command]
pub fn hide_history(app: AppHandle) -> Result<(), String> {
    use tauri::Emitter;
    if let Some(window) = app.get_webview_window("history") {
        window.hide().map_err(|e| e.to_string())?;
        let _ = window.emit("history_hidden", ());
    }
    mark_history_target_read(&app);
    history_closed(&app);
    Ok(())
}

/// Close half of the read dwell: stamp attention on whichever row the history
/// window was showing. `HistoryTarget` is a single slot written only by
/// `open_history` and never cleared, which is exactly right here — read at the
/// moment a close happens, it is by construction the row that was open.
fn mark_history_target_read(app: &AppHandle) {
    let Some(id) = app.try_state::<HistoryTarget>().and_then(|t| t.0.lock().unwrap().clone()) else {
        return;
    };
    let _ = crate::attention::observe(app, &id, now_ms(), crate::attention::AttentionSource::HistoryClosed);
}

#[tauri::command]
pub fn set_history_font_size(size: crate::config::HistoryFontSize, app: AppHandle) {
    if let Some(state) = app.try_state::<crate::config::ConfigState>() {
        state.with_mut(|c| c.history_font_size = size);
        let _ = state.save_to_disk();
    }
    crate::tray::sync_history_font_checks(&app, size);
    emit_config_updated(&app);
}

/// Set or clear a user display name for a chat_id. Empty/whitespace clears
/// it (reverts to the chat_id). Keyed by chat_id so it persists across
/// sessions for the same project.
#[tauri::command]
pub fn set_chat_name(chat_id: String, name: String, app: AppHandle) {
    if let Some(names) = app.try_state::<CustomNamesStore>() {
        names.set(&chat_id, &name);
    }
    let history_targets_chat = app
        .try_state::<HistoryTarget>()
        .is_some_and(|target| target.0.lock().unwrap().as_deref() == Some(chat_id.as_str()));
    if history_targets_chat {
        if let Some(window) = app.get_webview_window("history") {
            let _ = window.set_title(&history_title(&app, &chat_id));
        }
    }
    emit_sessions_updated(&app);
}

/// One lock per row id, taken by every writer that sets up or tears down a
/// row's per-session state as a unit: the hook handler for each event, the
/// session-clean route, the liveness reaper around each row it judges, the
/// startup restore and a project rename.
///
/// A row's state is spread over several stores (`AppState`, `membership::Members`,
/// the watcher, `NonceStore`, `ChatIdRegistry`), each with its own lock, so no
/// single lock orders a teardown against a setup. `/clear` is where that bites:
/// Claude Code fires `SessionEnd` and `SessionStart` as async hooks, two
/// processes racing to this server, and the `SessionEnd` teardown runs a 12MB
/// `prompt_history.json` write. A `SessionStart` landing in that write would
/// recreate the row halfway through its removal. Holding this lock for the whole
/// of each handler makes each event's effects land as a unit. It does not order
/// the two events: `membership` does, by keeping the member through the gap and
/// recognising whichever of the two arrives second.
///
/// It is also what keeps a reap from removing a member that joined after the
/// reaper's last read, since `Members::drop_dead` runs under it.
///
/// A blocking mutex, taken off the async runtime: the hook handler runs on the
/// blocking pool so that waiting here cannot become a point where a dropped
/// request cancels it. Never taken on the main thread or inside
/// `emit_sessions_updated`, which blocks on the main thread; never held across
/// two ids except by a project rename, which takes its set in sorted order.
/// Entries are not pruned — there is one per project ever tracked in this
/// process.
#[derive(Default)]
pub struct RowLocks {
    map: std::sync::Mutex<HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>,
}

impl RowLocks {
    pub fn row(&self, id: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
        self.map.lock().unwrap().entry(id.to_string()).or_default().clone()
    }

    /// The guard tolerates poisoning: the lock guards no data, so a handler
    /// that panicked leaves nothing inconsistent behind it, and refusing every
    /// later event for that row would be the worse failure.
    pub fn hold(row: &std::sync::Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
        row.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Remove a local session row exactly as a `SessionEnd` would — append a
/// history separator, persist the final dialog, drop the in-memory row, stop its
/// transcript watcher, and emit. Shared by every removal path (the `SessionEnd`
/// arm, the `/clear` start that overtook its end, [`apply_departure`] and a
/// project rename) so they can't drift apart. Returns whether a row was removed.
///
/// `kind` tags the separator this appends, and the callers disagree about it on
/// purpose: only a `/clear` wiped the context, so only its `SessionEnd`, or the
/// `SessionStart` that overtook it, passes [`BoundaryKind::Clear`]. A reaped session and an
/// ordinary exit pass [`BoundaryKind::Ended`] — their transcripts are still on
/// disk, and `--continue` brings the conversation back, so the row that returns
/// must not claim there is nothing to come back to.
///
/// `membership` is [`Membership::Keep`] only for a `/clear`, whose process is
/// about to start again and has to be recognised as the same member when it
/// does. Forgetting happens whether or not a row was present, since inside a
/// `/clear` gap the members outlive the row.
pub fn remove_session(app: &AppHandle, id: &str, kind: BoundaryKind, now: i64, membership: Membership) -> bool {
    if membership == Membership::Forget {
        if let Some(members) = app.try_state::<Members>() {
            members.forget_row(id);
        }
    }
    let Some(state) = app.try_state::<AppState>() else {
        return false;
    };
    let Some(removed) = state.take_session(id, kind, now) else {
        return false;
    };
    // Persist the final dialog (now ending in a separator) so the next
    // SessionStart for this cwd restores history that already ends at the
    // boundary — the same continuity `/clear` relies on.
    if let Some(h) = app.try_state::<PromptHistoryStore>() {
        h.save_session(&removed);
        h.save_to_disk();
    }
    if let Some(reg) = app.try_state::<WatcherRegistry>() {
        reg.stop(id);
    }
    // A `/clear` in a controlled session is how its controller finishes with
    // it, and a row whose last session left has nothing left to control. Ended
    // only where a row was removed: a mark set for a session still starting
    // has no row yet.
    if let Some(mark) = app.try_state::<crate::session_control::ControlMarks>().and_then(|m| m.end(id)) {
        crate::session_control::log_ended(id, &mark, "row_removed");
    }
    emit_sessions_updated(app);
    true
}

/// Save one live row to prompt history and write the file, releasing the
/// sessions lock before the disk write so every other reader of `AppState` is
/// not held behind it.
pub fn persist_row(app: &AppHandle, state: &AppState, id: &str) {
    let Some(h) = app.try_state::<PromptHistoryStore>() else { return };
    if let Some(s) = state.sessions.lock().unwrap().iter().find(|s| s.id == id) {
        h.save_session(s);
    }
    h.save_to_disk();
}

/// How a member left its row, for [`apply_departure`].
pub enum LeaveVia<'a> {
    /// Its `SessionEnd`, tagging the separator a last-member removal appends.
    /// `member` is false for an end on a row with no known members, which is
    /// taken at its word as the last one leaving and logged as such, there
    /// being no member to record leaving.
    SessionEnd { kind: BoundaryKind, member: bool },
    /// The reaper read these pids dead on consecutive ticks. `remove_row` is
    /// `reap_exited_sessions`, which gates only removing a row whose last member
    /// died: the dead members are dropped either way, so the next event founds a
    /// main rather than finding a dead one in charge.
    Reaped { pids: &'a [u32], remove_row: bool },
}

/// Act on members leaving a row. Shared by the `SessionEnd` arm and the reaper,
/// so a session that announced its exit and one that did not are handled alike.
///
/// The last member gone removes the row. Otherwise the row hands over
/// ([`AppState::hand_over`]) when the session whose state it shows leaves (the
/// main, or the last writer while there is no main, see [`Left::hands_over`]):
/// what it showed was the departed session's, so it settles `Done` behind an
/// `Ended` separator. A main change moves the watcher to the new main's
/// transcript or stops it, and unconfirms the canary, since the new main has not
/// been seen to emit the marker. Anyone else leaving changes nothing the row
/// shows.
pub fn apply_departure(app: &AppHandle, id: &str, left: &Left, via: LeaveVia, now: i64) {
    let (via_slug, pids) = match &via {
        LeaveVia::SessionEnd { .. } => ("session_end", None),
        LeaveVia::Reaped { pids, .. } => ("reaped", Some(*pids)),
    };
    // `prior_status` is present exactly where a hand-over settled the row, which
    // is what the `investigate` skill reads as the row turning DONE.
    let log_leave = |prior_status: Option<crate::state::Status>| tracing::debug!(chat_id = %id, decision = "member_leave", via = via_slug, pids = ?pids, was_main = left.was_main, drove_last = left.drove_last, remaining = left.remaining, prior_status = prior_status.map(|s| format!("{s:?}")).as_deref(), "a session left its row");
    let Some(state) = app.try_state::<AppState>() else { return };
    if left.remaining == 0 {
        let member = !matches!(via, LeaveVia::SessionEnd { member: false, .. });
        if member {
            log_leave(None);
        }
        crate::session_leftovers::on_session_end(app, id);
        match via {
            LeaveVia::SessionEnd { kind, .. } => {
                let reason = if member { "session ended; row removed" } else { "session ended; the row has no known members, so the end signal is taken at its word" };
                tracing::debug!(chat_id = %id, decision = "session_clear", reason, "event -> clear");
                remove_session(app, id, kind, now, Membership::Forget);
            }
            LeaveVia::Reaped { pids, remove_row: true } => {
                let prior_status = state.sessions.lock().unwrap().iter().find(|s| s.id == id).map(|s| s.status);
                // `Ended`, never `Clear`: a reaped session exited without
                // announcing itself, so its transcript is intact on disk and the
                // `--continue` that brings it back brings the whole conversation.
                if remove_session(app, id, BoundaryKind::Ended, now, Membership::Forget) {
                    tracing::debug!(
                        chat_id = %id,
                        decision = "reap_exited",
                        pids = ?pids,
                        prior_status = ?prior_status,
                        reason = "the row's last Claude process exited without a SessionEnd (exit / Ctrl-D / terminal close); row removed",
                        "decision"
                    );
                }
            }
            LeaveVia::Reaped { remove_row: false, .. } => {}
        }
        return;
    }
    let handed = if left.hands_over() { state.hand_over(id, now) } else { None };
    log_leave(handed.as_ref().map(|h| h.prior));
    if let Some(o) = handed.as_ref().and_then(|h| h.prompts.as_ref()) {
        crate::subagent_gate::log_prompt_settled(id, o, crate::subagent_gate::SettledVia::HandedOver, None, now);
    }
    if let Some(change) = &left.main_change {
        crate::membership::log_main_change(id, change);
        if let Some(ns) = app.try_state::<crate::nonce_store::NonceStore>() {
            ns.unconfirm(id);
        }
        follow_main(app, id);
    }
    if handed.is_some() {
        persist_row(app, &state, id);
        emit_sessions_updated(app);
    }
}

/// Point the row's transcript watcher at its main's transcript, grafting
/// nothing, or stop it where the main has reported none (or there is no main):
/// a watcher left on another session's transcript would write that session's
/// replies into the row.
pub fn follow_main(app: &AppHandle, id: &str) {
    let Some(reg) = app.try_state::<WatcherRegistry>() else { return };
    match app.try_state::<Members>().and_then(|m| m.main_transcript(id)) {
        Some(path) => reg.start(app.clone(), id.to_string(), path, crate::log_watcher::Graft::Never),
        None => reg.stop(id),
    }
}

pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// This machine's own rows, without the ones synced from a peer: what every
/// terminal-facing reader is handed, since a remote row has no console here.
pub(crate) fn local_rows(sessions: &[AgentSession]) -> Vec<AgentSession> {
    sessions.iter().filter(|s| s.origin.is_none()).cloned().collect()
}

pub fn emit_sessions_updated(app: &AppHandle) {
    // The ticket rides with the snapshot to both publishers that order
    // themselves against other emits — `terminal_title::sync` for tab titles and
    // `publish_sessions` for the frontend; see `AppState::snapshot_versioned`.
    // Nothing here serializes the emits themselves: a lock held across this body
    // would cover `tray_badge::refresh` and `lid_awake::sync`, both of which
    // block on the Tauri main thread, while the main thread reaches this same
    // function through `set_chat_name`, `attention::observe` and the tray menu
    // — which is a mutual wait that freezes the app, measured and rejected on
    // 2026-09-18.
    let (seq, sessions) = display_snapshot_versioned(app);
    // Every state transition flows through this emit, so it doubles as the
    // single trigger for terminal tab-title reconciliation — the tab tracks
    // exactly what the row shows (watcher promotions, renames, removals)
    // without a second state machine. Titles are a local-machine concern:
    // hand over only the local subset so remote rows can't even reach the
    // pid bookkeeping.
    let local = local_rows(&sessions);
    crate::terminal_title::sync(app, &local, seq);
    crate::terminal_title::request_labels(app, &sessions, seq);
    // Same chokepoint drives the lid-closed sleep veto: it must be armed while
    // an agent is busy *before* the lid shuts, since a lid close sleeps the Mac
    // instantly and leaves no window to react in. Local rows only — a remote
    // row's work is another machine's problem, and its device holds its own veto.
    crate::lid_awake::sync(app, &local);
    // ...and the lid-open half: an unprivileged power assertion that stops the
    // idle timer sleeping the Mac out from under a running turn. Local rows
    // only, for the same reason — a peer's work is its own machine's to protect.
    crate::idle_awake::sync(app, &local);
    // Per-session context usage feeds the tray's context-alert border, so this
    // emit chokepoint also keeps the tray icon in step as token counts change.
    crate::tray_badge::refresh(app);
    publish_sessions(app, seq, sessions);
    // ...and it doubles again as the sync-push trigger: the pusher debounces
    // pokes and ships *local* sessions to peers. Remote-driven changes must go
    // through `emit_sessions_updated_remote` instead — the *content* of a
    // received push can't echo (remote sessions are never re-broadcast), but
    // the poke itself would: receive → poke → push our locals back → the peer
    // receives and pokes its own pusher, ping-ponging full snapshots at the
    // debounce period forever.
    crate::sync::poke(app);
}

/// UI-only refresh for remote-driven changes (received sync push, remote TTL
/// reap, dialog catch-up). Skips the `SyncDirty` poke — those paths mutate
/// only `AppState::remote`, which the pusher never ships, and poking it back
/// would ping-pong pushes between two devices (see `emit_sessions_updated`).
/// Also skips terminal-title reconciliation: remote rows never own a local
/// console, and the local subset is untouched by definition. The context lines
/// are refreshed, since a `⇄` tab shows a synced row's task.
pub fn emit_sessions_updated_remote(app: &AppHandle) {
    let (seq, sessions) = display_snapshot_versioned(app);
    crate::terminal_title::request_labels(app, &sessions, seq);
    publish_sessions(app, seq, sessions);
}

/// Send the frontend a `sessions_updated` payload. The one place that event is
/// emitted, so every emit carries the ticket `onSessionsUpdated` orders on.
fn publish_sessions(app: &AppHandle, seq: u64, mut sessions: Vec<AgentSession>) {
    for_frontend(&mut sessions);
    let _ = app.emit("sessions_updated", SessionsUpdate { seq, sessions });
}

/// The `sessions_updated` payload. Two emits can be in flight at once and the
/// one holding the older snapshot can publish last, so each carries the
/// `AppState::snapshot_versioned` ticket and `onSessionsUpdated` in
/// `src/lib/api.ts` drops a payload older than one it has already shown — the
/// same ordering `terminal_title::sync` applies to tab titles.
#[derive(serde::Serialize, Clone)]
struct SessionsUpdate {
    seq: u64,
    sessions: Vec<AgentSession>,
}

pub fn emit_config_updated(app: &AppHandle) {
    if let Some(state) = app.try_state::<ConfigState>() {
        let _ = app.emit("config_updated", state.snapshot());
    }
}

pub fn emit_usage_limits_updated(app: &AppHandle) {
    if let Some(state) = app.try_state::<UsageLimitsState>() {
        let _ = app.emit("usage_limits_updated", state.view());
    }
    // Before the repaint, so a badge moved off the 5h bucket is drawn moved.
    crate::tray::follow_five_hour_limit(app);
    // Keep the tray badge/tooltip in step with every usage update.
    crate::tray_badge::refresh(app);
}

#[tauri::command]
pub async fn test_telegram_notification(app: AppHandle) -> Result<(), String> {
    use crate::notifications::Notifier;

    let cfg = app
        .try_state::<ConfigState>()
        .ok_or_else(|| "config state not initialized".to_string())?
        .snapshot();
    let tg_cfg = cfg
        .notifications
        .as_ref()
        .and_then(|n| n.telegram.as_ref())
        .ok_or_else(|| "no telegram config".to_string())?;

    let notifier = std::sync::Arc::new(TelegramNotifier::new());
    notifier.sync_config(Some(tg_cfg), &cfg.sync.device_name);
    if !notifier.is_enabled() {
        return Err("telegram bot_token and chat_id are required".to_string());
    }

    let handle = notifier
        .send_raw("[dashboard] test — will self-delete in 5s")
        .await
        .map_err(|e| format!("telegram send failed: {e}"))?;

    let notifier_clone = notifier.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        if let Err(e) = notifier_clone.dismiss(&handle).await {
            tracing::warn!(?e, handle, "test notification self-delete failed");
        }
    });

    Ok(())
}

/// Bring the main window to the front for a `POST /api/window` request.
///
/// Separate from `toggle_main`, which is the user's own show/hide and must stay
/// a toggle: a request arriving while the window is already up must not hide it.
/// Reuses `reveal` so the un-minimize handling stays in one place.
pub fn reveal_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        // Best-effort: a window that refuses to come forward is not a reason to
        // fail the request.
        let _ = reveal(&window);
    }
}

/// One row's dialog for the history window: the live row's, local or synced,
/// else what `prompt_history.json` holds, so a conversation stays readable after
/// its row is gone. A live dialog wins because it is ahead of the stored one:
/// the watcher upserts the reply into the row before it is written out.
#[tauri::command]
pub fn get_dialog(id: String, app: AppHandle) -> HistoryDialog {
    let live = app.try_state::<AppState>().and_then(|state| state.dialog_of(&id));
    let stored = live.or_else(|| app.try_state::<PromptHistoryStore>().and_then(|store| store.get(&id)).map(|s| s.dialog)).unwrap_or_default();
    let dialog = crate::state::without_queued_echoes(stored);
    let messages = crate::state::dialog_messages(&dialog);
    HistoryDialog { dialog, messages }
}

/// A row's dialog for the history window, with the prompts another agent wrote
/// read out of their envelopes, so the envelope grammar has no TypeScript copy.
#[derive(serde::Serialize)]
pub struct HistoryDialog {
    dialog: Vec<crate::state::DialogEntry>,
    messages: Vec<crate::state::DialogMessage>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DialogEntry, DialogRole, Status};

    #[test]
    fn row_lock_serializes_one_row_and_not_others() {
        let locks = RowLocks::default();
        let a = locks.row("a");
        let held = RowLocks::hold(&a);
        assert!(locks.row("a").try_lock().is_err(), "a second writer for the same row waits");
        assert!(locks.row("b").try_lock().is_ok(), "a different row does not");
        drop(held);
        assert!(locks.row("a").try_lock().is_ok());
    }

    #[test]
    fn row_lock_survives_a_panicking_holder() {
        let locks = std::sync::Arc::new(RowLocks::default());
        let l = locks.clone();
        let _ = std::thread::spawn(move || {
            let row = l.row("a");
            let _g = RowLocks::hold(&row);
            panic!("handler panicked");
        })
        .join();
        let row = locks.row("a");
        let _g = RowLocks::hold(&row); // would panic on a poisoned unwrap
    }

    /// `name_counts` keyed by the row id, which is what the caller then reads
    /// through each row's label — the shape the assertions care about.
    fn shared(rows: &[AgentSession], per_row: &[(&str, usize)]) -> Vec<usize> {
        let per_row: HashMap<String, usize> = per_row.iter().map(|(id, n)| ((*id).to_string(), *n)).collect();
        let counts = name_counts(rows, &per_row);
        rows.iter().map(|s| counts.get(s.display_label()).copied().unwrap_or(0)).collect()
    }

    fn named_row(id: &str, display_name: Option<&str>) -> AgentSession {
        let mut s = row(id, Status::Done, 0, None);
        s.display_name = display_name.map(str::to_string);
        s
    }

    #[test]
    fn a_row_of_its_own_answers_to_its_name_once() {
        assert_eq!(shared(&[named_row("dash", None)], &[("dash", 1)]), vec![1]);
    }

    #[test]
    fn two_sessions_under_one_row_are_two_tabs_with_one_caption() {
        // A `--fork-session --resume` migration, or two projects whose directory
        // basenames match with `projects_root` unset.
        assert_eq!(shared(&[named_row("web", None)], &[("web", 2)]), vec![2]);
    }

    #[test]
    fn two_rows_renamed_alike_both_report_the_collision() {
        // The harm lands on whichever row is resolved second, so neither may be
        // left looking clean.
        let rows = [named_row("one", Some("web")), named_row("two", Some("web"))];
        assert_eq!(shared(&rows, &[("one", 1), ("two", 1)]), vec![2, 2]);
    }

    #[test]
    fn a_row_the_registry_knows_nothing_about_still_counts_itself() {
        // The floor, and the reason for it: `attention::resolve_row` refuses these
        // two rows whether or not a live session sits behind either, so a count
        // that summed bare session numbers would read `1` — silent — on exactly
        // the rows whose sensor had already given up.
        let rows = [named_row("one", Some("web")), named_row("two", Some("web"))];
        assert_eq!(shared(&rows, &[("one", 1)]), vec![2, 2], "the second row has no registry session");
        assert_eq!(shared(&rows, &[]), vec![2, 2], "and neither does the first");
    }

    #[test]
    fn distinct_names_never_report_sharing() {
        let rows = [named_row("dash", None), named_row("printlab", None), named_row("assistant", Some("bga-assistant"))];
        assert_eq!(shared(&rows, &[("dash", 1), ("printlab", 1), ("assistant", 1)]), vec![1, 1, 1]);
    }

    #[test]
    fn a_remote_row_neither_counts_nor_is_counted() {
        // Attention and tab captions are about this machine; a peer's row shares
        // nothing with a local one even when the names match.
        let mut remote = named_row("web", None);
        remote.origin = Some("chrome".into());
        remote.id = "chrome/web".into();
        let rows = [named_row("web", None), remote];
        assert_eq!(shared(&rows, &[("web", 1)])[0], 1);
    }

    use crate::state::test_row as row;

    fn sorted(rows: &[AgentSession], order: SessionSort, group_by_host: bool) -> Vec<String> {
        let mut rows = rows.to_vec();
        sort_rows(&mut rows, order, group_by_host);
        rows.into_iter().map(|s| s.id).collect()
    }

    fn remote(device: &str, id: &str, state_entered_at: i64) -> AgentSession {
        let mut s = row(&format!("{device}/{id}"), Status::Done, state_entered_at, None);
        s.origin = Some(device.into());
        s
    }

    #[test]
    fn recent_update_puts_the_newest_status_change_first_across_machines() {
        let rows = [row("old", Status::Done, 1_000, None), remote("AIR", "mid", 2_000), row("new", Status::Working, 3_000, None)];
        assert_eq!(sorted(&rows, SessionSort::RecentUpdate, false), ["new", "AIR/mid", "old"]);
    }

    #[test]
    fn name_sorts_by_the_shown_name_ignoring_case_and_the_device_prefix() {
        let mut renamed = row("zzz", Status::Done, 0, None);
        renamed.display_name = Some("Alpha".into());
        let rows = [row("charlie", Status::Done, 0, None), remote("AIR", "bravo", 0), renamed];
        assert_eq!(sorted(&rows, SessionSort::Name, false), ["zzz", "AIR/bravo", "charlie"]);
    }

    #[test]
    fn grouping_by_host_puts_local_rows_first_and_devices_in_name_order() {
        let rows = [remote("chrome", "a", 9_000), row("local-old", Status::Done, 1_000, None), remote("AIR", "b", 5_000), row("local-new", Status::Done, 2_000, None), remote("AIR", "c", 6_000)];
        assert_eq!(sorted(&rows, SessionSort::RecentUpdate, true), ["local-new", "local-old", "AIR/c", "AIR/b", "chrome/a"]);
        assert_eq!(sorted(&rows, SessionSort::Name, true), ["local-new", "local-old", "AIR/b", "AIR/c", "chrome/a"]);
    }

    fn worker(id: &str, parent: &str, status: Status) -> AgentSession {
        let mut s = row(id, status, 0, None);
        s.worker_of = Some(parent.into());
        s
    }

    #[test]
    fn workers_are_drawn_under_their_parent_in_their_own_order() {
        let rows = vec![worker("web-b", "web", Status::Working), row("api", Status::Done, 0, None), worker("web-a", "web", Status::Done), row("web", Status::Done, 0, None)];
        let out = stamp_workers(rows);
        let ids: Vec<&str> = out.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["api", "web", "web-b", "web-a"]);
        assert_eq!(out.iter().map(|s| s.nested).collect::<Vec<_>>(), [false, false, true, true]);
        assert_eq!(out[1].workers_waiting, None, "no worker is blocked or errored");
        assert_eq!(out[2].status, Status::Working, "a worker keeps its own status");
    }

    #[test]
    fn a_worker_whose_parent_is_absent_is_an_ordinary_row() {
        let out = stamp_workers(vec![worker("web-fix", "web", Status::Blocked), row("api", Status::Done, 0, None)]);
        assert_eq!(out.iter().map(|s| (s.id.as_str(), s.nested)).collect::<Vec<_>>(), [("web-fix", false), ("api", false)]);
        assert_eq!(out[1].workers_waiting, None);
    }

    #[test]
    fn the_parent_rolls_up_its_most_urgent_workers() {
        let rows = vec![row("web", Status::Working, 0, None), worker("a", "web", Status::Error), worker("b", "web", Status::Blocked), worker("c", "web", Status::Blocked)];
        let out = stamp_workers(rows);
        assert_eq!(out[0].workers_waiting, Some(crate::state::WorkerAlert { status: Status::Blocked, count: 2 }));
        assert_eq!(out[0].status, Status::Working, "the parent's own status is its own");
        let out = stamp_workers(vec![row("web", Status::Done, 0, None), worker("a", "web", Status::Error)]);
        assert_eq!(out[0].workers_waiting, Some(crate::state::WorkerAlert { status: Status::Error, count: 1 }));
    }

    #[test]
    fn a_controlled_worker_is_left_out_of_the_roll_up() {
        let mut w = worker("a", "web", Status::Blocked);
        w.controlled = true;
        let out = stamp_workers(vec![row("web", Status::Done, 0, None), w]);
        assert_eq!(out[0].workers_waiting, None);
    }

    #[test]
    fn a_synced_worker_nests_under_its_own_devices_parent() {
        let mut parent = remote("AIR", "web", 0);
        parent.worker_of = None;
        let mut w = remote("AIR", "web-fix", 0);
        w.worker_of = Some("AIR/web".into());
        let out = stamp_workers(vec![w, row("web", Status::Done, 0, None), parent]);
        assert_eq!(out.iter().map(|s| (s.id.as_str(), s.nested)).collect::<Vec<_>>(), [("web", false), ("AIR/web", false), ("AIR/web-fix", true)]);
    }

    #[test]
    fn rows_the_order_cannot_tell_apart_go_local_first_then_by_device_name() {
        let rows = [remote("chrome", "web", 1_000), remote("AIR", "web", 1_000), row("web", Status::Done, 1_000, None)];
        assert_eq!(sorted(&rows, SessionSort::Name, false), ["web", "AIR/web", "chrome/web"]);
        let rows = [remote("chrome", "a", 1_000), remote("AIR", "b", 1_000), row("c", Status::Done, 1_000, None)];
        assert_eq!(sorted(&rows, SessionSort::RecentUpdate, false), ["c", "AIR/b", "chrome/a"]);
    }

    #[test]
    fn equal_rows_keep_one_order_between_emits() {
        let rows = [row("b", Status::Done, 1_000, None), row("a", Status::Done, 1_000, None)];
        assert_eq!(sorted(&rows, SessionSort::RecentUpdate, false), ["a", "b"]);
    }

    #[test]
    fn a_finished_row_reads_unread_until_it_is_read() {
        // Read-ness is a flag now, not a status. DONE covers both halves, so the
        // row's `status` must not move when the user looks at it.
        let mut rows = vec![row("a", Status::Done, 1_000, None)];
        stamp_read(&mut rows);
        assert_eq!((rows[0].status, rows[0].read), (Status::Done, false), "unread");

        let mut rows = vec![row("a", Status::Done, 1_000, Some(2_000))];
        stamp_read(&mut rows);
        assert_eq!((rows[0].status, rows[0].read), (Status::Done, true), "read, and still DONE");
    }

    #[test]
    fn reading_a_row_never_makes_it_clean() {
        // The trap this whole redefinition exists to avoid. `Idle` asserts there
        // is nothing to come back to; glancing at a finished row establishes
        // nothing of the sort, and the old code wrote exactly that.
        let mut rows = vec![row("a", Status::Done, 1_000, Some(2_000))];
        stamp_read(&mut rows);
        assert_ne!(rows[0].status, Status::Idle, "a read row is read, not wrapped up");
    }

    #[test]
    fn reading_a_row_does_not_restart_its_timer() {
        // `state_entered_at` is untouched, so the row keeps counting from when the
        // agent finished rather than from when it was read.
        let mut rows = vec![row("a", Status::Done, 1_000, Some(9_000))];
        stamp_read(&mut rows);
        assert_eq!(rows[0].state_entered_at, 1_000);
    }

    #[test]
    fn a_late_assistant_flush_undoes_the_read_with_no_extra_machinery() {
        // `Stop` can settle the row Done *before* Claude Code writes the final
        // reply. A read landing in that gap must not swallow the answer — and doesn't,
        // because the stamp is derived from `content_at` at every emit rather than
        // written into `AppState`.
        let mut r = row("a", Status::Done, 1_000, Some(2_000));
        r.dialog.push(DialogEntry { role: DialogRole::Assistant, text: "the answer".into(), timestamp: 3_000, status: Status::Done, task_start: false, boundary: None });
        let mut rows = vec![r];
        stamp_read(&mut rows);
        assert!(!rows[0].read, "the reply arrived after the read");
    }

    #[test]
    fn no_status_but_finished_is_stamped_read() {
        // "Looked at" carries no meaning for a row that isn't asking, so
        // stamping one would be inventing a verdict.
        let mut rows = vec![row("b", Status::Blocked, 1_000, Some(2_000)), row("c", Status::Working, 1_000, Some(2_000))];
        stamp_read(&mut rows);
        assert!(!rows[0].read);
        assert!(!rows[1].read);
    }

    #[test]
    fn a_synced_rows_verdict_is_either_machines_observation() {
        // Neither machine can see the other's keyboard: the origin watches its
        // own terminal, while a tab *here* can render that same agent over SSH
        // or tmux. So the two are OR-ed, and the fixture pins all four corners —
        // including the one that would pass if the OR were dropped either way.
        let synced = |id: &str, pushed: bool, observed_here: Option<i64>| {
            let mut s = row(id, Status::Done, 1_000, observed_here);
            s.origin = Some("chrome".into());
            s.read = pushed;
            s
        };
        let mut rows = vec![
            synced("neither", false, None),
            synced("there", true, None),
            synced("here", false, Some(2_000)),
            synced("both", true, Some(2_000)),
        ];
        stamp_read(&mut rows);
        assert!(!rows[0].read, "nobody has looked at it");
        assert!(rows[1].read, "read on the machine that runs it, with no local observation at all");
        assert!(rows[2].read, "read here, through a tab rendering it, with the origin still saying no");
        assert!(rows[3].read);
    }

    #[test]
    fn a_synced_rows_pushed_verdict_is_never_recomputed_here() {
        // The asymmetry in `stamp_read`'s two arms. Re-deriving the origin's
        // half would compare its stamp against a `content_at` built from this
        // device's lagging dialog copy, which can call unread work read. So a
        // pushed `true` stands even where this machine's own `content_at` has
        // moved past everything it knows about.
        let mut s = row("a", Status::Done, 1_000, None);
        s.origin = Some("chrome".into());
        s.read = true;
        s.dialog.push(DialogEntry { role: DialogRole::Assistant, text: "a reply we have pulled".into(), timestamp: 9_000, status: Status::Done, task_start: false, boundary: None });
        let mut rows = vec![s];
        stamp_read(&mut rows);
        assert!(rows[0].read, "the origin decided this, and it saw its own full dialog");
    }

    #[test]
    fn the_feature_switch_governs_a_synced_verdict_too() {
        // The arm that only a remote row needs. A local row is `false` in
        // `AppState` and would read unread by simply not being stamped, so a
        // fixture of local rows alone would pass with `forget_read` deleted.
        let mut remote = row("a", Status::Done, 1_000, None);
        remote.origin = Some("chrome".into());
        remote.read = true;
        let local = row("b", Status::Done, 1_000, Some(2_000));

        let mut on = vec![remote.clone(), local.clone()];
        stamp_read(&mut on);
        assert_eq!((on[0].read, on[1].read), (true, true), "with the feature on, both halves read");

        let mut off = vec![remote, local];
        forget_read(&mut off);
        assert_eq!((off[0].read, off[1].read), (false, false), "with it off, every finished row looks the same");
    }

    #[test]
    fn the_read_flag_never_reaches_the_roster() {
        // `resolved_snapshot` is what `/api/agents` serves, and it carries no
        // verdict: only the display path stamps a local row. The sync push does
        // carry one, but it reads `attention()` for itself rather than this flag
        // (`sync`'s `the_senders_own_verdict_rides_the_push_and_the_raw_row_does_not`),
        // so a raw row still leaves here saying nothing about this keyboard.
        let mut rows = vec![row("a", Status::Done, 1_000, Some(2_000))];
        assert!(!rows[0].read, "raw AppState carries no verdict");
        stamp_read(&mut rows);
        assert!(rows[0].read, "and the display path is what supplies one");
    }

}
