---
layout: default
title: Usage and tokens
parent: Design notes
grand_parent: Development
nav_order: 6
---

The usage endpoint refuses frequent callers and reports only percentages, so its readings are cached, shared between machines and kept beside token counts taken from Claude Code's own transcripts. These modules fill the usage bars and the Work intensity window.

## `usage_limits.rs`

Anthropic OAuth usage poller for 5h / 7d rate-limit bars + direct OAuth refresh;
a plan with no 5h limit is recognised by a reading that carries the 7d bucket and no 5h one (`UsageLimits::five_hour_limit`), kept on `UsageLimitsState::five_hour_limit` apart from the snapshot so a failed poll's empty snapshot leaves it standing, and sent to the frontend on `UsageView`, which then shows the 7d bar alone with twice `limit_bar_segments`, and to `notifications::ResetTracker::observe`, which takes each bucket as an `Option` and clears an absent one's tracker, since a missing bucket is a plan change and never a reset transient (that keeps the bucket at 0% with a null `resets_at`), and a tracker kept through it would report a long-gone peak when the limit returned, while `tray::follow_five_hour_limit`, run from `commands::emit_usage_limits_updated`, takes the two 5h items out of the tray badge submenu and moves a 5h badge to the same style on the 7d bucket (`TrayBadge::without_five_hour`);
every check for whether a snapshot holds a reading goes through `UsageLimits::has_reading`, since a missing 5h bucket no longer means no reading;
a peer's reading stands in for a local poll: `sync::fetch_usage_range` hands the newest pulled record to `adopt_peer_reading`, which shows it (stamped with its `source` device, on the peer's clock clamped to now) when it is newer than the reading held and not yet due, and `poll_once` skips while it is not due, `peer_reading_due_at` being the next poll this machine would have made had it taken the reading itself plus `PEER_READING_MARGIN_MS` (3 min, so the owner's poll deferred a tick for an expired token still lands first), so the device that polled keeps the cadence, its new reading pushed at once through a `SyncDirty` poke, and the other polls only once that device goes quiet;
a machine with no credentials of its own (the Mac) cannot poll at all, so `poll_once`'s `CredsError::Missing`/`Unreadable` arm keeps the reading it holds on screen past due (after a restart the one `UsageCacheStore::replay` returns): its own from before a logout marked `Unavailable`, the status whose tooltip asks for a sign-in, checked again each interval, and a peer's marked `NetworkError` only once `peer_reading_is_stale` holds (older than the interval plus `PEER_READING_MARGIN_MS`, so the early due ahead of a window reset does not count), the loop sleeping until then and a full interval after (`held_peer_reading_sleep_secs`), since nothing moves the reading's `updated` and the age-based schedule would otherwise read the credentials every minute;
the reading goes to `UsageCacheStore::store_peer_sample`, which leaves this machine's own `Retry-After` deadline standing since a peer's success says nothing about whether the endpoint has stopped refusing us;
the counters are account-wide, so this assumes every synced device runs one Anthropic account, as the Work intensity union already does;
the poll loop is reset-aware via the pure `next_poll_secs` — when a bucket's `resets_at` (5h or 7d) falls within one poll interval, it skips the regular poll and instead wakes `config.usage_reset_poll_delay_seconds` (default 30) after the reset, so the bar refreshes off its stale pre-reset value promptly instead of up to a full interval later, and the pre-reset poll is skipped so the two don't fire close together and trip the endpoint's aggressive 429;
the delay clears the ±1min `resets_at` jitter + server propagation, and a reset already passed by more than the delay re-polls at the `MIN_POLL_SECS` floor until the fresh window lands.

**Restarts are the thing this endpoint actually punishes**, not the interval: every deploy is a restart and a working session makes a dozen, so a launch that fires even one request makes a dozen requests inside one interval from an app that was idle throughout.
A launch used to fire *two* — `request_refresh` raced the opening poll, and `Notify::notify_one` parks a permit redeemed the instant that poll returns — so `request_refresh` now gates on the last poll *attempt* rather than on the reading's age (which opens wider the longer the endpoint stays unhappy, asking most often exactly when it is refusing), and `poll_once` skips its opening poll outright when the cache holds a reading younger than the interval (`opening_poll_is_redundant`).

Three pure rules carry the scheduling and are tested as such: that one, `next_poll_secs` (which now subtracts the current reading's age from the cadence, so a replayed sample is re-polled on schedule rather than a full interval after being restored — the reset-alignment window still measures against the full interval), and `sleep_secs_honouring_block`, which never wakes before a deadline the endpoint set.
That last one exists because the first two fight without it: a blocked poller cannot refresh its reading, so the age runs away and drives the cadence to the floor — observed waking every 60s for a 40-minute refusal, costing nothing on the wire, which is exactly why it would have gone unnoticed.

The 429 response's own `Retry-After` is read and obeyed; headers must be taken **before** `resp.text()`, which consumes the response and takes the header map with it, and reading them in the wrong order is why this app reported "no Retry-After" for months without ever having looked.

## `usage_cache.rs`

`UsageCacheStore` — the last good reading and the moment the endpoint said to come back, both on disk because both must outlive the process that learned them.
Its own file rather than a `config.json` field for the reason `custom_names.json` has one: deploy overwrites `config.json` from the repo's template, so a deadline written there would be erased by exactly the event it exists to survive.
`replay(status)` takes the status from the caller rather than baking one in, because the same bytes mean different things — stale (`NetworkError`) when replayed during a refusal, and a good reading (`Ok`) when replayed instead of an opening poll it would have duplicated, since it is younger than the interval and that is the most any displayed figure ever is.

`updated` is always when the reading was taken, never now, so the age the UI shows stays honest either way.
A reading another device took is written through `store_peer_sample`, which leaves the deadline standing where `store_sample` clears it, and `replay` returns its `source`, so a peer's reading replayed after a restart keeps the peer margin, and a machine with no credentials shows it at once rather than blanking until a peer pushes again.
A non-positive or absent `Retry-After` means "told us nothing" rather than "retry now", and the backoff is capped so a garbage value cannot disable the bars for as long as the file survives.

**The status is not decoration**: `notifications.rs` seeds its `ResetTracker` from `Ok` readings only, because a sample replayed from before a restart carries a pre-downtime `resets_at` and `peak_pct`, and seeding from it makes the first real poll announce a `limit_reset` for a window that reset while the app was closed.

## `usage_history.rs`

`UsageHistoryStore` — append-only `usage_history.jsonl` in the app data dir, one flat record per successful usage poll with raw API percentages + reset times in epoch ms;
the source of the Work intensity window's quota figures and bar colours — the pure `build_bucket_limit_pct` gives each 10-minute bucket the 7-day percentage in force (the highest sample inside it, else the last sample before it, a sample counting only while its own `seven_day_resets_at` is still ahead of the bucket's start by `RESET_JITTER_MS`, so the carry ends at the reset and a poll landing just after one while still reporting the spent window does not colour the new window's first bucket), the pure `seven_day_resets` lists every weekly reset the samples witnessed (a forward jump of `seven_day_resets_at`, which is the only trace of a scheduled reset after an unused week, or `seven_day_pct` falling to `RESET_FLOOR_PCT` or below from at least `RESET_DROP_PCT` higher, which is the only trace of a mid-window reset, since that keeps its `resets_at`;
sightings within `RESET_JUMP_MS` merge into the earlier one, a record whose `resets_at` moved backwards is a peer still on the old window and is skipped whole, and a reset in a stretch with no samples is not extrapolated), and the pure `build_weekly_quota` rolls it up into each day's share of the 7-day quota (clamped Δ of `seven_day_pct` between consecutive polls, time-weighted across the days an interval spans;
resets are detected by a pct drop, never by `seven_day_resets_at`, which jitters ±1min without an actual reset — see the `usage_five_hour_resets_at_jitter` memory).

