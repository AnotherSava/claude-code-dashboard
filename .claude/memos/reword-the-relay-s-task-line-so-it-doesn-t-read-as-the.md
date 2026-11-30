---
created: 2026-11-29 19:18:21
---

# Reword the relay's task line so it doesn't read as the sender's own work

peer_message::build_content renders MessageEnvelope.from_task as 'Its own dashboard records that agent's task as: <task>'. from_task is AgentSession::person_task, which follows an agent-begun task back to the person who started the chain, so on a reply it can be the receiving session's own user's prompt. Observed 2026-11-29: a reply from AIR's claude session carried 'do not push just yet', the prompt claude-ff's user had typed before relaying the request, and claude-ff read it as the sender's task. Next step: reword TASK_LINE to say the conversation began with this request from a person (keeping parse_relayed, which reads the line back, in step: TASK_LINE is a shared const), and update the envelope example in docs/pages/development/http-api.md.
