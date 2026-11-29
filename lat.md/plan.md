# Plan

Open operational work for z2m-hub. Last data review: **2026-11-27 08:10 UTC**. Earlier reviews are in [[reviews]].

## Latest Data Review

Production review of the `pi5data` controller journal and TimescaleDB, from **2026-05-23 13:14 BST (12:14 UTC)** inclusive to **2026-11-27 08:10 UTC** exclusive. Times below are UTC.

The start uses the previous review's published minute, so a few rows from that minute overlap; counts are for this window, not cumulative totals.

- **Lighting:** The two-second false-OFF guard is verified in production. Across 576 motion ON sessions, the controller retried 505 early OFF reports in 419 sessions. Of those sessions, 411 reached timer expiry and eight ended with a later OFF. Across all sessions there were 560 expiries and 16 suppressions; none cancelled within two seconds of ON (shortest 2.33s). These are controller decisions, not proof of physical lamp state or human intent.
- **New lighting availability issue:** After a June 4 WebSocket reset, the next successful Zigbee2MQTT connection was September 13. Motion decisions resumed, then stopped appearing after October 18 despite fresh database rows from both motion devices through November 27. A healthy DHW loop is not evidence that lighting is working.
- **PostgreSQL:** 1,602,621 Multical samples (98.75% of expected 10-second slots), last at 08:09:50 on November 27. The controller logged 72,946 PostgreSQL connect failures on 35 dates, May 25–November 24. Eight Multical gaps exceeded an hour; the largest (June 19, 01:27:10–19:37:30) coincided with 26,140 connect failures. Later rows confirm recovery, not the cause of the interruption.
- **DHW:** 572,554 persisted estimates ranged from 0 to 201 L; the last was 201 L, standby, at 07:45:46 on November 27. The controller logged 421 crossover completions to 201 L, 2,700 no-crossover endings and 175 storage-temperature crash caps. The model still accepted impossible inputs and frequently persisted unchanged data. New findings are an extreme high storage temperature, a zero T1 despite nearby valid samples, and a capacity recommendation now too old to reload.

## Release check: 2026-11-28

At 21:35:55 UTC, `pi5data` restarted once with the missing-T1 fix (`2a5fdb5`) and the 220 L calibration (`a269cc7`). The running binary and config matched the tested release. Both commits are on `origin/main`.

- **Verified on the Pi:** 147.001 L remaining out of 177 L became **147.001 L out of 220 L**. The meter did not advance, startup wrote no DHW row, and the controller returned to standby. The pre-release binary and config are retained at `/var/backups/z2m-hub/20261128T213555Z-pre-220L/`.
- **Verified in tests:** 146 regular tests and 10 disposable TimescaleDB tests passed. Missing T1 does not become zero or an older reading. Only completion of a tracked charge after crossover resets the estimate to 220 L; this transition was not forced during the live check.
- **Earlier draw-write release:** At 18:23:56 UTC, `33d25e3` restored 157.01 L under the then-current 177 L calibration. At 19:48:40 the meter advanced 10.01 L; the controller saved 147.00 L and recorded draw end. After the last later draw-end row, 294 zero-flow samples produced no further DHW writes through 21:10 UTC.
- **Earlier recovery release:** The 17:20:18 UTC build restored 177 L once its inputs were usable and connected to Zigbee2MQTT. Its smoke test did not exercise a silent-link reconnect. Transient zero target and return temperatures on the live status endpoint used separate existing fallbacks, not the T1 reader.

## Active Work

Current statuses and the next checks supported by this review.

### Complete / Monitor: PostgreSQL-first Runtime

Production reads and writes continued through the review. The migration remains complete; track missing telemetry and failed connections under the availability item below.

### Operational / Monitor: Motion Lighting Automation

When receiving motion, the controller applied lux gating (6,976 bright skips), reset active timers (3,029 times) and expired them.

On November 28, hall (06:20 UTC) and landing (07:41 UTC) each triggered a dark-motion cycle. Both relays reported ON then OFF five minutes after the last motion. This verifies the battery-powered sensors and lighting rule before the evening release; it is not a disconnect/recovery test.

### Complete / Monitor: Distinguish False Zigbee OFF Reports from Manual Override

The deployed guard retried early OFF reports and kept the timer armed, as shown by the paired ON/retry/expiry events above.

Four later suppressions fell between 2.33s and 2.59s after ON; the journal cannot distinguish a delayed state report from a genuine override. Monitor those cases rather than assuming every later OFF is manual.

### Monitor: Verify Silent-Connection Recovery

