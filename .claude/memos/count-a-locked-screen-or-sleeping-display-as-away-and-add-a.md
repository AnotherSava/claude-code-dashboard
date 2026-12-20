---
created: 2026-12-19 20:45:30
---

# Count a locked screen or sleeping display as away, and add a quiet period after each Telegram ping

notifications.rs decides presence only from input idle (idle.rs: GetLastInputInfo / CGEventSourceSecondsSinceLastEventType). A locked screen or a sleeping display is not read, so a user who locks the Mac and walks off is treated as present until idle passes each state's afk_window_ms. Next step: read the lock state (macOS CGSessionCopyCurrentDictionary CGSSessionScreenIsLocked; Windows WTS session lock notifications) and display sleep behind idle.rs, and treat either as away in fire_reason. Second half: add a per-row quiet period after a ping fires so a status flapping BLOCK/WORK/BLOCK cannot send repeated pings. Idea came from agterm's alert pacing (v0.44.1 to v0.48.0 hook changes). No evidence of flapping pings yet: pings have fired only since 2026-09-29 and windows are still compiled defaults (notification_windows_uncalibrated memory), so measure decision=state_notify lines for repeats before building the quiet period.