The `five_hour_pct` half of this file no longer drives anything drawn: it fed the removed percent chart's 10-min intensity bars, whose `GAP_THRESHOLD_MS` gap exclusion went with them.

## `remote_usage.rs`

`RemoteUsageStore` — disk persistence for remote-device usage-limit samples, one file per device under `remote_usage/`;
peers advertise a `usage_tip` on each push and this device pulls the records above what it holds (`GET /api/sync/usage?since=`, range-selected by the pure `sync::usage_since`; `RemoteUsageStore::newest_ts` supplies the `since`, derived from the stored records so it can't drift), `fetch_usage_range` merges them in, and `commands::merged_usage_records` unions every device's records into the Work intensity window's quota figures — the account-wide 5h/7d counter means a peer's polls fill the windows this device's app was closed (`get_intensity_week`/`_weeks` build from the union, not just local).

A merge re-emits `usage_limits_updated` so an open intensity window re-fetches live.
Mirrors `remote_history.rs`.

## `token_history.rs`

`TokenHistoryStore` — append-only `token_history.jsonl`, one record per Claude API response keyed by `message.id`, carrying the four token components separately plus a per-device append `seq`; what the Work intensity chart plots, added as a second unit beside the percentage series and left as the only one once that series proved to be the plan's quota rather than the work: it breaks across a tier change (Max 5x → 20x on 2026-08-27) with no way to recover the past, only percentages having been stored.

Three invariants: (a) **components are never pre-weighted at write time** — which ones count as work is a display decision (`TokenRecord::work_tokens` = input + cache_creation + output; `cache_read` is stored but excluded, being 97.1% of the raw sum and a proxy for conversation length, correlating with the account 5h counter at ρ=0.44 vs 0.80 for the chosen combination) and the source self-deletes in ~30 days, so collapsing it early would repeat exactly the mistake above;
(b) **`reduce_by_id` takes the max per field per id, applied at every read** — Claude Code writes one transcript line per *content block*, each repeating the whole usage object (54.98% duplicate ids measured; naive summing inflates totals 2.03x), and max-per-field is idempotent/commutative/associative, which is what makes a re-scan, a late fan-out line, an out-of-order pull and an overlapping range all harmless by construction rather than by discipline;
(c) **`seq` is the transport clock and `ts` the event clock** — `seq` starts at 1 so 0 is an unambiguous "nothing held" watermark.

The pure `build_token_week_chart` is a plain histogram (point events, no interval deltas, so no reset clamp and no gap exclusion) with `has_data` meaning "inside the range we hold records for", which runs from the oldest record to the newer of the newest record and the start of this machine's latest complete transcript scan (`token_scan::ScanClock`), so recent idle reads idle rather than unknown — transcripts are written by Claude Code itself, so unlike the usage poller a closed dashboard loses nothing and hatching those buckets would hide data we have.

No reference line at all: a rolling median of the user's own history drifts 2.1x across four weeks with no behaviour change, so it would read as absolute while moving; instead `config.intensity_axis_max_tokens` is a *stated* half-height reference (default 1M).

## `token_scan.rs`

60s tree scan of `~/.claude/projects/**/*.jsonl` with a per-file byte cursor in `token_scan_cursor.json`, feeding the store. Deliberately *not* an extension of `log_watcher`, which tails one hook-supplied `transcript_path` per chat_id and so never opens `<session>/subagents/**.jsonl` — 616 of 660 files carrying 55.5% of all output tokens — and whose extraction is first-wins, sidechain-blind and has no `output_tokens` field because it feeds the context gauge.
Resolves the root from `CLAUDE_CONFIG_DIR` else `$HOME/.claude`; the env var is real (it is in the 2.1.238 binary) but a GUI app on macOS inherits no shell profile, so the fallback is the live path — hence the resolved root and file count are logged every pass and a zero-file pass warns rather than passing silently.

A pass that read every transcript to its end and stored what it found stamps its *start* on the managed `ScanClock` (in memory only; a pass cut short by `MAX_RECORDS_PER_PASS` does not), which `build_token_week_chart` reads as the point up to which this machine's work is fully recorded.
Logged `token_scan`.

## `remote_tokens.rs`

`RemoteTokenStore` — per-device token records under `remote_tokens/`, mirroring `remote_usage.rs` and differing in exactly one place: **acceptance gates on `seq`, never `ts`**.
`remote_usage` can gate on `ts > held_max` only because a single sequential poller emits strictly increasing timestamps; token records violate that in ordinary operation — concurrent session tails append in scan order, a fan-out revision re-appends an older `ts`, and the historical import writes weeks below the current max — and under a `ts` gate each is dropped with no branch, no counter and no log, invisibly, since a missing bucket looks exactly like an idle one.

`sync.rs` advertises `token_tip` (`serde(default)`, so a peer on an older build parses and contributes nothing) and serves `GET /api/sync/tokens?since=`; `commands::merged_token_records` unions local + every peer *before* reducing, since one `message.id` can arrive from two devices.
