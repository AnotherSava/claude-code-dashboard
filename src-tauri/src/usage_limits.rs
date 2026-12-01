use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "macos"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tokio::sync::Notify;

use crate::commands::{emit_usage_limits_updated, now_ms};
use crate::config::ConfigState;
use crate::usage_cache::UsageCacheStore;
use crate::usage_history::{UsageHistoryRecord, UsageHistoryStore};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LimitBucket {
    pub utilization: f32,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsageStatus {
    Ok,
    Unavailable,
    AuthExpired,
    NetworkError,
}

#[derive(Clone, Debug, Serialize)]
pub struct UsageLimits {
    pub five_hour: Option<LimitBucket>,
    pub seven_day: Option<LimitBucket>,
    pub status: UsageStatus,
    pub updated: i64,
    /// The peer device whose poll this reading is, or `None` for this machine's
    /// own. A reading replayed from the cache (`UsageCacheStore::replay`) keeps
    /// the source it was stored with. A peer's reading stands in for a local
    /// poll until it is due, so the poller has to know which kind it is holding
    /// (`UsageLimits::peer_due_at`). On a machine with no credentials it also
    /// decides what is shown: `poll_once` keeps a peer's reading on screen past
    /// due, also one replayed from the cache after a restart, while a reading
    /// without a source stays on screen marked `Unavailable`, which asks the
    /// user to sign in.
    #[serde(skip)]
    pub source: Option<String>,
}

/// What the frontend receives: the snapshot plus the plan's 5h-limit fact, which
/// outlives any one snapshot (see `UsageLimitsState::five_hour_limit`).
#[derive(Clone, Debug, Serialize)]
pub struct UsageView {
    #[serde(flatten)]
    pub limits: UsageLimits,
    pub five_hour_limit: Option<bool>,
}

impl UsageLimits {
    /// Whether this snapshot holds a reading at all. Either bucket counts: a
    /// plan without a 5h limit answers with the 7d bucket alone.
    pub fn has_reading(&self) -> bool {
        self.five_hour.is_some() || self.seven_day.is_some()
    }

    /// Whether the plan behind this reading has a 5h limit, or `None` when the
    /// snapshot holds no reading to say. The endpoint omits the 5h bucket for a
    /// plan without one while still answering the 7d bucket, and every reading
    /// from June to 2026-11-01 carried it, its reset transient included (that
    /// one reports 0% with a null `resets_at`, never a missing bucket).
    fn five_hour_limit(&self) -> Option<bool> {
        if self.five_hour.is_some() {
            Some(true)
        } else if self.seven_day.is_some() {
            Some(false)
        } else {
            None
        }
    }

    pub fn empty() -> Self {
        Self {
            five_hour: None,
            seven_day: None,
            status: UsageStatus::Unavailable,
            updated: 0,
            source: None,
        }
    }

    /// Epoch ms at which this reading stops standing in for a local poll, or
    /// `None` when it is not an `Ok` reading from a peer. The poller's wake time
    /// and `poll_once`'s skip both read this, so the two cannot disagree.
    fn peer_due_at(&self, configured_secs: u64, reset_delay_secs: u64) -> Option<i64> {
        if self.status != UsageStatus::Ok || self.source.is_none() {
            return None;
        }
        Some(peer_reading_due_at(configured_secs, reset_delay_secs, self))
    }
}

pub struct UsageLimitsState {
    inner: RwLock<UsageLimits>,
    wake: Arc<Notify>,
    /// Last time we hit the OAuth refresh endpoint. Used to gate refresh
    /// attempts to one per `REFRESH_COOLDOWN_SECS` so a sequence of failed
    /// refreshes doesn't hammer Anthropic.
    last_refresh_attempt: Mutex<Option<Instant>>,
    /// Whether the plan has a 5h limit, as the newest reading said; `None` until
    /// one has. Kept apart from the snapshot because a failed poll replaces the
    /// snapshot with one holding no reading, and that says nothing about the plan:
    /// the dashboard's layout and the tray menu would otherwise flip back and
    /// forth on every expired token.
    five_hour_limit: RwLock<Option<bool>>,
    /// Last time `poll_once` started, successful or not. The refresh gate reads
    /// this rather than the snapshot's `updated`, because `updated` answers a
    /// different question: it is the age of the last *reading*, and a transient
    /// failure that keeps the previous buckets deliberately leaves it frozen. So
    /// a gate on `updated` opens wider the longer the endpoint stays unhappy,
    /// asking most often exactly when it is refusing.
    last_poll_attempt: Mutex<Option<Instant>>,
    /// Set the first time a poll observes an expired access token; cleared
    /// when a fresh token is observed. The first expired poll only sets
    /// this and reports auth_expired — refresh is deferred to the next
    /// poll cycle. Gives Claude Code a chance to refresh on its own first,
    /// avoiding a race over the rotating refresh_token.
    saw_expired_last_poll: AtomicBool,
}

impl UsageLimitsState {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(UsageLimits::empty()),
            wake: Arc::new(Notify::new()),
            last_refresh_attempt: Mutex::new(None),
            five_hour_limit: RwLock::new(None),
            last_poll_attempt: Mutex::new(None),
            saw_expired_last_poll: AtomicBool::new(false),
        }
    }

    pub fn snapshot(&self) -> UsageLimits {
        self.inner.read().unwrap().clone()
    }

    pub fn view(&self) -> UsageView {
        UsageView { limits: self.snapshot(), five_hour_limit: self.five_hour_limit() }
    }

    pub fn five_hour_limit(&self) -> Option<bool> {
        *self.five_hour_limit.read().unwrap()
    }

    /// The one place a snapshot is written, so the 5h-limit fact cannot miss a
    /// reading. Takes the lock already held, keeping both under one write.
    fn store(&self, current: &mut UsageLimits, next: UsageLimits) {
        if let Some(limit) = next.five_hour_limit() {
            *self.five_hour_limit.write().unwrap() = Some(limit);
        }
        *current = next;
    }

    fn replace(&self, next: UsageLimits) {
        let mut current = self.inner.write().unwrap();
        self.store(&mut current, next);
    }

    /// Replace the snapshot with a peer's reading unless what it holds is a
    /// reading at least as new. Checked under the write lock, so a local poll
    /// that lands between the caller's decision and this write is not
    /// overwritten by the older reading.
    fn replace_with_peer_reading(&self, next: UsageLimits) -> bool {
        let mut current = self.inner.write().unwrap();
        if current.has_reading() && next.updated <= current.updated {
            return false;
        }
        self.store(&mut current, next);
        true
    }

    /// Ask the poller to run a fresh poll ASAP. Rate-limited: if the last
    /// poll attempt landed within `MIN_POLL_SECS` we drop the request and
    /// return `false`, so spam from the frontend can't exceed the Anthropic
    /// rate-limit floor.
    pub fn request_refresh(&self) -> bool {
        let since = *self.last_poll_attempt.lock().unwrap();
        let Some(since) = since else {
            // No attempt yet means the poller is inside its own opening poll, or
            // about to be: it polls at the top of its loop rather than waiting
            // first. Waking it here bought a *second* poll one moment after the
            // first, because `Notify::notify_one` parks a permit that is redeemed
            // the instant the opening poll returns — measured as two requests in
            // the same second on every launch, which is what tripped the
            // endpoint's rate limiter.
            tracing::debug!("refresh request denied (opening poll already covers it)");
            return false;
        };
        let age_ms = since.elapsed().as_millis() as u64;
        if age_ms < MIN_POLL_SECS * 1000 {
            tracing::debug!(age_ms, "refresh request denied (inside floor)");
            return false;
        }
        tracing::debug!(age_ms, "refresh request granted, waking poller");
        self.wake.notify_one();
        true
    }

    /// Stamped at the top of every poll, before any network call, so a request
    /// arriving mid-poll is measured against the poll already running.
    fn mark_poll_attempt(&self) {
        *self.last_poll_attempt.lock().unwrap() = Some(Instant::now());
    }

    /// Whether this process has run a poll cycle yet. False only before the
    /// opening one, which is the single moment a sample from the *previous*
    /// process can stand in for a request.
    fn has_polled(&self) -> bool {
        self.last_poll_attempt.lock().unwrap().is_some()
    }

    /// Reserve a refresh-attempt slot if the cooldown has elapsed. Returns
    /// `true` if the caller should proceed, `false` if we should wait.
    fn claim_refresh_slot(&self) -> bool {
        let mut guard = self.last_refresh_attempt.lock().unwrap();
        let allowed = guard.is_none_or(|t| {
            t.elapsed() >= Duration::from_secs(REFRESH_COOLDOWN_SECS)
        });
        if allowed {
            *guard = Some(Instant::now());
        }
        allowed
    }
}

