# Reviews

Dated release checks and superseded production data reviews live here. Their results apply to the builds and observation windows named, not to the current plant. [Plan](plan.md) owns the operational queue and latest aggregate review.

## Hall and landing switch review: 2026-12-02

Compared the `z2m-hub` journal and archived Zigbee relay reports from **27 November 08:10 UTC to 2 December 15:39 UTC**. Repeated states do not count as transitions. The relay archive uses 10-second timestamps and does not record who acted; the motion-sensor archive does not record occupancy. Motion decisions, lux and hub commands come from the journal.

- **False OFF vs actual intervention:** 20 motion starts, 19 timer expiries and one shared cancellation. The cancellation followed a dashboard OFF on 29 November; its OFF report arrived about 0.42 s later. In contrast, 26 early OFF retries across 18 motion starts came 0.07–0.33 s after *automatic ON*. Retain the existing two-second guard; do not count these as human decisions. There were 57 dashboard toggles across the three lights, mostly in bursts. Their source is known, but the log does not establish the reason for each toggle.
- **Missed-light candidates:** 11 hall/landing ON state changes had no matching hub ON within the nearby command window (25 seconds before through 12 seconds after the archive timestamp). They were near motion skips at 26–44 lx, but the archive does not establish event order inside the same bucket. In **five separate episodes**, the latest prior reports for both lamps were OFF and a skip appeared before the ON timestamp, at **25, 26, 27, 33 or 34 lx**. One episode had both relay transitions in the same bucket. These are credible switch-after-missed-motion candidates, not proof of who acted or why.
- **Trial change:** raise 15 lx to **35 lx**, keep the five-minute timing, and separate dashboard commands from inferred wall actions in the journal. A 35 lx cut-off covers those five stronger cases. It also admits 612 of 1,444 old bright-skip *reports* by lux alone, not 612 extra on-cycles: future turn-ons and timer extensions affect later observations. The evidence does not justify increasing to 45 lx or changing the timer.

## Hall and landing motion release check: 2026-12-02

At **15:46:05 UTC** `pi5data` restarted only `z2m-hub`, after forced eBUS reads confirmed space-heating compressor active, pump on and automatic DHW special mode. The 220 L capacity and installed TOML stayed unchanged. The existing adaptive heating period, controller PID and recovery flags stayed unchanged.

The staged and running ARM64 binary matched SHA-256 `7270270f77c4e710f08daf561762c7670c07b0de6e4a5a9e88fdaed16459eb78` (tested local lighting changes on `17c8523`). The service reconnected to Zigbee2MQTT, served the dashboard and light state, and logged a 42 lx skip against the new 35 lx cut-off on reconnect. That is a live gate check, not a fresh movement or actual lamp-response test. No test command was sent to a physical light. The 120 local Rust tests, browser regression and ARM64 build passed.

Verified prior binary: `/var/backups/z2m-hub/20261202T154604Z-hall-landing.UswVDlCa/z2m-hub`.

## Household dashboard and draw history release check: 2026-11-30

At 12:38:31 UTC the guard read space-heating compressor active, pump on and DHW mode auto before restarting the hub. The ARM64 checksum matched the running process, the service was active with zero automatic restarts, and the installed TOML and 220 L calibration were unchanged. No heating, Boost or light command was issued for verification. Verified rollback binary: `/var/backups/z2m-hub/20261130T123830Z-dashboard-draw-history.G4R8ut3h/z2m-hub`.

