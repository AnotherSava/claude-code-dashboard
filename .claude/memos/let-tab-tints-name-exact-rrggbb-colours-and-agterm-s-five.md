---
created: 2026-11-24 16:12:36
---

# Let tab_tints name exact #rrggbb colours and agterm's five new named ones

Suggested by the agterm session, 2026-11-24.

Since agterm v0.41.0, session tint, workspace tint and --tint take any #rrggbb as well as the named colours, and the named set grew by five: teal, pink, brown, indigo, mint. A hex-tinted row shows a checked "Custom #rrggbb" entry in its menu. On 2026-11-24 /Applications/agterm.app held this build, but the running instance was 0.40.0 until relaunch.

Here: terminals::TintColour is a closed enum of agterm's original seven, used by config.tab_tints (TabTints, model and remote) and by terminals::Tint::from_node when it reads a tree's tint back, for agterm and agwinterm alike. Accepting a hex string beside the names would let one tab_tints value name an exact colour. Check what Tint::from_node does on a tree tint it can't parse (a hand-set teal or #hex) before widening, since tints::plan compares the read tint against the one it wants. The write needs a version gate like TINT_SINCE for anything past the original seven.

agwinterm: since 2026-11-29 the adapter tints through the fork's session.tint, which colours only the session name and also accepts a #rrggbb. Tint::from_node reads a hex tint back as None today, so widening TintColour serves both terminals at once, which is what the user wants: one tab_tints value meaning the same colour on both.


2026-12-19: unblocked. The installed and running agterm here is 0.44.1 (agtermctl version), which ships what this memo waits on.