#[derive(Deserialize)]
struct OauthWrapper {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<OauthCreds>,
}

#[derive(Deserialize)]
struct OauthCreds {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
}

#[derive(Deserialize)]
struct UsageBucketWire {
    utilization: f32,
    resets_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct UsageResponse {
    five_hour: Option<UsageBucketWire>,
    seven_day: Option<UsageBucketWire>,
}

#[derive(Debug)]
enum CredsError {
    Missing,
    Unreadable,
    Expired,
}

/// Load the raw credentials JSON blob from the platform-appropriate source.
///
/// - macOS: Keychain (service `Claude Code-credentials`, account `$USER`) —
///   this is what Claude Code uses on macOS; there's no JSON file.
/// - Windows / Linux: `<home>/.claude/.credentials.json`.
///
/// Returns `None` when the entry/file is absent or unreadable.
fn load_credentials_blob() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        // Shell out to `/usr/bin/security` (Apple-signed, on the partition list
        // of items Claude Code creates) — this avoids the SecurityAgent prompt
        // that direct API access from our unsigned bundle would trigger.
        let Ok(username) = std::env::var("USER") else {
            tracing::warn!("load_credentials_blob: USER env var unset");
            return None;
        };
        let output = std::process::Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                "Claude Code-credentials",
                "-a",
                &username,
                "-w",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(%stderr, "security find-generic-password failed");
            return None;
        }
        let s = String::from_utf8(output.stdout).ok()?;
        Some(s.trim().to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let path = resolve_credentials_path()?;
        if !path.exists() {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }
}

/// Persist the credentials JSON blob to the platform-appropriate sink.
fn save_credentials_blob(json: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // `-U` updates if exists, creates otherwise. The JSON is briefly
        // visible via `ps` for the duration of this call (security has no
        // stdin path for passwords) — accepted: the OAuth token is not
        // catastrophic if locally observed, refresh writes happen only on
        // token rotation (~30 days), and Claude Code itself uses the same
        // approach internally.
        let username = std::env::var("USER").map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "USER env var unset")
        })?;
        let output = std::process::Command::new("/usr/bin/security")
            .args([
                "add-generic-password",
                "-s",
                "Claude Code-credentials",
                "-a",
                &username,
                "-w",
                json,
                "-U",
            ])
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(std::io::Error::other(format!(
                "security add-generic-password failed: {stderr}"
            )));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let path = resolve_credentials_path().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no credentials path")
        })?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json.as_bytes())?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
fn resolve_credentials_path() -> Option<PathBuf> {
    let home = if cfg!(windows) {
        std::env::var("USERPROFILE").ok()?
    } else {
        std::env::var("HOME").ok()?
    };
    Some(PathBuf::from(home).join(".claude").join(".credentials.json"))
}

fn read_credentials() -> Result<String, CredsError> {
    let blob = load_credentials_blob().ok_or(CredsError::Missing)?;
    let wrapper: OauthWrapper =
        serde_json::from_str(&blob).map_err(|_| CredsError::Unreadable)?;
    let creds = wrapper.claude_ai_oauth.ok_or(CredsError::Unreadable)?;
    let token = creds
        .access_token
        .filter(|t| !t.trim().is_empty())
        .ok_or(CredsError::Unreadable)?;
    if let Some(exp) = creds.expires_at {
        if exp > 0 && exp <= now_ms() {
            return Err(CredsError::Expired);
        }
    }
    Ok(token)
}

/// Pull only the refresh token out of the credentials store. Returns None
/// if the entry is missing/unparseable or the refresh_token is absent or
/// blank. Used by the OAuth refresh flow when the access token expires.
fn read_refresh_token() -> Option<String> {
    let blob = load_credentials_blob()?;
    let wrapper: OauthWrapper = serde_json::from_str(&blob).ok()?;
    wrapper
        .claude_ai_oauth?
        .refresh_token
        .filter(|t| !t.trim().is_empty())
}

/// Update accessToken / refreshToken / expiresAt in-place while preserving
/// every other field in the credentials store (scopes, subscriptionType,
/// rateLimitTier, etc.).
fn write_credentials(
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
) -> std::io::Result<()> {
    let existing = load_credentials_blob().unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&existing).unwrap_or_else(|_| serde_json::json!({}));

    if !value.is_object() {
        value = serde_json::json!({});
    }
    let root = value.as_object_mut().unwrap();
    let oauth_entry = root
        .entry("claudeAiOauth")
        .or_insert_with(|| serde_json::json!({}));
    if !oauth_entry.is_object() {
        *oauth_entry = serde_json::json!({});
    }
    let oauth = oauth_entry.as_object_mut().unwrap();
    oauth.insert(
        "accessToken".into(),
        serde_json::Value::String(access_token.into()),
    );
    oauth.insert(
        "refreshToken".into(),
        serde_json::Value::String(refresh_token.into()),
    );
    oauth.insert("expiresAt".into(), serde_json::Value::from(expires_at));

    let serialized = serde_json::to_string_pretty(&value)?;
    save_credentials_blob(&serialized)
}

// dead_code lint doesn't see Debug-derived reads; fields are consumed via `?err`.
#[allow(dead_code)]
#[derive(Debug)]
enum PollError {
    Auth(reqwest::StatusCode),
    /// Status, a body snippet, and the endpoint's own `Retry-After` in seconds
    /// when it sent a usable one.
    HttpStatus(reqwest::StatusCode, String, Option<i64>),
    Network(String),
    JsonParse(String),
}

/// `Retry-After` in seconds. RFC 9110 allows either delta-seconds or an
/// HTTP-date, and both have to be handled because the sender chooses.
///
/// A non-positive result is `None` rather than zero: `retry-after: 0` has been
/// captured from this very route alongside a 429 that kept refusing, so taking
/// it literally would mean "retry immediately" against an endpoint that had just
/// said no. Absent and useless are the same instruction here.
fn parse_retry_after(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if let Ok(secs) = raw.parse::<i64>() {
        return (secs > 0).then_some(secs);
    }
    let at = chrono::DateTime::parse_from_rfc2822(raw).ok()?;
    let secs = at.timestamp() - (now_ms() / 1000);
    (secs > 0).then_some(secs)
}

