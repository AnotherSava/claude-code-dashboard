---
created: 2026-11-03 06:26:50
platform: macos
---

# Move agterm visit detection to session.selected and idle close to session close --undoable

agterm shipped what the 2026-09-02 asks wanted (reported 2026-11-03 by the agterm session; details in the attention-visit-detection-design memory). Running app was 0.36.0 that day, so everything below except `session.selected` waits on an agterm upgrade.

- Departures: replace AgtermAdapter::watch's fsevent watch on agterm's windows/<id>.json snapshots with `agtermctl events --kind session.selected --json` (v0.35), resuming with --run/--after after a reconnect. The 300ms save-debounce coalescing loss goes away. The `tree` call per departure stays: `previous` is only an id, which the snapshot diff already gives, and the call is there for the departed session's title (resolve_row prefers it) and its occupant (person_verdict needs it). Placing the switch for terminals::person_verdict still needs an instant: check whether the event carries a timestamp.
- Poll: `lastSelectedAt` per session in `tree --json` (v0.39) could let the poll see a visit between two ticks. It is absent on sessions restored from older builds.
- Idle close: `session close --undoable` (v0.39) gives the ⌘W undo grace; read `result.undoable` to log which kind of close happened. Build the argv in agterm_wire beside close_refusal.
- Also: `pane.focused` (v0.38) for split-pane visits, which session.selected does not cover; `tree.changed` (v0.40) for context/overlay changes.


2026-12-19: unblocked. The installed and running agterm here is 0.44.1 (agtermctl version), which ships what this memo waits on.
