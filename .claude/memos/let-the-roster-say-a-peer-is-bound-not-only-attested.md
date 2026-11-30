---
created: 2026-11-29 17:18:36
---

# Let the roster say a peer is bound, not only attested

GET /api/agents reports peers[].identity from the Attestation tier (attested/claimed), which has no 'bound' value. On 2026-11-29 both machines had sync.peer_identity binding each other (CHROME {AIR: air}, AIR {CHROME: chrome}) while the roster on CHROME showed AIR only as 'attested', so a reader (the shepherd) concluded the binding might be missing. TailnetResolver::peer_is_bound already answers it per connection, and received_messages::DeviceTrust already has a Bound tier. Next step: record the bound verdict on RemoteDevice at push ingest beside identity and report it on PeerRow, e.g. identity: bound|attested|claimed, updating docs/pages/development/http-api.md's peers[].identity line.