/// One header as an owned string, or `None` when absent or not valid UTF-8.
fn header_str(resp: &reqwest::Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn fetch_usage(
    client: &reqwest::Client,
    token: &str,
) -> Result<UsageResponse, PollError> {
    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .map_err(|e| PollError::Network(e.to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
    {
        return Err(PollError::Auth(status));
    }
    if !status.is_success() {
        // Read the headers BEFORE the body: `text()` consumes the response and
        // takes the header map with it. That is why this app could report "no
        // Retry-After observed" for months without ever having looked -- the one
        // field that would say how long a 429 lasts was dropped on every failure.
        // ACTED ON, not just logged: the parsed value rides out on
        // `PollError::HttpStatus` and `poll_once` hands it to
        // `UsageCacheStore::block_for`, which persists a deadline in
        // `usage_cache.json` and skips every poll until it lapses -- so a
        // frozen-looking poller with no outgoing requests is explained there and
        // survives a restart, which is the whole point of it and also why
        // restarting does not clear it. Captures in the wild have carried
        // `retry-after: 272`, `retry-after: 0` and none at all; `parse_retry_after`
        // settles the last two as "told us nothing" rather than "retry now".
        let retry_after = header_str(&resp, "retry-after");
        tracing::warn!(
            status = status.as_u16(),
            retry_after = ?retry_after,
            request_id = ?header_str(&resp, "request-id"),
            cf_ray = ?header_str(&resp, "cf-ray"),
            ratelimit = ?resp
                .headers()
                .iter()
                .filter(|(k, _)| k.as_str().starts_with("anthropic-ratelimit"))
                .map(|(k, v)| format!("{k}={}", v.to_str().unwrap_or("?")))
                .collect::<Vec<_>>(),
            "usage endpoint refused; headers captured"
        );
        let wait = retry_after.as_deref().and_then(parse_retry_after);
        let body = resp.text().await.unwrap_or_default();
        let snippet = body.chars().take(200).collect::<String>();
        return Err(PollError::HttpStatus(status, snippet, wait));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| PollError::Network(e.to_string()))?;
    serde_json::from_str::<UsageResponse>(&body).map_err(|e| {
        let snippet: String = body.chars().take(300).collect();
        PollError::JsonParse(format!("{e}; body={snippet}"))
    })
}

fn to_bucket(wire: UsageBucketWire) -> LimitBucket {
    // Anthropic returns utilization as a 0..100 percentage. The previous
    // "if raw > 1.5 treat as percentage, else fraction" heuristic was meant
    // to defend against an older API shape that returned 0..1 fractions,
    // but it actively misinterpreted real low percentages: a value of 1.0
    // (= 1%) was treated as the fraction 1.0 (= 100%) and the bar showed
    // full red. Always divide by 100; if Anthropic ever flips back to
    // fractions we'll see ~0% bars and revisit.
    bucket_from_pct(wire.utilization, wire.resets_at.map(|t| t.timestamp_millis()))
}

/// A display bucket from a raw API percentage, shared by a wire response and a
/// peer's stored history record so both scale the same way.
fn bucket_from_pct(pct: f32, resets_at: Option<i64>) -> LimitBucket {
    LimitBucket {
        utilization: (pct / 100.0).clamp(0.0, 1.0),
        resets_at,
    }
}

/// Flatten a wire response into a history sample, keeping the raw API
/// percentages (0..100, unclamped) rather than the display-normalized
/// 0..1 values that `to_bucket` produces.
fn to_history_record(usage: &UsageResponse, ts: i64) -> UsageHistoryRecord {
    UsageHistoryRecord {
        ts,
        five_hour_pct: usage.five_hour.as_ref().map(|b| b.utilization),
        five_hour_resets_at: usage
            .five_hour
            .as_ref()
            .and_then(|b| b.resets_at.map(|t| t.timestamp_millis())),
        seven_day_pct: usage.seven_day.as_ref().map(|b| b.utilization),
        seven_day_resets_at: usage
            .seven_day
            .as_ref()
            .and_then(|b| b.resets_at.map(|t| t.timestamp_millis())),
    }
}

pub struct UsageLimitsPoller;

impl UsageLimitsPoller {
    pub fn spawn(app: AppHandle) {
        tauri::async_runtime::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
            tracing::info!("usage limits poller started");
            loop {
                let held = poll_once(&app, &client).await;
                let configured = poll_interval_seconds(&app);
                let delay = reset_delay_seconds(&app);
                let (five_reset, seven_reset) = app
                    .try_state::<UsageLimitsState>()
                    .map(|s| {
                        let u = s.snapshot();
                        (
                            u.five_hour.as_ref().and_then(|b| b.resets_at),
                            u.seven_day.as_ref().and_then(|b| b.resets_at),
                        )
                    })
                    .unwrap_or((None, None));
                let reading_age_secs = app
                    .try_state::<UsageLimitsState>()
                    .map(|s| s.snapshot().updated)
                    .filter(|u| *u > 0)
                    .map_or(0, |u| ((now_ms() - u).max(0) / 1000) as u64);
                let scheduled = next_poll_secs(configured, delay, five_reset, seven_reset, now_ms(), reading_age_secs);
                // A peer's reading is scheduled from like our own, plus the
                // margin that lets its owner poll first; the same not-before rule
                // the endpoint's deadline uses applies, so it shares that helper.
                let peer_due = app
                    .try_state::<UsageLimitsState>()
                    .and_then(|s| s.snapshot().peer_due_at(configured, delay));
                let scheduled = sleep_secs_honouring_block(scheduled, peer_due, now_ms());
                let blocked_until = app.try_state::<UsageCacheStore>().and_then(|c| c.blocked_until(now_ms()));
                let secs = held.unwrap_or_else(|| sleep_secs_honouring_block(scheduled, blocked_until, now_ms()));
                let wake = app
                    .try_state::<UsageLimitsState>()
                    .map(|s| s.wake.clone());
                match wake {
                    Some(wake) => tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(secs)) => {},
                        _ = wake.notified() => {},
                    },
                    None => tokio::time::sleep(Duration::from_secs(secs)).await,
                }
            }
        });
    }
}

pub const MIN_POLL_SECS: u64 = 60;
const REFRESH_COOLDOWN_SECS: u64 = 300;
/// OAuth token endpoint and Claude Code's hardcoded client_id, both used
/// when Claude Code itself refreshes. Discovered via the `claude-code-sdk`
/// gist; if Anthropic ever rotates the client_id we'll need to update this.
const OAUTH_TOKEN_URL: &str = "https://console.anthropic.com/v1/oauth/token";
const CLAUDE_CODE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

#[derive(Deserialize)]
struct OauthRefreshResponse {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}

#[allow(dead_code)]
#[derive(Debug)]
enum RefreshError {
    NoRefreshToken,
    Network(String),
    HttpStatus(reqwest::StatusCode, String),
    JsonParse(String),
    FileWrite(String),
}

/// Call Anthropic's OAuth token endpoint with the stored refresh_token,
/// then write the rotated token pair back to .credentials.json. Returns
/// the new access token on success.
///
/// Note: Claude Code may refresh concurrently using the same refresh_token.
/// Whichever client calls second gets a 4xx and we return Err — the next
/// poll cycle will re-read the credentials store (now updated by Claude
/// Code's successful refresh) and proceed normally.
async fn do_oauth_refresh(client: &reqwest::Client) -> Result<String, RefreshError> {
    let refresh_token = read_refresh_token().ok_or(RefreshError::NoRefreshToken)?;
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_CODE_CLIENT_ID,
    });
    let resp = client
        .post(OAUTH_TOKEN_URL)
        .json(&body)
        .send()
        .await
        .map_err(|e| RefreshError::Network(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        let snippet: String = resp
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        return Err(RefreshError::HttpStatus(status, snippet));
    }
    let parsed: OauthRefreshResponse = resp
        .json()
        .await
        .map_err(|e| RefreshError::JsonParse(e.to_string()))?;
    let new_expires_at = now_ms() + (parsed.expires_in as i64) * 1000;
    write_credentials(&parsed.access_token, &parsed.refresh_token, new_expires_at)
        .map_err(|e| RefreshError::FileWrite(e.to_string()))?;
    Ok(parsed.access_token)
}

/// Cooldown-gated wrapper around `do_oauth_refresh`. Returns the new
/// access token on success, or None if the cooldown is active or the
/// refresh failed.
async fn try_refresh_token(
    state: &UsageLimitsState,
    client: &reqwest::Client,
) -> Option<String> {
    if !state.claim_refresh_slot() {
        tracing::debug!("token refresh skipped (cooldown active)");
        return None;
    }
    tracing::info!("auth expired; calling OAuth refresh endpoint");
    match do_oauth_refresh(client).await {
        Ok(t) => {
            tracing::info!("token refresh succeeded");
            Some(t)
        }
        Err(e) => {
            tracing::warn!(?e, "token refresh failed");
            None
        }
    }
}

fn poll_interval_seconds(app: &AppHandle) -> u64 {
    app.try_state::<ConfigState>()
        .map(|cfg| cfg.snapshot().usage_limits_poll_interval_seconds)
        .unwrap_or(600)
        .max(MIN_POLL_SECS)
}

fn reset_delay_seconds(app: &AppHandle) -> u64 {
    app.try_state::<ConfigState>()
        .map(|c| c.snapshot().usage_reset_poll_delay_seconds)
        .unwrap_or(30)
}

/// How much later than on the device that took it a peer's reading falls due
/// here. Without it both machines compute the same next poll from the same
/// reading and ask at once every interval, saving nothing. With it the owner
/// polls first and its new reading, pushed the moment it is taken, arrives well
/// inside the margin; only a peer that has gone quiet (asleep, closed) lets it
/// run out, and then this machine polls and becomes the owner.
///
/// It must outlast the owner's own late poll. A first expired-token sighting
/// defers the owner's poll by one [`MIN_POLL_SECS`] tick, so a margin of one
/// tick put both machines on the endpoint in the same second, and the second
/// one drew an hour's `Retry-After` (2026-12-01). Three ticks leave the
/// deferred poll and its push two minutes to arrive.
const PEER_READING_MARGIN_MS: i64 = 3 * MIN_POLL_SECS as i64 * 1000;

