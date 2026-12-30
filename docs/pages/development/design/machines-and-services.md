---
layout: default
title: Other machines and services
parent: Design notes
grand_parent: Development
nav_order: 5
---

The dashboards on two machines show each other's sessions and carry messages between their agents. These modules decide what crosses the network and how far each side may believe the other, and handle the local programs and dev servers the dashboard works with.

## `sync.rs`

Multi-device session sync — single-writer model, **push notifies / pull moves content**: each device pushes a full metadata snapshot of its *local* sessions to `config.sync.peers` (debounced 300ms via the `SyncDirty` Notify, poked through `sync::poke` by `emit_sessions_updated`, a fresh usage reading, a project rename and a dev server announced or forgotten, plus a 30s heartbeat) with each session's dialog reduced to a `dialog_tip` and the usage timeline to a `usage_tip` — no content on the wire.
One judgment rides the push outright rather than as a tip, and it is the exception that proves the rule: `SessionSync::attended`, whether the sender's own user has read that finished row (see [Attention](attention#the-verdict-on-the-sync-push) for why a tip cannot work here).

The dev servers announced here that carry a row ride it whole as well (`SyncPush::dev_servers`, `serde(default)`), only those whose port still answered here, since a peer cannot check a port on this machine; `post_sync` hands each device's list to `DevServers::set_remote`, which replaces it wholesale (see `dev_servers.rs`).
A synced row's id is minted and split only through `sync::namespaced_id`/`sync::raw_id`, the latter splitting by the device already known because a device name may hold a `/`.
The receiver compares each tip against what it actually holds and pulls the difference itself (`GET /api/sync/dialog?id=&since=`, `GET /api/sync/usage?since=`), merging via `sync::merge_synced_dialog` / `RemoteUsageStore::merge_device`.

### Merging pulled dialogs

The receive path has its own merge rather than the watcher's `state::merge_dialog_entries`, because the two answer different questions: the watcher re-reads a file and must decide whether an entry is one it has already seen, while a pulled entry carries the timestamp its origin stamped, so `(role, timestamp, text)` identifies it and nothing has to be inferred.

Two of the watcher's rules are actively wrong here — it skips a user entry whose text repeats the dialog's tail, which on the wire is indistinguishable from the user genuinely sending the same prompt twice in a row and loses an entry sitting *below* this device's newest timestamp, the one shape a `since` cannot ask for; and it appends what it decides is new, which is right only while entries arrive upward, where the full catch-up replays a July entry after October.
So a missing entry is inserted at its place in timestamp order (`insert_in_timestamp_order`) and a user entry is taken at face value.

Assistant entries are the exception to that identity, being the only ones the origin rewrites: the watcher replaces a reply in place as the turn streams and the rewrite carries a fresh `now_ms`, so an incoming assistant entry replaces the reply of the turn its timestamp falls into (`state::turn_assistant_at`, the turn rule the watcher's merge applies too) and is inserted only where that turn holds none.

Keyed on the turn rather than on a matching timestamp, since one `log_watcher` batch carries a single `now_ms` and can hold `[Assistant, User, Assistant]` — two replies a millisecond apart in two different turns — and rather than on the dialog's tail, since a stale revision delivered by a slow catch-up after a newer one had already merged would otherwise be inserted as a late arrival, leaving two replies in one turn, a shape no origin writer produces; replacing instead lowers this device's newest timestamp below the advertised tip, so the next push re-pulls the final text.
Both pull paths persist and re-emit only when the merge changed something, the device file being rewritten whole and the emit moving the row's `dialog_rev`, which an open history window answers by refetching the dialog.

That split is the design: change events originate at the sender so *notification* must be pushed (polling a live widget would cost several requests a second), but only the receiver knows what it holds, so *content* is requested.
The sender is therefore stateless — the same body goes to every peer every cycle, a failed push costs only a retry, and the per-peer/per-session watermark that used to track "how far I think you got" is gone.

That watermark was a guess about another device's contents and went stale silently: it was per-peer while the receiver's contiguity check was per-session, so a busy session dragged it past a quiet one's newest held entry and every later delta for the quiet session was discarded (201 such discards in one real log); a discarded delta was acknowledged 204 all the same, so the sender advanced past content that was never stored.
The `since` is now derived from the stored entries at the moment of asking, so it cannot drift, and a dropped fetch self-corrects — nothing recorded that the range arrived, the next push re-advertises the same tip, and it is asked for again.

### Receiving and catching up

Receiver stores into `AppState::remote` — separate from `sessions`, so notifications/persistence/terminal-titles stay remote-blind by construction — with ids namespaced `{device}/{raw_id}` and `origin` stamped; a listener on `sync.listen_port` — bound as narrowly as it can be and guarded twice over — serves both pull routes plus the full-dialog catch-up `commands::open_history` triggers for remote targets (bracketed in `history_loading` events the history window renders as a loading hint).

That catch-up deliberately asks for *everything* rather than the incremental range: a `since` can only ask for what is newer than the newest entry held, so a gap *below* that is unreachable incrementally however it got there, and the merge re-places each entry at its own timestamp rather than duplicating the overlap.

### The listener: gates and bind

Both gates live in one `axum` `middleware::from_fn_with_state` layer (`sync::guard`) ahead of every route, replacing the four per-handler bearer copies so a route added later is covered by construction: the connection's source address must satisfy the pure `sync::source_allowed` for `config::SyncBindScope` (`Tailnet` default = 100.64.0.0/10 + fd7a:115c:a1e0::/48 + loopback, checked after `unmap`ping `::ffff:` so a dual-stack peer isn't silently refused → `403`), *then* the shared token must match under `sync::tokens_match` — an XOR-accumulate with no data-dependent early exit, length folded into the verdict rather than short-circuiting it, which is why neither `subtle` nor `ring` was pulled in (both treat length as public) → `401`.