A live 320 px Chromium check verified the compact page order, dated estimate, independent whole-degree tank displays, the last likely shower, newest-first draws, a visible comfort form, and one contextual space-heating button. The read-only draw endpoint returned a partial history with complete measured events and no invented draw for the telemetry holes. An offline retained-data replay and the disposable PostgreSQL suite verified the draw calculation and reporting boundary. See [Dashboard draw history](dhw.md#dashboard-draw-history).

At 12:43:32 UTC a follow-up layout release put Room comfort before the last shower, Boost and recorded draws. A live 320 px browser confirmed the new order. The same physical DHW safety guard passed, the config was unchanged, and the verified pre-layout binary is at `/var/backups/z2m-hub/20261130T124331Z-dashboard-room-comfort.4FL6FGJH/z2m-hub`.

At 12:45:57 UTC the final layout put the last likely shower and Boost above Room comfort, with only the draw history below the form. The guarded restart passed, and a live 320 px browser confirmed the order. Verified pre-layout binary: `/var/backups/z2m-hub/20261130T124556Z-dashboard-usage-order.8UVxkZgW/z2m-hub`.

## Compact hot-water card release check: 2026-11-30

The final guarded restart at 09:36:06 UTC installed the compact card. A live 320 px browser showed **up to 148 L** and **under 1 min ago** on one line, Top 45.2°C and Bottom 34.0°C together, and compact heat and verified-full history. The card height was 150 px with no horizontal overflow. A local 320 px replay also checked the older-probe and active-circuit cases.

The running binary matched the staged checksum. The installed TOML and 220 L capacity calibration were unchanged. Verified pre-layout rollback binary: `/var/backups/z2m-hub/20261130T093410Z-dhw-compact.KNDshh6j/z2m-hub`.

At 09:40:01 UTC a follow-up layout release moved the estimate age below the paired tank temperatures. A live 320 px browser verified the order and no horizontal overflow. The pre-change binary is at `/var/backups/z2m-hub/20261130T093941Z-dhw-age-below.BJ2jTVMr/z2m-hub`.

## Independent tank temperature release check: 2026-11-30

The guarded restart at 09:21:33 UTC installed the dashboard with independent tank probe reads and relative ages. A live browser showed top 45.3°C and bottom 34.5°C, each under a minute old, while the inactive DHW circuit line remained hidden. The live probe requests each took about 30 ms from the release workstation. The volume tracker recovered its up-to-148 L estimate on a subsequent history check after startup.

The running ARM64 binary matched the staged checksum; installed configuration and 220 L calibration were unchanged. Verified rollback binary: `/var/backups/z2m-hub/20261130T092132Z-dhw-tank-age.jjVXrpE5/z2m-hub`.

## Dated DHW dashboard release check: 2026-11-30

At 09:08:12 UTC the hub restarted with a dashboard that keeps **Last estimate** visible with its original timestamp. A missing update no longer blanks the amount.

At 320 px the live page showed up to 148 L. With a simulated NULL response and a failed fetch in the isolated browser, the displayed amount and timestamp both stayed unchanged. Seven live API checks over 80 seconds showed the range and an advancing sample timestamp, including checks when one or both direct eBUS readings were unavailable. The API still distinguishes a current estimate from a historical one.

The guarded restart confirmed space heating, pump on and DHW mode auto. The running binary hash matched, and the installed configuration and 220 L calibration were unchanged. Verified rollback binary: `/var/backups/z2m-hub/20261130T090755Z-dhw-dated-estimate.ztZx8T0B/z2m-hub`.

## DHW register restart recovery release check: 2026-11-30

At 08:57:27 UTC the hub restarted and rebuilt a current **up to 148 L** estimate from the independently verified archived charge and single cumulative meter. The earlier display checkpoint was not used.

The actual overnight replay and the live browser both showed the same upper estimate. The live API reported the archived non-DHW hand-off at 23:42:39 UTC as last verified full. An out-of-date meter sample can still temporarily hide the estimate; a fresh sample restored the range without a charge. See [register recovery](dhw.md#register-recovery-after-a-telemetry-gap).

Restart checks confirmed space-heating compressor, pump on and automatic DHW mode. The verified ARM64 binary matched the running process. Installed TOML and 220 L calibration were unchanged. Verified rollback binary: `/var/backups/z2m-hub/20261130T085726Z-dhw-register-restart.f2Vuqdxl/z2m-hub`.

## DHW estimate release check: 2026-11-30

The recovery and dashboard update went live at 08:42:55 UTC. The live dashboard distinguished an unavailable current estimate from its eight-hour-old 220 L checkpoint and showed both tank temperatures independently.

The first guard did not restart because the live pump query timed out. The second guard confirmed space-heating compressor, pump on and DHW mode auto. The ARM64 checksum matched the running executable; the service was active and the installed TOML was unchanged. The live API retained the 220 L calibration and reported the last observed DHW heat separately from an unavailable verified-full time. See [the overnight replay](dhw.md#november-30-overnight-replay) for the conditional 148 L upper estimate; it was not used as a live startup reading.

Verified rollback binary: `/var/backups/z2m-hub/20261130T084240Z-dhw-estimate.GeKf5Kf2/z2m-hub`.

## Metered draw release check: 2026-11-29

Replaying the original water-meter, lower-probe, compressor-status and checkpoint rows in disposable PostgreSQL gave **202.2 L at 20:29:30 UTC**. The reference was the first confirmed hot lower reading at 13:44:29, not the last saved 210 L.

After that reference, integrated flow measured 17.8 L; the coarse register advanced 20.0 L. These are observations of the same draw, not additive quantities. The historical API payload rendered as 202 L on the phone. This validates draw accounting, not the physical calibration to a litre.

The hub restarted at 20:59:38 UTC after independently verifying space-heating compressor, non-DHW pump and auto mode. It wrote a model 4 checkpoint of 202.197 L at 20:59:39. A fresh API response and the live 320 px dashboard both showed the recovered estimate. Between meter polls the API can briefly serve the dated last reading once the last sample exceeds 25 seconds; it does not restart the balance just because a phone poll fell there.

Only the hub binary changed. Prior binary location recorded on that date: `/var/backups/z2m-hub/20261129T205913Z-measured-draw/z2m-hub`.

## Gap reporting release check: 2026-11-28

Both patched services started on pi5data. The hub reported unknown and saved one NULL marker; the scheduler's latest-row query selected it rather than the previous 220 L estimate.

The scheduler started at 22:39:16 UTC and remained disabled, as configured. The hub started at 22:39:33 UTC after the natural charge ended. Its 220 L capacity and config were unchanged, meter telemetry continued, and the Zigbee bridge came online. One transient charge-status read was unavailable and subsequent polls recovered. No charge was forced; the bounded November replay and post-gap crossover recovery were verified in disposable database tests, not forced in production.

Rollback paths recorded on that date: `/var/backups/adaptive-heating-mvp/20261128T223839Z-dhw-gap/` and `/var/backups/z2m-hub/20261128T223925Z-dhw-gap/`. That release required paired rollback while the older scheduler could consume a NULL marker. This was not a standing rollback procedure.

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