/// Epoch ms at which a peer's reading stops standing in for a local poll: when
/// this machine would have polled next had it taken the reading itself, plus
/// [`PEER_READING_MARGIN_MS`].
fn peer_reading_due_at(configured_secs: u64, reset_delay_secs: u64, reading: &UsageLimits) -> i64 {
    let five = reading.five_hour.as_ref().and_then(|b| b.resets_at);
    let seven = reading.seven_day.as_ref().and_then(|b| b.resets_at);
    let secs = next_poll_secs(configured_secs, reset_delay_secs, five, seven, reading.updated, 0);
    reading.updated + secs as i64 * 1000 + PEER_READING_MARGIN_MS
}

/// Whether a peer's reading, held by a machine that cannot poll for itself, is
/// older than the regular poll interval plus [`PEER_READING_MARGIN_MS`], which
/// no healthy peer lets it reach.
fn peer_reading_is_stale(age_ms: i64, interval_secs: u64) -> bool {
    age_ms > peer_reading_stale_after_ms(interval_secs)
}

fn peer_reading_stale_after_ms(interval_secs: u64) -> i64 {
    interval_secs as i64 * 1000 + PEER_READING_MARGIN_MS
}

/// How long a machine with no credentials sleeps while it holds a peer's reading
/// past due: until the reading turns stale, then a full interval. Nothing moves
/// the reading's `updated` meanwhile, so the age-based schedule would sit at
/// [`MIN_POLL_SECS`] and read the credentials (on macOS a `security` subprocess
/// and a warning) every minute for as long as the peer stays quiet. A fresh
/// peer reading replaces the snapshot without waiting for this wake.
fn held_peer_reading_sleep_secs(age_ms: i64, interval_secs: u64) -> u64 {
    let until_stale_ms = peer_reading_stale_after_ms(interval_secs) - age_ms;
    if until_stale_ms >= 0 {
        ((until_stale_ms as u64) / 1000 + 1).max(MIN_POLL_SECS)
    } else {
        interval_secs.max(MIN_POLL_SECS)
    }
}

/// Show a peer's usage reading in place of polling for one.
///
/// The 5h and 7d counters are account-wide, so another machine's poll on the
/// same account answers exactly the question a local poll would, and every
/// request one machine skips is one fewer the endpoint's rate limiter sees.
/// Only a reading young enough to stand in for a poll is taken; an older one,
/// such as the tail of a first contact's history catch-up, is left to the
/// Work intensity chart, which already reads every peer's records.
pub fn adopt_peer_reading(app: &AppHandle, device: &str, record: &UsageHistoryRecord) {
    let Some(state) = app.try_state::<UsageLimitsState>() else { return };
    let now = now_ms();
    let reading = UsageLimits {
        five_hour: record.five_hour_pct.map(|p| bucket_from_pct(p, record.five_hour_resets_at)),
        seven_day: record.seven_day_pct.map(|p| bucket_from_pct(p, record.seven_day_resets_at)),
        status: UsageStatus::Ok,
        // Stamped on the peer's clock; one running ahead of ours must not make
        // the reading look newer than this moment.
        updated: record.ts.min(now),
        source: Some(device.to_string()),
    };
    let due = peer_reading_due_at(poll_interval_seconds(app), reset_delay_seconds(app), &reading);
    if now >= due {
        return;
    }
    let age_ms = now - reading.updated;
    if !state.replace_with_peer_reading(reading.clone()) {
        return;
    }
    tracing::debug!(device, age_ms, due_in_ms = due - now, "usage reading adopted from a peer");
    if let Some(cache) = app.try_state::<UsageCacheStore>() {
        cache.store_peer_sample(&reading);
    }
    emit_usage_limits_updated(app);
}

/// Seconds to sleep before the next usage poll.
///
/// Normally the configured interval — but when a bucket reset (5h or 7d
/// `resets_at`) falls within one interval ahead (or has just passed), that reset
/// takes over scheduling: the next poll is aligned to `reset_delay_secs` *after*
/// the soonest such reset, and the regular poll that would fall before it is
/// skipped. Two effects:
/// - The bar refreshes off its stale pre-reset value within `reset_delay` of the
///   reset instead of up to a full interval later (the reported reset was up to
///   an interval old otherwise). The delay lands the poll past the ±1min
///   `resets_at` jitter and server-side propagation, so it reads the fresh
///   window rather than re-reading the pre-reset value.
/// - Skipping the pre-reset poll keeps the two polls from firing close together
///   and tripping the usage endpoint's aggressive 429.
///
/// A reset that has already passed by more than `reset_delay` yields a target in
/// the past, so the floor at [`MIN_POLL_SECS`] re-polls at most once a minute
/// until the fresh window propagates. All times in ms; result in seconds.
fn next_poll_secs(
    configured_secs: u64,
    reset_delay_secs: u64,
    five_reset: Option<i64>,
    seven_reset: Option<i64>,
    now_ms: i64,
    reading_age_secs: u64,
) -> u64 {
    let interval_ms = configured_secs as i64 * 1000;
    let delay_ms = reset_delay_secs as i64 * 1000;
    // Resets within one interval ahead (or just passed) override the regular
    // cadence; pick the soonest and aim for `reset_delay` after it.
    //
    // The reset window is measured against the FULL interval, not the shortened
    // one below: it asks "is a reset close enough that the next ordinary poll
    // would straddle it", which is a fact about the cadence and not about how
    // old the reading on screen happens to be.
    let aligned_target = [five_reset, seven_reset]
        .into_iter()
        .flatten()
        .filter(|r| r - now_ms <= interval_ms)
        .map(|r| r + delay_ms)
        .min();
    let secs = match aligned_target {
        Some(target) => (target - now_ms).max(0) as u64 / 1000,
        // Schedule from the READING, not from this moment. After a poll they are
        // the same thing (the reading is seconds old), so this changes nothing in
        // steady state -- but a replayed sample is already part-way through its
        // interval, and sleeping a full one from here would let it reach twice
        // the age any displayed figure is ever supposed to have.
        None => configured_secs.saturating_sub(reading_age_secs),
    };
    secs.max(MIN_POLL_SECS)
}

/// Whether the opening poll of this process would only re-ask a question the
/// previous one already has an answer to.
///
/// This is the remaining half of "app restarts must not cost usage requests".
/// The first half was a launch firing *two* requests; this is the one every
/// launch still fires. It matters because restarts here are not rare events: a
/// deploy is a restart, and a working session can produce a dozen, which is what
/// a rate limiter sees as a dozen requests in ten minutes however idle the app is.
///
/// The test is simply whether the stored reading is younger than the interval a
/// running app would have waited anyway. If it is, polling now is asking sooner
/// than the configured cadence — the exact thing the cadence exists to prevent —
/// and the sample already on disk is no staler than what a running instance
/// would be showing at this moment.
///
/// A negative age (a sample stamped in the future, from a clock change) is not
/// fresh: it is unreadable, so it does not get to suppress a real poll.
fn opening_poll_is_redundant(sample_age_ms: i64, interval_secs: u64) -> bool {
    sample_age_ms >= 0 && sample_age_ms < interval_secs as i64 * 1000
}

/// Never wake before a deadline the endpoint set, whatever the cadence says.
///
/// Without this the two mechanisms fight, and the fight is visible in the log: a
/// blocked poller cannot refresh its reading, the reading therefore ages without
/// bound, and `next_poll_secs`' age subtraction drives the cadence down to
/// [`MIN_POLL_SECS`] — so the loop wakes every minute for the length of a
/// 40-minute refusal to run a check it already knows the answer to. No request
/// goes out, so it costs nothing on the wire, which is exactly why it would have
/// gone unnoticed. Scheduling from the reading's age only makes sense while
/// refreshing that reading is permitted.
///
/// Takes the later of the two: a reset alignment further out than the deadline
/// still wins, since the deadline is a floor on when we may ask, not a request to
/// ask the moment it lapses.
fn sleep_secs_honouring_block(scheduled_secs: u64, blocked_until: Option<i64>, now_ms: i64) -> u64 {
    match blocked_until.filter(|until| *until > now_ms) {
        Some(until) => scheduled_secs.max(((until - now_ms) as u64).div_ceil(1000)),
        None => scheduled_secs,
    }
}