Source is checked first so an off-tailnet caller never reaches the comparison; rejects log `warn` throttled per source address (`reject_log_due`).
The bind is chosen once at startup by the pure `sync::select_binds` over addresses found by `local_tailnet_addrs` — a `connect` on an unconnected UDP socket to a MagicDNS/ULA target, which resolves the route and pins the source address without sending a packet, rather than `getifaddrs`/`GetAdaptersAddresses` or a new crate — binding each tailnet address *plus* both loopbacks (a narrow bind serves no 127.0.0.1, which the localhost observer-peer test harness needs), one `JoinSet` task per socket over one shared router.

With no tailnet address after a short grace poll (Tailscale and the dashboard both start at login) it degrades to the wildcard, flagged `degraded` on the `BindPlan` so the `warn` can't be forgotten — sync silently never starting is a worse failure than a wide socket the source check still guards.

There is deliberately no live rebind: `bind_scope`/`listen`/`listen_port` are start-only.
A 90s TTL reaper drops silent devices; `resolved_snapshot` is the single local+remote merge point; remote-driven mutations — push ingest, pull merges, TTL reap, dialog catch-up — must emit via `commands::emit_sessions_updated_remote`, which skips the `SyncDirty` poke: a received push poking the pusher echoes the *control signal* even though content can't echo, ping-ponging full snapshots between two devices at the 300ms debounce period.

Stage 3 added the first sync route that writes outside the remote array: `POST /api/sync/message` (`post_message`, registered **above** the guard layer like every other — `guard_covers_every_route` pins the count, which that route moved 4→5, `POST /api/sync/attention` to 6 and `POST /api/sync/attach` to 7), the far half of cross-machine messaging.

## `tailnet.rs`

Asking Tailscale which machine a connection came from, instead of asking the sender.
The sync listener is tailnet-scoped, so WireGuard already authenticated the node; the dashboard was discarding that and reading the self-declared `origin_device` instead.
The shared bearer token cannot substitute — `config.sync.token` is **one secret for the whole fleet**, so a valid request proves *a token-holder*, not *which machine*, which is why `sync::post_message` already logged `peer.ip()` rather than the claimed name.

`tailscale whois --json <ip>` (subprocess, 60s per-address cache, 2s kill-timeout, binary located per-platform since a macOS GUI app inherits no PATH) yields `Node.ComputedName` + the owning tailnet `UserProfile`; the pure `attest` compares it against `config.sync.peer_identity`, a **receiver-local** `device_name → node name` map.
The map cannot ride the wire: a sender controls every field of its own envelope, so a hostile node would claim `device_name = "CHROME"` beside its own truthful node name and attest itself — an out-of-band binding is what makes the check non-circular.

Three outcomes: `Attested`, `Claimed` (no answer / no binding — including loopback, which whois answers `peer not found`, so the localhost observer-peer harness degrades rather than fails), and `Mismatch`, the only one that refuses.
Deliberately **never worded "verified"** (`feedback_indicator_certainty`): it inherits the tailnet's ACLs, and it says nothing about the *agent* half of an identity, which only the sending dashboard resolves (`caller.rs`).
Comparison is case-insensitive here alone — whois says `chrome` where `device_name` is `CHROME` — while `resolve_message_target` stays exact, because that addresses a row rather than identifying a machine.

