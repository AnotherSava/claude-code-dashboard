export type Status = 'idle' | 'working' | 'waiting' | 'blocked' | 'done' | 'error'

export type DialogRole = 'user' | 'assistant' | 'separator'

export interface DialogEntry {
  role: DialogRole
  text: string
  timestamp: number
  status: Status
  // True when this user prompt started a fresh task — stamped by the Rust
  // state machine (the same decision that drives the sticky label). The
  // history highlight and row tooltip read it directly. Always false for
  // assistant/separator entries and for entries persisted before the field
  // existed.
  task_start: boolean
}

export interface AgentSession {
  id: string
  status: Status
  source: string
  model: string | null
  input_tokens: number | null
  updated: number
  state_entered_at: number
  working_accumulated_ms: number
  display_name?: string | null
  // Device name of the peer dashboard this session was synced from; null for
  // sessions on this machine. Remote ids are namespaced "{origin}/{raw_id}".
  origin?: string | null
  // Instruction-adherence canary flag: true when the last final-message-bearing
  // Stop was missing this session's rotating marker (see the Rust
  // `Config::instruction_canary_enabled`). Orthogonal to `status` — rendered as a
  // ⚠ badge alongside the state pill. Absent for rows from older backends.
  instruction_drift?: boolean
  // Instruction-adherence canary status, coloring the agent name: 'alive' = set up
  // and confirmed adhering (green), 'dead' = set up but drifted (red), 'missed' = a
  // finished turn lacked the marker before it was ever observed, so the instruction
  // may not have arrived (amber), 'awaiting' = set up with no turn finished yet and
  // 'off' = not set up (both default). Absent for rows from older backends.
  canary?: 'off' | 'awaiting' | 'missed' | 'alive' | 'dead'
  // How many live sessions on this machine answer to this row's name. 1 is the
  // ordinary case; above 1 means several terminal tabs carry the same caption, so
  // the dashboard cannot tell them apart and this row may be merging more than one
  // conversation. null/absent means not established — a remote row, an unreadable
  // session registry, or an older backend — and must not be read as "unique".
  name_shared_by?: number | null
  // When this session's terminal tab was found to have stopped showing its
  // status, null while it is keeping up — a tab given a custom name in Windows
  // Terminal ignores the title we write from then on, and a leftover tab of an
  // ended session keeps the last one. Orthogonal to `status`: the row is right and
  // the tab is not. The instant is here rather than a bool because the Telegram
  // alert waits it out; the badge only cares that it is set. Windows only.
  terminal_stale_at?: number | null
  // Whether another agent (the shepherd) is running this session and reading its
  // results. The pill reads HERD instead of the status and the notifier stays
  // quiet; the status underneath keeps moving and is what shows on release.
  // Stamped in Rust for local rows; a synced row carries its machine's value.
  controlled?: boolean
  // Whether this finished row has already been looked at. DONE covers both
  // halves now, so the pill reads the same either way and only its shade
  // differs. Decided entirely in Rust, by whichever machine ran the session: a
  // local row is stamped on the display path, a synced one carries the verdict
  // its own device reached, so one row reads the same on both dashboards. The
  // observation behind it never travels, and `/api/agents` carries neither.
  read?: boolean
  // The text of the row's task line, decided by `AgentSession::row_line` in Rust
  // so the row and a terminal's headline cannot disagree: 'current' is what the
  // row is about now, 'past' the most recent task of a row with nothing current,
  // drawn muted. null where the row has no text for that line. Stamped by the
  // Rust display path, so every row the frontend receives carries it.
  row_line?: RowLine | null
  // The row's tasks as its hover tooltip lists them, oldest first, decided by
  // `AgentSession::task_lines` in Rust: a task another agent began reads as the
  // task line does, never as the envelope its dialog entry holds. Stamped by the
  // Rust display path beside `row_line`, the newest `state::TOOLTIP_TASKS` only.
  task_lines?: TaskLine[]
  // A fingerprint of the row's dialog, which rows arrive without: a whole
  // conversation per row in every emit is what WebKit held in memory. The
  // history window fetches the dialog it shows (`getDialog`) when this moves.
  dialog_rev: number
  // The name the row shows, decided by `AgentSession::shown_name` in Rust: the
  // custom name, else the id without its device prefix. The Name sort orders by
  // the same function. Stamped by the Rust display path beside `row_line`.
  shown_name: string
}

