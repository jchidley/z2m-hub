# Reviews

Historical z2m-hub data reviews live here when a newer review replaces them in [[plan]].

## 2026-05-23 13:14 BST Data Review

Review window: production pull from the previous plan timestamp (**2026-04-24 00:31 BST**) through **2026-05-23 13:14 BST**. Evidence came from `pi5data` `z2m-hub` journal entries plus TimescaleDB `multical`, `dhw`, and `dhw_capacity` rows.

Evidence:
- Controller logs show motion lighting remained active: **251** dark-enough motion ON sequences, **703** timer resets while lights were already on, **126** timer expiries, **125** manual-off suppressions, and **6533** too-bright skips.
- PostgreSQL-backed DHW state stayed live: `dhw` had **87827** rows from **2026-04-24 07:33:40 BST** through **2026-05-23 13:14:20 BST**; `remaining_litres` ranged from **0L** to **201L**.
- `multical` had **239856** rows across the review window, from **2026-04-24 00:31:10 BST** through **2026-05-23 13:14:10 BST**, with T1 between **31.5°C** and **45.9°C** and flow up to **780L/h**.
- `dhw_capacity` still recommends **201L** from the last capacity row at **2026-04-12 03:00:02 BST**.
- DHW logs showed **74** crossover completions to **201L**, **616** no-crossover charge endings, and **25** HwcStorage crash caps, including normal caps to **148L** after draws.
- Impossible `HwcStorageTemp=0.0` is still present: **303** controller decisions used zero HwcStorage values and **8000** persisted `dhw` rows in the review window had `hwc_storage=0`.
- PostgreSQL was mostly working but not perfectly continuous: logs contain **5292** connection errors between **2026-04-25 00:47 BST** and **2026-05-19 17:58 BST**. Later TimescaleDB rows confirm recovery.

Status changes:
- **PostgreSQL-first runtime:** remains **Complete / monitor for interruptions**. The service is writing and reading PostgreSQL data, but the repeated connection-error bursts should be treated as an operational reliability issue rather than a migration blocker.
- **Motion lighting automation:** changed to **Problematic / Investigating** after focused log review. Data still shows lux gating, timer resets, and timer expiries, but many motion ON sequences are cancelled by an `OFF` report within milliseconds, which is too fast to be a real manual override.
- **DHW tracking model:** remains **Progressing**. It repeatedly recovers to **201L / full** after successful charges and tracks draw/crash caps, but bad HwcStorage inputs and unexpectedly frequent `dhw` writes mean it is not settled.
- **Reject impossible HwcStorage readings:** remains **Open** and is more urgent. Zero HwcStorage values now appear in both controller decisions and persisted rows, including some crossover completions.

New issues:
- **Open: Investigate PostgreSQL connection-error bursts** — repeated connect failures occurred over the review window despite later recovery and continued writes.
- **Open: Review DHW write frequency** — `dhw` received **87827** rows since the previous review, including apparent 10-second writes during active charge periods, which conflicts with the intended state-change-boundary persistence model.

A focused 2026-05-23 review of motion-related logs from **2026-05-20 06:38 BST** to **2026-05-23 13:16 BST** found **36** motion-triggered ON sequences, **18** timer expiries, and **18** apparent manual-off cancellations. The cancellation pattern is suspicious: **17** of the 18 happened within about **0.07-0.18s** of the ON command, far too quickly for a human override. This likely means a stale or failed Zigbee `OFF` state report is being interpreted as manual OFF, cancelling the shared timer and suppressing retriggering. If one light did turn on before the false cancellation, it can then remain on without an automation timer.

Timer-driven sessions that were not cancelled generally did turn off, but occupancy resets legitimately extended some ON periods beyond 300s; the longest reviewed timer-driven period was about **17 minutes**. Lux gating may also feel patchy around the threshold: hall motion often skipped at **16 lx** because the configured threshold is `<= 15 lx`.

## 2026-04-24 00:31 BST Data Review

This was the first structured repo-local review of z2m-hub controller logs and PostgreSQL state.

Review window: no previous repo-local `lat.md/plan.md` timestamp existed, so this was the first structured data review. The production pull used recent `z2m-hub` logs plus TimescaleDB state through **2026-04-24 00:31 BST**.

Evidence:
- `z2m-hub` was active on `pi5data`; logs showed motion-light automation turning lights on/off, resetting timers, and respecting manual-off suppression.
- DHW tracking wrote **76** PostgreSQL rows between **2026-04-23 19:56:50 BST** and **2026-04-24 00:00:20 BST**.
- DHW `remaining_litres` ranged from **141L** to **201L**; the evening charge recovered to `full` with `remaining_litres=201L`, `t1=44.14°C`, and `hwc_storage=43.5°C`.
- The same charge path also showed impossible `HwcStorageTemp=0.0` inputs in several no-crossover decisions before valid storage readings returned.

Status changes:
- **PostgreSQL-first runtime:** **Complete**. Production logs and TimescaleDB rows confirmed live PostgreSQL-backed operation.
- **Motion lighting automation:** **Operational**. Recent logs showed darkness gating, shared timer reset, timer expiry, and manual-off suppression working.
- **DHW tracking model:** **Progressing**. The model recovered to a full-cylinder estimate after the evening charge, but impossible storage-temperature readings had to be filtered before this path could be considered settled.

New issue:
- **Open: Reject impossible HwcStorageTemp readings** — `HwcStorageTemp=0.0` appeared during an active charge while T1 remained around 43-44°C. Treat these as stale/bad input rather than sharp-thermocline evidence.