The WebSocket reset at 11:50 on June 4 and did not log a successful reconnect until 16:45 on September 13.

Across the window, 1,719,202 connection attempts failed, mostly with connection refused. After reconnection the last logged motion decision was October 18 at 08:53. TimescaleDB subsequently recorded 10,183 hall-motion and 7,440 landing-motion device rows; those rows do not record occupancy or prove delivery to the controller. Event delivery subsequently resumed. The deployed controller now probes a quiet connection and reconnects on timeout. Verify recovery on a real interruption; the cause of the October silence was not established.

### Progressing: DHW Tracking Model

Charge completions and draw caps remain visible; treat litres as an estimate, not measured available volume.

Monitor the next natural crossover completion under the 220 L calibration. After an unobserved gap, a fresh temperature alone does not establish the amount remaining.

### Deployed / Monitor: Reject Impossible HwcStorageTemp Readings

18,113 DHW rows (3.16%, down from 9.11%) stored zero. Zero storage temperature appeared in 743 no-crossover and 33 crossover completion logs.

The problem is not limited to zeros: three DHW rows stored **131,077°C** while T1 was near 45°C; the independent eBUS poll history recorded the same value in the same second on October 15. The deployed storage guard treats these as unavailable instead of using them for classification, persistence or display. Monitor a naturally occurring bad input.

### Deployed / Monitor: Missing Hot Outlet T1

The deployed model treats an unusable newest T1 reading as missing: the estimate is unknown and the live DHW status reports a null hot-outlet temperature.

A September row stored zero despite nearby valid readings. The new reader does not substitute zero or fall back to an older valid row. This fixes the read path; it does not establish the cause of that historical row or change it.

### Deployed / Monitor: Usable Full-Charge Capacity

The configured full-charge estimate is **220 L** near a 45°C charge and 40°C outlet cutoff. This is a calibration, not a guaranteed cold-inlet minimum.

The April 201 L database recommendation expired; earlier November starts used the then-configured 177 L fallback. The 21:35 deployment changed the configuration, not the recommendation table or the saved remaining litres. See [[dhw-capacity]] for the draw evidence and the outstanding cold-inlet comparison.

### Open: Bound Remaining Litres After an Unobserved Gap

The deployed restart path preserves absolute litres across a calibration change. It does not yet decide whether that estimate is trustworthy across an outage.

Use [[dhw#Restart gap requirement]] for the proposed range-or-unknown rule and the short- and long-gap examples.

### Open: Close DHW and hand-back audit regressions

Close reproduced DHW range/cap and heating hand-back reporting gaps with boundary-level regressions; these are unverified runtime fixes, not deployed changes.

- In the live restart-range poll, enforce the outlet-temperature rule on every observed row; an intermediate 38°C row currently leaves a later 45°C endpoint able to preserve a 147–157 L range. Assert the live API range, not only display text.
- Preserve the lower-probe thermal cap across intermediate meter rows; a probe-cap condition can currently be lost before the final row. Add a multi-row regression at the cap boundary.
- Treat incomplete heating hand-back receipts as unconfirmed, not verified; cover bare success, wrong action, complete receipt, and controller-reported failure in the browser. On ambiguity, read status without resending an actuator command.
- Decide and test intended low-flow cold-delivery behaviour before changing thermal caps; current warm-inlet calibration does not guarantee cold-inlet delivery.

### Open: Investigate PostgreSQL Connection-Error Bursts

Failures recurred, with missing Multical telemetry during major bursts (18h10m on June 19, 8h38m on August 2, 7h59m on October 18).

Correlate those windows with database, host and ingestion logs. Failed attempts are not distinct outages; silence in event-driven DHW writes alone does not establish downtime.

### Verified in Production / Monitor: DHW Write Frequency

453,166 of 572,553 adjacent DHW row pairs were 9–11 seconds apart; 53,012 of those repeated all eight payload fields.

On November 28, 20 rows followed the return to zero flow (18:12:30–18:16:14 UTC); 11 repeated the preceding payload. The former gate compared volume with the charge-reset baseline every tick. The revised gate compares consecutive usable meter samples for writes while retaining the original baseline for litre calculations. The 19:48 metered draw and subsequent idle period verified the new behavior; see the release check above.

## Backlog

Documentation follow-up is separate from production health.

1. **Open: Reduce or retire `lat.md/tsdb-migration.md`.** No operational evidence changes this documentation decision.
2. **Recurring: Keep plan/review docs current.** Completed for this window; start the next pull at the cutoff above.