export interface DialogMessage {
  // Position of the entry in the dialog it was read from.
  index: number
  sender: string | null
  body: string
}

export interface HistoryDialog {
  dialog: DialogEntry[]
  messages: DialogMessage[]
}

export interface RowLine {
  kind: 'current' | 'past'
  text: string
}

export interface TaskLine {
  at: number
  text: string
}

export interface UsageColors {
  green: string
  amber: string
  red: string
}

export type AutoResize = 'none' | 'up' | 'down'

export type HistoryFontSize = 'smallest' | 'small' | 'regular' | 'large' | 'largest'

export interface Config {
  server_port: number
  always_on_top: boolean
  save_window_position: boolean
  window_position: { x: number; y: number } | null
  context_window_tokens: Record<string, number>
  usage_colors: UsageColors
  token_gradient: boolean
  benign_closers: string[]
  benign_openers: string[]
  usage_limits_poll_interval_seconds: number
  limit_bar_segments: number
  auto_resize: AutoResize
  history_font_size: HistoryFontSize
  hide_dashboard_with_history: boolean
  show_dashboard_after_history: boolean
  intensity_axis_max_tokens: number | null
  intensity_halving_drop: number | null
  intensity_doubling_drop: number | null
  intensity_min_week_tokens: number | null
  // Compact view: hide each row's current prompt and time-in-state, and
  // collapse the usage bars down to their bare percentage. Toggled from the
  // tray's "Compact view" checkbox.
  compact_mode: boolean
  // How long a CLEAN row stays on the widget before it drops out of view, in
  // milliseconds; null or 0 keeps every clean row. Only the widget hides them —
  // the row keeps syncing, keeps its terminal title, and still answers on
  // /api/agents, where a peer looking for somewhere to send a message has to
  // find it.
  clean_hide_after_ms: number | null
}

export type UsageStatus = 'ok' | 'unavailable' | 'auth_expired' | 'network_error'

export interface LimitBucket {
  utilization: number
  resets_at: number | null
}

export interface UsageLimits {
  five_hour: LimitBucket | null
  seven_day: LimitBucket | null
  status: UsageStatus
  updated: number
  /** Whether the plan has a 5h limit, as the newest reading said; null until one has. */
  five_hour_limit: boolean | null
}

export interface SetupState {
  hook_script_path: string
  settings_snippet: string
  has_history: boolean
}

// One 10-minute bar of the work intensity chart, mirroring the Rust
// `TokenBucket` / `TokenDaySummary` / `TokenWeekChart`. `tokens` is input +
// cache creation + output — cache reads are stored but excluded, being 97% of
// the raw sum and a measure of conversation length rather than work. `has_data`
// means "inside the span we hold token records for, or that this machine's
// latest complete transcript scan has covered", not whether the dashboard
// was running: transcripts are written by Claude Code itself and the scanner
// catches up afterwards.
export interface TokenBucket {
  tokens: number
  has_data: boolean
  // The 7-day limit percentage in force during this slot; colours the bar.
  limit_pct: number | null
}

// Per-day roll-up shown to the right of each day row. `active_minutes` counts
// 10-min buckets with work; `weekly_pct` is the day's share of the 7-day quota,
// which comes from the usage poller rather than from the transcripts and so
// covers days that have no token records at all.
export interface TokenDaySummary {
  active_minutes: number
  tokens: number
  weekly_pct: number
}

export interface TokenWeekChart {
  week_start_ms: number
  week_end_ms: number
  buckets: TokenBucket[]
  days: TokenDaySummary[]
  // Oldest record either source holds, so "prev" can be disabled at the end of
  // the history. Wider than the span `has_data` is marked from.
  data_min_ms: number | null
  // Half-height value for one 10-min bar. A stated reference, not a derived
  // one: tokens have no quota to be a fraction of.
  axis_max_tokens: number
  // The scale's steepness below and above the reference; see heightFraction.
  halving_drop: number
  doubling_drop: number
  // The 7-day limit resets inside this week, ascending, in ms.
  limit_resets_ms: number[]
}