/// What `poll_once` has to show when it cannot take a reading of its own: the
/// reading held in memory where there is one, else the stored sample, which
/// a restart leaves as the only copy.
enum Shown {
    Held(UsageLimits),
    Replayed(UsageLimits),
    Nothing,
}

impl Shown {
    fn reading(self) -> Option<UsageLimits> {
        match self {
            Shown::Held(r) | Shown::Replayed(r) => Some(r),
            Shown::Nothing => None,
        }
    }
}

/// The one rule for when the stored sample stands in for the held snapshot,
/// replayed under `status`, which is the only thing its callers disagree on.
fn held_or_replayed(held: UsageLimits, cache: Option<&UsageCacheStore>, status: UsageStatus) -> Shown {
    if held.has_reading() {
        return Shown::Held(held);
    }
    match cache.and_then(|c| c.replay(status)) {
        Some(r) => Shown::Replayed(r),
        None => Shown::Nothing,
    }
}

/// Returns the seconds the loop must sleep in place of its own schedule, or
/// `None` to schedule as usual. Only a reading held without credentials
/// answers one: a peer's until it turns stale (see
/// [`held_peer_reading_sleep_secs`]), this machine's own a full interval.
async fn poll_once(app: &AppHandle, client: &reqwest::Client) -> Option<u64> {
    let state = app.try_state::<UsageLimitsState>()?;
    let cache = app.try_state::<UsageCacheStore>();
    let now = now_ms();

    // The endpoint told us when to come back; asking sooner is what turned a
    // ~14-minute wait into hours of refusals, because a 10-minute poll re-asks
    // before every window expires. The deadline is on disk, so a restart -- and
    // every deploy is one -- cannot reset it.
    if let Some(cache) = cache.as_ref() {
        if let Some(until) = cache.blocked_until(now) {
            tracing::debug!(in_ms = until - now, "usage poll skipped; the endpoint asked to be left alone");
            // Replay before returning, or the one situation this whole file
            // exists for is the one it does not cover: restarted (every deploy
            // is a restart) while the endpoint is refusing. Nothing else
            // replays at startup -- the failure branch below does it, and a
            // skipped poll never reaches it -- so without this the bars sit at
            // `--%` for the length of the block, which is exactly the "broken
            // feature" look the stored sample was added to remove.
            //
            // Only when there is nothing to show. A poll that has already
            // succeeded this run holds a fresher reading than the file does,
            // and `replay` reports `NetworkError`, so overwriting would
            // downgrade a good snapshot on a later skip.
            if let Shown::Replayed(stale) = held_or_replayed(state.snapshot(), Some(cache.inner()), UsageStatus::NetworkError) {
                tracing::debug!(age_ms = now - stale.updated, "replaying the stored usage sample while blocked");
                state.replace(stale);
                emit_usage_limits_updated(app);
            }
            // Stamp the attempt even though nothing was sent. `request_refresh`
            // reads a missing stamp as "the opening poll is about to cover this"
            // and refuses -- true on a cold start, false here, where polls have
            // been running and skipping for as long as the deadline lasts. Left
            // unstamped, the user cannot force a refresh even after the deadline
            // lapses, and the log line explaining the refusal is itself wrong.
            state.mark_poll_attempt();
            return None;
        }
    }

    // A restart must not re-ask a question the last run already answered.
    // Every deploy is a restart and a working session makes a dozen, so the
    // one-request-per-launch this skips is not a rounding error: it is what a
    // rate limiter sees as a dozen requests in ten minutes from an app that was
    // idle throughout, and it is how this endpoint was tripped on 2026-09-11.
    //
    // Replayed as `Ok` rather than as stale, because it is not stale: it is
    // younger than the interval, which is the most any figure on screen ever is.
    // The attempt is stamped so `request_refresh` measures against this cycle --
    // unstamped, its cold-start branch would refuse a user-triggered refresh on
    // the grounds that an opening poll is coming, and none is.
    if !state.has_polled() {
        if let Some(cache) = cache.as_ref() {
            let interval = poll_interval_seconds(app);
            if let Some(recent) = cache.replay(UsageStatus::Ok) {
                if opening_poll_is_redundant(now - recent.updated, interval) {
                    tracing::debug!(
                        age_ms = now - recent.updated,
                        interval_secs = interval,
                        "opening poll skipped; the stored reading is younger than the interval"
                    );
                    state.replace(recent);
                    state.mark_poll_attempt();
                    emit_usage_limits_updated(app);
                    return None;
                }
            }
        }
    }

    state.mark_poll_attempt();
    let previous = state.snapshot();

    // A peer's reading stands in for ours until it is due; polling sooner would
    // re-ask a question another machine has just answered for the same account.
    if let Some(due) = previous.peer_due_at(poll_interval_seconds(app), reset_delay_seconds(app)) {
        if now < due {
            tracing::debug!(device = previous.source.as_deref(), in_ms = due - now, "usage poll skipped; a peer's reading is not due yet");
            return None;
        }
    }

    let token = match read_credentials() {
        Ok(t) => {
            state.saw_expired_last_poll.store(false, Ordering::SeqCst);
            t
        }
        Err(CredsError::Missing | CredsError::Unreadable) => {
            state.saw_expired_last_poll.store(false, Ordering::SeqCst);
            // A machine with no credentials has only the reading it already
            // holds, its own from before a logout or a peer's. After a restart
            // nothing is held yet, and the stored sample stands in.
            let shown = held_or_replayed(previous, cache.as_deref(), UsageStatus::Ok);
            let restored = matches!(shown, Shown::Replayed(_));
            if let Some(held) = shown.reading() {
                let interval = poll_interval_seconds(app);
                // Its own reading stays on screen as `Unavailable`, the one
                // status that tells the user to sign in; `NetworkError` would
                // blame the endpoint for as long as the login stays missing.
                // Nothing on this machine refreshes it before a sign-in, so it
                // is checked for one each interval.
                if held.source.is_none() {
                    if held.status != UsageStatus::Unavailable {
                        state.replace(UsageLimits { status: UsageStatus::Unavailable, ..held });
                        emit_usage_limits_updated(app);
                    }
                    return Some(interval.max(MIN_POLL_SECS));
                }
                // A peer can go quiet for an hour (a 429's Retry-After), so its
                // reading is called stale only once it is older than a regular
                // poll would ever leave it: a reading falls due early ahead of a
                // window reset, and is not stale for that.
                let age_ms = now - held.updated;
                let status = if peer_reading_is_stale(age_ms, interval) { UsageStatus::NetworkError } else { held.status };
                if restored || status != held.status {
                    state.replace(UsageLimits { status, ..held });
                    emit_usage_limits_updated(app);
                }
                return Some(held_peer_reading_sleep_secs(age_ms, interval));
            }
            state.replace(UsageLimits {
                five_hour: None,
                seven_day: None,
                status: UsageStatus::Unavailable,
                updated: now,
                source: None,
            });
            emit_usage_limits_updated(app);
            return None;
        }
        Err(CredsError::Expired) => {
            // Defer the first expired sighting to give Claude Code a poll
            // cycle to refresh on its own — avoids racing the rotating
            // refresh_token. Exception: on cold start (no successful poll
            // ever) refresh immediately — the user just launched and we
            // can't make them stare at empty bars for a full poll cycle.
            let was_expired_last = state
                .saw_expired_last_poll
                .swap(true, Ordering::SeqCst);
            let is_cold_start = previous.updated == 0;
            if !was_expired_last && !is_cold_start {
                // Steady-state defer: keep the previous snapshot visible
                // (no replace, no emit) so the user sees no transient
                // disturbance. Next poll will refresh ourselves if CC
                // hasn't done so by then.
                tracing::debug!(
                    "token expired; deferring refresh, keeping previous snapshot"
                );
                return None;
            }
            // Either cold start, or this is the second consecutive expired
            // poll. Hit the OAuth endpoint with the stored refresh_token.
            // On failure fall through to AuthExpired so the user knows.
            match try_refresh_token(&state, client).await {
                Some(t) => {
                    state.saw_expired_last_poll.store(false, Ordering::SeqCst);
                    t
                }
                None => {
                    state.replace(UsageLimits {
                        five_hour: None,
                        seven_day: None,
                        status: UsageStatus::AuthExpired,
                        updated: now,
                        source: None,
                    });
                    emit_usage_limits_updated(app);
                    return None;
                }
            }
        }
    };

    let mut result = fetch_usage(client, &token).await;
    if matches!(result, Err(PollError::Auth(_))) {
        // Server rejected even though our local expiresAt said the token
        // was fresh — try a forced refresh and retry once.
        if let Some(new_token) = try_refresh_token(&state, client).await {
            result = fetch_usage(client, &new_token).await;
        }
    }

    match result {
        Ok(usage) => {
            tracing::debug!(
                five_hour_raw = ?usage.five_hour.as_ref().map(|b| b.utilization),
                seven_day_raw = ?usage.seven_day.as_ref().map(|b| b.utilization),
                "usage poll success"
            );
            if let Some(history) = app.try_state::<UsageHistoryStore>() {
                history.append(&to_history_record(&usage, now));
            }
            let fresh = UsageLimits {
                five_hour: usage.five_hour.map(to_bucket),
                seven_day: usage.seven_day.map(to_bucket),
                status: UsageStatus::Ok,
                updated: now,
                source: None,
            };
            if let Some(cache) = cache.as_ref() {
                cache.store_sample(&fresh);
            }
            state.replace(fresh);
            emit_usage_limits_updated(app);
            // Push now rather than at the next heartbeat, so a peer has this
            // reading well inside `PEER_READING_MARGIN_MS` and skips its own poll.
            crate::sync::poke(app);
        }
        Err(err) => {
            let status = match err {
                PollError::Auth(_) => UsageStatus::AuthExpired,
                _ => UsageStatus::NetworkError,
            };
            tracing::warn!(?err, "usage limits poll failed");
            // Keep last-known buckets visible on transient failures; the
            // tooltip's "updated Ns ago" carries the staleness signal.
            if let (Some(cache), PollError::HttpStatus(_, _, Some(secs))) = (cache.as_ref(), &err) {
                if let Some(until) = cache.block_for(*secs, now) {
                    tracing::warn!(retry_after_s = secs, in_ms = until - now, "usage endpoint asked to be left alone");
                }
            }
            // A restart leaves no in-memory predecessor, so without the stored
            // sample the bars collapse to `--%` -- which is what made a rate
            // limit look like a broken feature. Replay the last real reading
            // with its own age instead; `updated` is what the UI renders as
            // "as of N ago".
            let prev = held_or_replayed(previous, cache.as_deref(), UsageStatus::NetworkError).reading();
            let keep_prev = matches!(status, UsageStatus::NetworkError) && prev.is_some();
            let prev = prev.unwrap_or_else(UsageLimits::empty);
            state.replace(UsageLimits {
                five_hour: if keep_prev { prev.five_hour.clone() } else { None },
                seven_day: if keep_prev { prev.seven_day.clone() } else { None },
                status,
                updated: if keep_prev { prev.updated } else { now },
                source: if keep_prev { prev.source.clone() } else { None },
            });
            emit_usage_limits_updated(app);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    // Both serve the credentials-path tests only, which are gated the same way
    // because macOS reads those credentials from the Keychain instead. Gated
    // rather than `allow`ed so the import carries the same condition its users do.
    #[cfg(not(target_os = "macos"))]
    use std::io::Write;
    #[cfg(not(target_os = "macos"))]
    use std::sync::{Mutex, OnceLock};

    const NOW: i64 = 1_000_000_000_000;
    const HOUR: i64 = 3_600_000;

    #[test]
    fn a_live_deadline_outranks_the_cadence() {
        // Caught in production 2026-09-11: while blocked, the reading cannot be
        // refreshed, so its age runs away and the age-aware cadence collapses to
        // the floor -- the loop woke every 60s for a 40-minute refusal.
        let collapsed = next_poll_secs(600, 120, None, None, NOW, 6_000);
        assert_eq!(collapsed, MIN_POLL_SECS, "the age subtraction does bottom out");
        assert_eq!(
            sleep_secs_honouring_block(collapsed, Some(NOW + 40 * 60_000), NOW),
            40 * 60,
            "but the deadline decides, so there is exactly one wake"
        );
    }

    #[test]
    fn a_lapsed_or_absent_deadline_changes_nothing() {
        assert_eq!(sleep_secs_honouring_block(600, None, NOW), 600);
        assert_eq!(sleep_secs_honouring_block(600, Some(NOW - 1), NOW), 600);
        // A deadline nearer than the cadence is a floor on asking, not a demand
        // to ask the moment it lapses.
        assert_eq!(sleep_secs_honouring_block(600, Some(NOW + 30_000), NOW), 600);
    }

    #[test]
    fn a_reading_already_part_way_through_its_interval_is_re_polled_sooner() {
        // Steady state is unchanged: a poll that just succeeded leaves a reading
        // seconds old, so the next one is a full interval away.
        assert_eq!(next_poll_secs(600, 120, None, None, NOW, 0), 600);
        // But a replayed sample is already 7 minutes into its 10-minute life, so
        // waiting another 10 would show a 17-minute-old figure -- older than any
        // running instance ever shows.
        assert_eq!(next_poll_secs(600, 120, None, None, NOW, 420), 180);
        // The floor still holds against a reading older than the interval.
        assert_eq!(next_poll_secs(600, 120, None, None, NOW, 5_000), MIN_POLL_SECS);
    }

    #[test]
    fn an_imminent_reset_still_outranks_the_readings_age() {
        // The reset window is measured against the FULL interval, so shortening
        // the cadence must not stop a reset 9 minutes out from taking over --
        // otherwise a stale reading would quietly disable reset alignment.
        let secs = next_poll_secs(600, 120, Some(NOW + 540_000), None, NOW, 420);
        assert_eq!(secs, 660, "aligned to reset_delay after the reset, not to the shortened cadence");
    }

    #[test]
    fn a_sample_younger_than_the_interval_makes_the_opening_poll_redundant() {
        // The whole point: a deploy restarts the app, and the reading the last
        // process stored is no staler than what it would still be displaying.
        assert!(opening_poll_is_redundant(30_000, 600));
        assert!(opening_poll_is_redundant(599_999, 600));
        // One interval old is exactly when a running app would have re-asked.
        assert!(!opening_poll_is_redundant(600_000, 600));
        assert!(!opening_poll_is_redundant(4 * HOUR, 600));
    }

    #[test]
    fn a_sample_from_the_future_never_suppresses_a_poll() {
        // A clock change can stamp a sample ahead of now. That reading cannot be
        // aged, so it does not get to stand in for a real request -- erring
        // toward one extra poll rather than toward bars frozen until the clock
        // catches up.
        assert!(!opening_poll_is_redundant(-1, 600));
        assert!(!opening_poll_is_redundant(-(4 * HOUR), 600));
    }

    #[test]
    fn next_poll_uses_interval_when_no_reset_is_near() {
        // Both resets are more than one interval away → plain configured cadence.
        let secs = next_poll_secs(600, 120, Some(NOW + 5 * HOUR), Some(NOW + 7 * 24 * HOUR), NOW, 0);
        assert_eq!(secs, 600);
    }

    #[test]
    fn next_poll_aligns_to_reset_plus_delay_within_interval() {
        // 5h reset 5 min out (< 10-min interval) → poll 120s after it (300+120),
        // skipping the regular tick.
        let secs = next_poll_secs(600, 120, Some(NOW + 300_000), Some(NOW + 7 * 24 * HOUR), NOW, 0);
        assert_eq!(secs, 420);
    }

    #[test]
    fn next_poll_can_exceed_interval_to_skip_the_pre_reset_poll() {
        // Reset 9 min out (still within the 10-min interval): aiming for reset+2min
        // = 11 min means one longer sleep that skips the regular 10-min poll, so the
        // two don't fire close together and trip a 429.
        let secs = next_poll_secs(600, 120, Some(NOW + 540_000), None, NOW, 0);
        assert_eq!(secs, 660);
    }

    #[test]
    fn next_poll_retries_at_floor_after_a_reset_passed() {
        // Reset passed by more than the delay (target in the past) → floor to
        // MIN_POLL_SECS, re-polling once a minute until the fresh window lands.
        let secs = next_poll_secs(600, 120, Some(NOW - 200_000), None, NOW, 0);
        assert_eq!(secs, MIN_POLL_SECS);
    }

    #[test]
    fn next_poll_picks_the_soonest_near_reset() {
        // 7d reset also happens to be near; the sooner one (5h) drives the schedule.
        let secs = next_poll_secs(600, 120, Some(NOW + 480_000), Some(NOW + 120_000), NOW, 0);
        assert_eq!(secs, 240, "aligns to the sooner 2-min reset (+120s delay)");
    }

    /// Serializes tests that override the per-platform credentials env var
    /// (`USERPROFILE` on Windows, `HOME` elsewhere) — cargo test runs them in
    /// parallel by default and a global env var is shared across threads.
    /// macOS path goes through the Keychain, so credentials path tests are
    /// already gated `#[cfg(not(target_os = "macos"))]`.
    #[cfg(not(target_os = "macos"))]
    fn cred_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static M: OnceLock<Mutex<()>> = OnceLock::new();
        // Poison the lock if a prior test panicked; we still want to run.
        match M.get_or_init(|| Mutex::new(())).lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    const HOME_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

    /// Point credentials resolution at a test-owned `<temp>/.claude/`. Returns
    /// `(temp_root, credentials_path, restore_guard)` — drop the guard to put
    /// the env var back. Caller must hold [`cred_test_lock`].
    #[cfg(not(target_os = "macos"))]
    fn override_credentials_home(tag: &str) -> (PathBuf, PathBuf, EnvVarGuard) {
        let temp = std::env::temp_dir().join(format!(
            "claude_code_dashboard_usage_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(temp.join(".claude")).unwrap();
        let prior = std::env::var(HOME_VAR).ok();
        // SAFETY: tests serialized via cred_test_lock() ensure no concurrent reads.
        unsafe { std::env::set_var(HOME_VAR, &temp) };
        let creds = temp.join(".claude").join(".credentials.json");
        (
            temp.clone(),
            creds,
            EnvVarGuard {
                key: HOME_VAR,
                prior,
                cleanup: Some(temp),
            },
        )
    }

    #[cfg(not(target_os = "macos"))]
    struct EnvVarGuard {
        key: &'static str,
        prior: Option<String>,
        cleanup: Option<PathBuf>,
    }

    #[cfg(not(target_os = "macos"))]
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: tests serialized via cred_test_lock() ensure no concurrent reads.
            unsafe {
                match self.prior.take() {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
            if let Some(p) = self.cleanup.take() {
                let _ = std::fs::remove_dir_all(p);
            }
        }
    }

    #[test]
    fn parses_happy_credentials() {
        let bytes = br#"{
            "claudeAiOauth": {
                "accessToken": "sk-xxx",
                "refreshToken": "r",
                "expiresAt": 9999999999999
            }
        }"#;
        let w: OauthWrapper = serde_json::from_slice(bytes).unwrap();
        let creds = w.claude_ai_oauth.unwrap();
        assert_eq!(creds.access_token.as_deref(), Some("sk-xxx"));
        assert_eq!(creds.expires_at, Some(9999999999999));
    }

    #[test]
    fn tolerates_missing_oauth_block() {
        let bytes = br#"{"otherField": 1}"#;
        let w: OauthWrapper = serde_json::from_slice(bytes).unwrap();
        assert!(w.claude_ai_oauth.is_none());
    }

    #[test]
    fn retry_after_takes_either_form_and_rejects_useless_values() {
        assert_eq!(parse_retry_after("832"), Some(832), "delta-seconds, as this route sent");
        assert_eq!(parse_retry_after("  60 "), Some(60));
        // Captured in the wild on this route beside a 429 that kept refusing.
        assert_eq!(parse_retry_after("0"), None, "zero is not an instruction to retry now");
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(parse_retry_after(""), None);
        // An HTTP-date already past says nothing either.
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        let future = chrono::Utc::now() + chrono::Duration::seconds(300);
        let got = parse_retry_after(&future.to_rfc2822()).expect("a future date parses");
        assert!((295..=300).contains(&got), "got {got}");
    }

    #[test]
    fn refresh_is_denied_before_the_opening_poll() {
        // The poller polls at the top of its loop, so a mount-time refresh that
        // arrives first is asking for a poll that is already happening. Waking it
        // parked a `Notify` permit that was redeemed the moment the opening poll
        // returned, producing two requests in the same second on every launch --
        // the doubled log lines that tripped the endpoint's rate limiter.
        let state = UsageLimitsState::new();
        assert!(!state.request_refresh());
    }

    #[test]
    fn request_refresh_respects_min_poll_floor() {
        let state = UsageLimitsState::new();

        state.mark_poll_attempt();
        assert!(!state.request_refresh(), "an attempt just now is inside the floor");

        *state.last_poll_attempt.lock().unwrap() =
            Some(Instant::now() - Duration::from_secs(MIN_POLL_SECS + 1));
        assert!(state.request_refresh(), "past the floor, the poller is woken");
    }

    fn reading(updated: i64, five_reset: Option<i64>, source: Option<&str>) -> UsageLimits {
        UsageLimits {
            five_hour: Some(LimitBucket { utilization: 0.4, resets_at: five_reset }),
            seven_day: None,
            status: UsageStatus::Ok,
            updated,
            source: source.map(str::to_string),
        }
    }

    #[test]
    fn a_reading_without_the_5h_bucket_means_the_plan_has_no_5h_limit() {
        let mut seven_only = reading(NOW, None, None);
        seven_only.seven_day = seven_only.five_hour.take();
        assert_eq!(seven_only.five_hour_limit(), Some(false));
        assert_eq!(reading(NOW, None, None).five_hour_limit(), Some(true));
        assert_eq!(UsageLimits::empty().five_hour_limit(), None, "no reading says nothing about the plan");
    }

    #[test]
    fn a_snapshot_with_no_reading_keeps_the_plans_5h_fact() {
        let state = UsageLimitsState::new();
        assert_eq!(state.five_hour_limit(), None);
        let mut seven_only = reading(NOW, None, None);
        seven_only.seven_day = seven_only.five_hour.take();
        state.replace(seven_only);
        assert_eq!(state.five_hour_limit(), Some(false));
        // An expired token replaces the snapshot with no buckets at all.
        state.replace(UsageLimits { five_hour: None, seven_day: None, status: UsageStatus::AuthExpired, updated: NOW + 1, source: None });
        assert_eq!(state.five_hour_limit(), Some(false));
        state.replace(reading(NOW + 2, None, None));
        assert_eq!(state.five_hour_limit(), Some(true), "a 5h bucket seen again restores it");
    }

    #[test]
    fn a_peer_reading_falls_due_one_margin_after_its_owner_would_poll() {
        let due = peer_reading_due_at(600, 30, &reading(NOW, None, Some("AIR")));
        assert_eq!(due, NOW + 600_000 + PEER_READING_MARGIN_MS);
    }

    #[test]
    fn a_peer_reading_taken_before_a_reset_falls_due_just_after_it() {
        let reset = NOW + 5 * 60_000;
        let due = peer_reading_due_at(600, 30, &reading(NOW, Some(reset), Some("AIR")));
        assert_eq!(due, reset + 30_000 + PEER_READING_MARGIN_MS);
    }

    #[test]
    fn the_owner_polling_a_tick_late_still_beats_the_peer() {
        // The owner's poll deferred one tick for an expired token, plus the
        // refresh, the fetch and the push, must land before a peer takes over.
        let owner_late_poll = NOW + 600_000 + MIN_POLL_SECS as i64 * 1000;
        let push_allowance = 30_000;
        let due = peer_reading_due_at(600, 30, &reading(NOW, None, Some("AIR")));
        assert!(due > owner_late_poll + push_allowance);
    }

    #[test]
    fn a_peer_reading_turns_stale_only_past_the_interval_and_margin() {
        let limit = 600_000 + PEER_READING_MARGIN_MS;
        assert!(!peer_reading_is_stale(6 * 60_000, 600), "due early before a reset is not stale");
        assert!(!peer_reading_is_stale(limit, 600));
        assert!(peer_reading_is_stale(limit + 1, 600));
    }

    #[test]
    fn a_held_peer_reading_wakes_once_stale_then_each_interval() {
        let limit = 600_000 + PEER_READING_MARGIN_MS;
        assert_eq!(held_peer_reading_sleep_secs(limit - 300_000, 600), 301, "wakes just past the stale threshold");
        assert_eq!(held_peer_reading_sleep_secs(limit - 1_000, 600), MIN_POLL_SECS);
        assert!(peer_reading_is_stale(limit - 300_000 + 301_000, 600));
        assert_eq!(held_peer_reading_sleep_secs(limit + 1, 600), 600, "a stale reading sleeps a full interval");
        assert_eq!(held_peer_reading_sleep_secs(10 * HOUR, 600), 600);
    }

    #[test]
    fn a_peer_reading_replaces_only_an_older_one() {
        let state = UsageLimitsState::new();
        assert!(state.replace_with_peer_reading(reading(NOW - HOUR, None, Some("AIR"))), "an empty snapshot takes any reading");
        state.replace(reading(NOW, None, None));
        assert!(!state.replace_with_peer_reading(reading(NOW - 1, None, Some("AIR"))), "an older peer reading must not cover our newer poll");
        assert!(!state.replace_with_peer_reading(reading(NOW, None, Some("AIR"))), "the same instant is not newer");
        assert!(state.replace_with_peer_reading(reading(NOW + 1, None, Some("AIR"))));
        assert_eq!(state.snapshot().source.as_deref(), Some("AIR"));
    }

    #[test]
    fn a_peer_reading_replaces_a_snapshot_holding_no_buckets() {
        // An expired token or missing credentials leaves no buckets and stamps
        // `updated` with the failed attempt, which is not a reading at all.
        let state = UsageLimitsState::new();
        state.replace(UsageLimits { five_hour: None, seven_day: None, status: UsageStatus::AuthExpired, updated: NOW, source: None });
        assert!(state.replace_with_peer_reading(reading(NOW - 60_000, None, Some("AIR"))));
    }

    #[test]
    fn a_frozen_updated_does_not_open_the_gate() {
        // A transient failure keeps the previous buckets and deliberately leaves
        // `updated` at the last *reading*, so it ages without bound while the
        // endpoint is unhappy. The old gate read `updated` and therefore granted
        // every request during exactly the stretch it should have been quietest.
        let state = UsageLimitsState::new();
        state.replace(UsageLimits {
            five_hour: None,
            seven_day: None,
            status: UsageStatus::NetworkError,
            updated: now_ms() - 3_600_000,
            source: None,
        });
        state.mark_poll_attempt();
        assert!(!state.request_refresh());
    }

    #[test]
    fn deserializes_usage_response() {
        let bytes = br#"{
            "five_hour":  { "utilization": 0.42, "resets_at": "2026-04-20T22:00:00.000+00:00" },
            "seven_day":  { "utilization": 0.18, "resets_at": "2026-04-25T00:00:00Z" }
        }"#;
        let r: UsageResponse = serde_json::from_slice(bytes).unwrap();
        let fh = r.five_hour.unwrap();
        assert!((fh.utilization - 0.42).abs() < 1e-6);
        let expected = DateTime::parse_from_rfc3339("2026-04-20T22:00:00.000+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(fh.resets_at, Some(expected));

        let sd = r.seven_day.unwrap();
        assert!((sd.utilization - 0.18).abs() < 1e-6);
    }

    #[test]
    fn tolerates_null_resets_at() {
        // Anthropic returns resets_at: null for buckets that have no active
        // window (typically utilization 0). The whole response must still parse.
        let bytes = br#"{
            "five_hour": { "utilization": 0.0, "resets_at": null },
            "seven_day": { "utilization": 79.0, "resets_at": "2026-04-23T20:59:59.823528+00:00" }
        }"#;
        let r: UsageResponse = serde_json::from_slice(bytes).unwrap();
        let fh = r.five_hour.unwrap();
        assert_eq!(fh.utilization, 0.0);
        assert!(fh.resets_at.is_none());
        let sd = r.seven_day.unwrap();
        assert!(sd.resets_at.is_some());

        let fh_bucket = to_bucket(fh);
        assert!(fh_bucket.resets_at.is_none());
    }

    #[test]
    fn to_bucket_rescales_percentage_scale() {
        let wire = UsageBucketWire {
            utilization: 42.0,
            resets_at: Some(Utc::now()),
        };
        let b = to_bucket(wire);
        assert!((b.utilization - 0.42).abs() < 1e-6);
    }

    #[test]
    fn to_bucket_handles_low_percentages() {
        // Regression: a raw value of 1.0 means 1%, not 100%. The old
        // "fraction vs percentage" heuristic mistook this for a fraction.
        let wire = UsageBucketWire { utilization: 1.0, resets_at: None };
        let b = to_bucket(wire);
        assert!((b.utilization - 0.01).abs() < 1e-6);
    }

    #[test]
    fn to_history_record_keeps_raw_percentages() {
        let resets = DateTime::parse_from_rfc3339("2026-04-20T22:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let usage = UsageResponse {
            five_hour: Some(UsageBucketWire {
                utilization: 42.5,
                resets_at: Some(resets),
            }),
            seven_day: None,
        };
        let rec = to_history_record(&usage, 1234);
        assert_eq!(rec.ts, 1234);
        assert_eq!(rec.five_hour_pct, Some(42.5));
        assert_eq!(rec.five_hour_resets_at, Some(resets.timestamp_millis()));
        assert_eq!(rec.seven_day_pct, None);
        assert_eq!(rec.seven_day_resets_at, None);
    }

    #[test]
    fn to_bucket_clamps_out_of_range() {
        let wire = UsageBucketWire {
            utilization: 150.0,
            resets_at: Some(Utc::now()),
        };
        let b = to_bucket(wire);
        assert!((b.utilization - 1.0).abs() < 1e-6);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn missing_file_returns_missing() {
        let _g = cred_test_lock();
        let (_temp, _path, _restore) = override_credentials_home("missing");
        assert!(matches!(read_credentials(), Err(CredsError::Missing)));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn expired_token_returns_expired() {
        let _g = cred_test_lock();
        let (_temp, path, _restore) = override_credentials_home("expired");
        let mut f = std::fs::File::create(&path).unwrap();
        write!(
            f,
            r#"{{"claudeAiOauth":{{"accessToken":"x","expiresAt":100}}}}"#
        )
        .unwrap();
        drop(f);
        assert!(matches!(read_credentials(), Err(CredsError::Expired)));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn valid_token_returned() {
        let _g = cred_test_lock();
        let (_temp, path, _restore) = override_credentials_home("valid");
        let mut f = std::fs::File::create(&path).unwrap();
        let future = now_ms() + 60 * 60 * 1000;
        write!(
            f,
            r#"{{"claudeAiOauth":{{"accessToken":"tok","expiresAt":{future}}}}}"#
        )
        .unwrap();
        drop(f);
        assert_eq!(read_credentials().unwrap(), "tok");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn write_credentials_preserves_unrelated_fields() {
        let _g = cred_test_lock();
        let (_temp, path, _restore) = override_credentials_home("write");
        std::fs::write(
            &path,
            r#"{
              "claudeAiOauth": {
                "accessToken": "old",
                "refreshToken": "old_r",
                "expiresAt": 1,
                "scopes": ["a", "b"],
                "subscriptionType": "max"
              },
              "otherTopLevel": 42
            }"#,
        )
        .unwrap();

        write_credentials("new_a", "new_r", 9_999_999_999_999).unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let oauth = written.get("claudeAiOauth").unwrap();
        assert_eq!(oauth.get("accessToken").unwrap(), "new_a");
        assert_eq!(oauth.get("refreshToken").unwrap(), "new_r");
        assert_eq!(oauth.get("expiresAt").unwrap(), 9_999_999_999_999i64);
        // Untouched fields survive.
        assert_eq!(oauth.get("scopes").unwrap(), &serde_json::json!(["a", "b"]));
        assert_eq!(oauth.get("subscriptionType").unwrap(), "max");
        assert_eq!(written.get("otherTopLevel").unwrap(), 42);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn read_refresh_token_extracts_when_present() {
        let _g = cred_test_lock();
        let (_temp, path, _restore) = override_credentials_home("refresh_read");
        std::fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r-123","expiresAt":1}}"#,
        )
        .unwrap();
        assert_eq!(read_refresh_token().as_deref(), Some("r-123"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn blank_token_treated_as_unreadable() {
        let _g = cred_test_lock();
        let (_temp, path, _restore) = override_credentials_home("blank");
        let mut f = std::fs::File::create(&path).unwrap();
        write!(f, r#"{{"claudeAiOauth":{{"accessToken":"  "}}}}"#).unwrap();
        drop(f);
        assert!(matches!(read_credentials(), Err(CredsError::Unreadable)));
    }
}