Per-device tokens were considered and rejected: still a bearer secret, rotation touches every machine, and it reimplements with new failure modes an identity Tailscale already asserts.
Wired into **both** `sync::post_message` and the push handler — the latter has nothing to do with messaging and is the more valuable fix, since `device_name` decides whose rows a push becomes.
Stored on `RemoteDevice::identity` at ingest rather than recomputed on read (the read path holds no source address) and surfaced as `PeerRow::identity`, because an attestation that silently no-ops is indistinguishable from one that silently works.

It also holds the one place the dashboard writes to the user's `tailscale serve` config: `unserve_front` removes the front a deploy published for a dev server (`tailscale serve --https=<front> off`), called where the `dev_servers` worker forgets a server that stopped answering, however it stopped, and only where `tailscale serve status --json` still shows that front proxying to the server's port (`fronts`), since a later deploy may have handed it on.

## `remote_history.rs`

`RemoteHistoryStore` — disk persistence for remote-device dialogs, one file per device under `remote_history/` in the app data dir; `sync::ingest` re-seeds each session's dialog from it when there's no in-memory predecessor, and `post_sync`/the catch-up save back on new content.
Mirrors `prompt_history.rs`, including keep-on-absence.

## `peer_message.rs`

Relaying one message to an agent on **another** machine, and the honesty rules around it.
The route is: a sending agent POSTs to its own dashboard on loopback (`POST /api/message` in `http_server`, which is the only place holding the originating agent's identity, so the `message_id` is minted and the claim attached there) → an authenticated hop to the peer's 9078 (`sync::send_message_hop`, own 20s `MESSAGE_HOP_TIMEOUT_SECS`, not the pusher's fire-and-forget 10s) → the peer resolves the target in **its own** `session_registry`, reads that session's `<pid>.<64hex>.key` as the user who owns it, and writes one `\n`-terminated frame (auth line first on every platform, though only Windows requires it) into its inbox.

The obvious shortcut — SSH over, read the far machine's key, inject it into that machine's IPC channel — was tried and **refused by the permission classifier, correctly**: its shape is indistinguishable from exfiltration, so no credential crosses the wire and only the dashboard already running as that user reads a key.

**A local target is refused, not brokered** — Claude Code's own `SendMessage` carries a kernel-verified sender identity and a working reply address, both of which a relay destroys, so brokering would hand the caller a worse copy of a tool it has.

### The envelope

**The sender's identity has two halves of unequal strength**, stated separately by `build_content` (which replaced `claim_header`): the receiver stamps `verifiedPeerPid` with the *peer dashboard*, so the sender rides inside the body — but the **device** half is attestable via `tailnet::attest`, and the **agent** half is resolved by the sending dashboard from its caller's process (`caller::resolve`), which the receiver can believe only as far as it believes that device, so `build_content` states the session as resolved only under an attested device.
Collapsing both into one UNVERIFIED label (as first shipped) threw away the fact a receiver needs to judge a reply; collapsing them the other way would claim about the agent what was only established about the machine.

`build_content` also fences the sender's text between `----- BEGIN/END RELAYED MESSAGE {nonce} -----` markers and puts the routing block **after** it, stating its own precedence — the fix for a real failure on 2026-08-30 where a sender's prose ("your reply cannot come back through this relay automatically") contradicted the dashboard's routing line three lines above it and the receiver had no basis to prefer either; the header ended in `\n\n` with the body concatenated straight on, so the contradiction read as a continuation of the same authority.

The fence nonce is minted from `RandomState` (OS-seeded) rather than `DefaultHasher` (SipHash under a zero key, fully predictable) precisely because the sender supplies the text the fence must contain; `RESERVED_PHRASES` extends `header_safe`'s redaction from the trust vocabulary to the routing vocabulary (`/api/message`, `in_reply_to`, `RELAYED MESSAGE`, …).
The stated ceiling, not a gap to close: a body can still *claim* anything, since 64KB of free text cannot be stripped of routing language — what the design buys is that the two authorities are distinguishable and one carries an address usable without trusting prose.

`MessageEnvelope.from_task` is the *sending* dashboard's record of what the row `from_agent` names is doing, stamped by the pure `http_server::sender_task` and rendered by `build_content` as a line attributing it to that dashboard rather than asserting it of the sender, since a receiver can believe a dashboard's record only as far as it believes that dashboard.
It is deliberately **a second field beside `from_label` rather than a fallback inside it**: one is the sender's account of its intent and the other a dashboard's record of a task, so a single field would need a flag to say which meaning it currently held, which is the Explicit State rule's signal that a field is doing two jobs.

`None` wherever there is no answer — an unidentified caller, a name no local row carries, a row with no prompt recorded, or a *remote* row, whose prompt is another machine's to report — never a substitute.
It goes through `header_safe` like the caller-supplied fields, not against an adversary but because what it carries is a human's prompt text, arriving with newlines and quotes on ordinary input.
Verified by capturing the envelope at a localhost observer peer rather than by asking a real peer what it rendered: `build_content` runs on the *receiver*, so a peer predating the field drops it silently and shows a header without the line, which is indistinguishable from a sender that stamped nothing.

The receiving row stores it, through `prompt_origin`: nothing outside an arriving prompt says it is relayed, and the `<cross-session-message from-name=…>` wrapper `build_content` puts round every relay (so Claude Code folds it to one line in the receiving terminal, undocumented behaviour) is display-only and carries the sender's claim, so the relay is identified by the envelope shape `parse_relayed` matches inside it, with a relay stored before the wrapper reading the same, and the task is taken from the header line, whose `header_safe` copy (reserved words `[redacted]`, quotes dropped, 200 characters) is what the row shows.

The sending side stamps `AgentSession::person_task`, so a row whose own task is an agent message never resolved sends no `from_task` rather than a line another agent wrote.
`MessageEnvelope.reply_to` is **carried, not derived**: `from_id` lowercases and collapses both halves to `[a-z0-9-]` while `resolve_message_target` compares exactly, so `Some-Laptop.local`/`tauri dashboard` do not round-trip and a receiver deriving an address would produce a confident wrong one.
It is minted in `http_server::post_message`, the only place holding both exact values; an envelope from a sender that named no agent, which only a sending dashboard built before caller resolution produces, says there is no reply address rather than printing a broken one.

**The caller's `from_agent` is never taken from the request** (`caller.rs`): the row is the one the calling process's session writes to, and a request value that differs comes back as the receipt's `ignored_from_agent`.
`in_reply_to` is inert — rendered, never branched on — so two overlapping exchanges are distinguishable by the agents.
A reply is simply another relayed message addressed at `reply_to`, which starts a turn in the original sender: there is nothing to poll, which is what keeps this async rather than RPC.

The frame's `from` is `did:ccdash-{device}-{agent}` because the receiver keys its token bucket / identical-repeat slot / sender LRU on `from:${from}` and falls back to the writing pid only when it is absent, which would collapse every relayed message into one bucket; `did:` is accepted by its address validator and, unlike `uds:`, is never mistaken for a reply address.

### The receipt

**The receipt is worded for what was observed** (`Outcome::Written`/`Duplicate`/`Refused`/`Unreachable`/`Unknown`, each with an `observed` sentence on the wire) because a raw writer to a Claude Code inbox distinguishes exactly two states — nothing listening, and a listener accepted our bytes; parse, auth, admission and the delivered/held/refused verdict are all invisible, since drop receipts go out on a *separate connection back to the frame's `from`*, which a relay binding no inbox never receives (probed against a throwaway 2.1.251 session: a well-formed frame and 12s of garbage both produced no readback and no EOF).
`Unknown` — the hop's answer was lost — answers **200**, never a 5xx, because a 5xx reads as "retry" and this is the one outcome where retrying writes twice.

Idempotency is the receiving dashboard's `MessageDedupe`, keyed `(origin_device, message_id)` with a 10min window and cap-and-clear bounding (mirroring `sync::reject_log_due`), claimed *before* the write and released when the write fails; Claude Code's own 30s repeat drop is deliberately not leaned on, being `lastBody`-only, remotely tunable to 0, and invisible to us.
Logged `peer_send`, `peer_relay`, `peer_write` and `peer_refused`, described under [The decision log](widget-and-notifications#the-decision-log) — never the body, never a token.

The Windows leg is written from the record's `messagingSocketPath` rather than constructed and was **verified Mac → Windows on 2026-08-30**, closing the three questions that had been open: the Windows build does write the session registry, it does publish `messagingSocketPath`, and its pipe accepts the same auth-line-first `\n`-terminated frame — the receiving agent surfaced the message in its transcript, and the receiving dashboard logged `peer_write` with `authenticated = true` and `outcome = "written"`.
Windows → Mac was exercised on 2026-08-31: a reply from that session arrived correlating on `in_reply_to`, so both directions have now been observed.
The pipe path confirms the `LOCAL\` segment (`\\.\pipe\LOCAL\cc-msg-<32hex>`) that the client's own validator regex does not imply.

The silent-close limit is unchanged and platform-independent: a bad first line is closed with no error, so `written` still reports only that a listener accepted our bytes, and one observed end-to-end delivery does not upgrade it into a receipt.

## `caller.rs`

Which local Claude Code session called the loopback server, for `POST /api/message`, and for `POST /api/session/open` only whether any Claude Code process is above the caller (`called_from_claude`, over the same owner lookup and `claude_ancestor` walk, naming no session, so a headless `claude -p` counts).

The server records both ends of each connection (`LoopbackConn`, through `into_make_service_with_connect_info`), and `resolve` asks the kernel which process owns the client end — `GetExtendedTcpTable`'s owner-pid table on Windows, `lsof -Fpn` on macOS, measured 2026-11-29 at 0.5 ms and 13 ms, the same provenance a named pipe or a Unix socket would give, so the route keeps its transport and its one HTTP client — then walks that pid's parents to the nearest live Claude Code image (`claude_ancestor`, which on Windows stops at a parent created after its child or whose creation time cannot be read, since Windows keeps an orphan's parent pid and reuses the number), reads its record in the session registry (`SessionRegistry::caller_session`, refusing `Shared` where any other live record of any kind writes to the same row, so a forged record beside a real session breaks the send rather than passing it) and requires the process to be a member of that row (`Members::row_of_pid`).

The pure `owners` and `identify` carry the rules.
A caller it cannot name is refused before anything is sent with a `caller_*` reason (`caller_not_in_session`, `caller_session_unregistered`, `caller_session_shared`, `caller_not_member`, `caller_ambiguous`, `caller_not_loopback`, `caller_unresolved`), logged `peer_refused` with no chat_id.
The `ResolvedSender` it yields rides the envelope as `MessageEnvelope::sender`, the receipt as `Receipt::sender` and the receiving ledger, and `ResolvedVia` parses an unknown method as `Other`, read as not resolved.
It does not hold against code running as the same OS user that sets out to impersonate a session, and the envelope says so.

## `received_messages.rs`

`ReceivedMessages`, `received_messages.json`: one record per frame `sync::post_message` wrote with outcome `written` — the target session's project, pid and session id (the id off the record `InboxLookup::Found` resolved the inbox from), the sending device's `DeviceTrust` (`bound` through `TailnetResolver::peer_is_bound`, `attested`, `claimed`), the envelope's `sender`, kept only where `ResolvedSender::resolves` counts it resolved for the envelope's `from_agent`, the rule `peer_message::build_content` states the header by, and the exact text — kept 7 days and at most 200, served by `GET /api/message/received?id=` (loopback `Host` gate) with a derived `sender_resolution`, so a session can check a relayed message by its id and act on the recorded text rather than the prompt's;
every record for an id comes back, since two senders can mint one.

## `local_services.rs`

`LocalServices`: programs on this machine that are not Claude Code sessions, registered by hand in `local_services.json` as `{services: {<label>: {dir, revoked?}}}`, each minted its own token in `local_services/<label>.token` by a 3s worker and on every request, the file deleted when the entry is revoked or removed;
`POST /api/session/notify` (loopback `Host` gate, `Authorization: Bearer`) writes the request's `text` into the inbox of the session in the service's registered `dir` and no other, starting one through `session_launcher::start_resolved_and_wait` (plus `attach_started` on Windows) where none runs, into the directory `resolve_project_dir` resolved and checked against the registered one, refused `service_dir_mismatch` where the project id resolves or runs elsewhere;
the claim, write and release of the frame are `MessageDedupe::deliver_once`, shared with `sync::post_message`;
the envelope is `peer_message::build_service_content`, read back as `AgentMessage::Service` (turn origin `Agent`, `prompt_origin` falling back to the message's first line, `from_service`), and says the token proves only a registered program, any same-user process being able to read it;
deduped through `MessageDedupe` under `local-service:<label>`;
answers `written`/`started_and_written`/`duplicate`/`unreachable`/`refused`;
logged `service_notify`, `service_start` and `local_service`.

## `dev_servers.rs`

`DevServers`, `dev_servers.json`: dev servers, the terminal session each was started from and the row it belongs to, *announced* rather than discovered — the deploy skill's `deploy-dev-server.sh` (in the claude dotfiles repo) posts `POST /api/dev-server` `{port, dir, session, claude_session, url}` once its port answers, `session` being `AGTERM_SESSION_ID` where the deploy ran in agterm and absent elsewhere, `claude_session` the `CLAUDE_CODE_SESSION_ID` that names the row through its anchor (`session_registry::row_for`, the one anchored-else-derived rule, the directory deriving it where there is no anchor), and `url` the tailnet front the deploy published;
an announcement naming neither a session nor a row is refused.

A listener scan (`lsof`, then each pid's environment) was the first design and was dropped: the script knows the instant the server is ready where a scan learns it up to an interval later, and it names the one server worth opening where a scan sees every socket a session opened.
The cost is that a server the deploy script did not start is never shown.

Nothing announces a stop, the server running detached, so a worker started on every platform (woken at once by an announcement, a changed peer list or a `session_leftovers` stop (`DevServers::recheck`), else every 15s) connects to each announced port on both loopbacks and forgets one that refuses, removing the tailnet front its announced `url` names through `tailnet::unserve_front` (a redeploy publishes it again), and poking the sync pusher so peers hear at once;
where `TerminalAdapter::can_show_servers`, it then writes each session's line through `show_servers` with a 45s self-expiry, so a stopped dashboard leaves no line claiming a server runs, and clears the line of a session left with neither a server nor a leftover process;
the line also names, by label, each `LocalDaemon` `leftovers` hands over through `set_daemons`, so a session with leftovers and no server of its own gets a line too;
a session the terminal says no longer exists has this machine's servers on it detached (`DevServers::detach`, which clears the server's session and keeps the record), so the row's end can still stop one and a stopped one's front is still removed.

**A server can be shown on the other machine**: an agent on Windows runs under the WSL tmux holder with no agterm session to name, and the Mac renders it in a `⇄` tab that runs only the attach.
So every server recorded with a row rides the sync push as a `SharedServer` (`SyncPush::dev_servers`), the receiver keeps each device's list in memory through `set_remote`, and its worker lists `TerminalAdapter::server_targets`, joins each tab whose badged title names that synced row through `attention::resolve_row` with `NamedBy::RemoteTitle` alone (no cwd fallback, so a local row of the same name never takes it), and adds the peer's servers to that tab's line, with the peer's leftover labels (`SyncPush::leftovers`, kept per device through `set_remote_daemons`).

The ports are checked only by the machine they run on, so a peer's list stands as its last push gave it, and a `⇄` tab closing forgets nothing of the peer's.
Persisted because a server outlives a dashboard restart and nothing would announce it again.

`GET /api/dev-server?session=` lists `{port, device, open}` for a session, its own servers newest first and then the peer servers the last pass put on it, for `integrations/open-dev-server.py`, which an agterm keymap chord runs to open the newest's `open` URL as an overlay with `--js --navigation --persistent` — `localhost` for a server of this machine, the published tailnet URL for a peer's, since `localhost` names the wrong machine, and `null` for a peer's server whose deploy published none, which is shown on the line and which the chord reports it cannot open — or to toggle the session's page overlay where one is already open or hidden, since agterm refuses a second open;
it reports a failure in a self-closing `session hud` panel rather than `agtermctl notify`, which leaves an unread badge on the session per press.

Both routes take the loopback `Host` gate.
Logged `dev_server`, whose outcomes are under [The decision log](widget-and-notifications#the-decision-log).

## `publish_server.rs`

Keeping the claude repo's tailnet publish server running: `tailnet_publish.py` serves every file a session publishes from one loopback server per machine, which `tailscale serve`'s mappings outlive across a reboot, so a link published before it answered 502 until a session published again, and the server ran as a leftover of whichever session started it.
Where `config.publish_server_script` names the script, a worker runs its `ensure` at start and every `CHECK_MS` (60s) through `subprocess::run_checked`; the script starts the server unless it answers, replaces one an older copy started, and starts it without the session variables `leftovers` attributes by, so the port, the protocol and the detaching stay the script's alone.

A publish still starts the server itself where the dashboard is not running.
Logged `publish_server` with an `outcome` of `started`/`replaced` every time and `running`/`failed` on change.