export const stateLabel: Record<Status, string> = {
  idle: 'IDLE',
  working: 'WORK',
  waiting: 'WAIT',
  blocked: 'BLOCK',
  done: 'DONE',
  error: 'ERROR',
}

export function displayTimeMs(session: AgentSession, now: number): number {
  const inCurrent = Math.max(0, now - session.state_entered_at)
  if (session.status === 'working') return session.working_accumulated_ms + inCurrent
  return inCurrent
}

export function formatTime(ms: number): string {
  const totalMin = Math.floor(ms / 60_000)
  const h = Math.floor(totalMin / 60)
  const m = totalMin % 60
  const pad = (n: number) => n.toString().padStart(2, '0')
  return `${pad(h)}:${pad(m)}`
}

export function formatTokens(n: number): string {
  return Math.ceil(n / 1000).toString()
}

export function formatCompactRemaining(ms: number | null, mode: 'hm' | 'dhm'): string {
  if (ms === null || !Number.isFinite(ms) || ms <= 0) {
    return mode === 'dhm' ? '-:--:--' : '--:--'
  }
  const totalMin = Math.floor(ms / 60_000)
  const pad = (n: number) => n.toString().padStart(2, '0')
  if (mode === 'dhm') {
    const d = Math.floor(totalMin / 1440)
    const h = Math.floor((totalMin % 1440) / 60)
    const m = totalMin % 60
    return `${d}:${pad(h)}:${pad(m)}`
  }
  const h = Math.floor(totalMin / 60)
  const m = totalMin % 60
  return `${pad(h)}:${pad(m)}`
}

// Resolve a model's context window: exact key first, then the longest key
// that is a prefix of the model name — so "claude-opus" covers every future
// opus release without a config update. Mirrored by Rust `window_for` in
// notifications.rs; keep the two in sync.
export function windowFor(model: string, map: Record<string, number>): number | null {
  const exact = map[model]
  if (exact) return exact
  let best: string | null = null
  for (const key of Object.keys(map)) {
    if (model.startsWith(key) && map[key] > 0 && (best === null || key.length > best.length)) best = key
  }
  return best === null ? null : map[best]
}

export function tokenColor(session: AgentSession, config: Config): string {
  if (session.input_tokens === null || session.model === null) return '#8a8a8e'
  const max = windowFor(session.model, config.context_window_tokens)
  if (!max) return '#8a8a8e'
  const pct = Math.min(100, (session.input_tokens / max) * 100)
  return config.token_gradient
    ? usageColorGradient(pct, config.usage_colors)
    : usageColor(pct, config.usage_colors)
}

// Single source for the usage color palette. `usageColor` is the 3-color step —
// green below 50%, amber 50–84%, red at 85%+ — used by the limit bars (fill +
// percentage) and, by default, the token counter. Colors come from
// `config.usage_colors` so they're tunable, and the tray icon reads the same
// palette in Rust (`urgency_color`), so every usage number — widget and tray —
// agrees. The default palette is tuned bright enough to read as a ~16px icon.
export function usageColor(pct: number, c: UsageColors): string {
  if (pct >= 85) return c.red
  if (pct >= 50) return c.amber
  return c.green
}

// Smooth variant for the token counter when `token_gradient` is on: interpolate
// green→amber over 0–50% and amber→red over 50–85%, red beyond. The limit bars
// always use the step above.
export function usageColorGradient(pct: number, c: UsageColors): string {
  if (pct <= 0) return c.green
  if (pct >= 85) return c.red
  if (pct <= 50) return lerpHex(c.green, c.amber, pct / 50)
  return lerpHex(c.amber, c.red, (pct - 50) / 35)
}

function lerpHex(a: string, b: string, t: number): string {
  const ah = [1, 3, 5].map((i) => parseInt(a.slice(i, i + 2), 16))
  const bh = [1, 3, 5].map((i) => parseInt(b.slice(i, i + 2), 16))
  const out = ah.map((v, i) => Math.round(v + (bh[i] - v) * t))
  return `#${out.map((n) => n.toString(16).padStart(2, '0')).join('')}`
}
