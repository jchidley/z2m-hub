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

At 17:20:18 UTC, `pi5data` restarted on the locally tested ARM64 binary (SHA-256 `734ffa7ec20e014aeba273bb362f7cb68102ff608b10d4697591f855d1301be2`). The running executable matched that digest.

- **Restart and DHW:** Capacity was 177 L both before and after; the April 201 L recommendation was outside the 90-day window. The first HTTP response was unknown until inputs arrived. Startup then restored 177 L, idle, with storage at 43.5°C and fresh Multical data. Subsequent standby samples advanced in time with zero flow and no new DHW row. No charge end, draw, or sensor fault was induced.
- **Zigbee:** The journal confirmed a connection and an online bridge. The lights API returned cached states; the smoke test did not observe a fresh occupancy-to-lamp sequence or a silent-link reconnect.
- **Live status endpoint:** One read returned a zero target temperature and another a zero return temperature. Later reads returned 45°C and 27°C respectively. These fields have existing zero fallbacks; their transient readings do not establish a setpoint change.
- **Rollback:** The previous executable is retained on `pi5data` at `/var/backups/z2m-hub/z2m-hub.20261128T172018Z.5c43558ff8044114d5767dae7da8570102ee241747c424d8212d72bf9602370d`.

## Active Work

Current statuses and the next checks supported by this review.

### Complete / Monitor: PostgreSQL-first Runtime

Production reads and writes continued through the review. The migration remains complete; track missing telemetry and failed connections under the availability item below.

### Problematic / Investigating: Motion Lighting Automation

When receiving motion, the controller applied lux gating (6,976 bright skips), reset active timers (3,029 times) and expired them.

The early-cancellation defect no longer explains the service-wide gaps. Do not mark lighting operational until fresh occupancy produces a controller decision and the expected lamp response.

### Complete / Monitor: Distinguish False Zigbee OFF Reports from Manual Override

The deployed guard retried early OFF reports and kept the timer armed, as shown by the paired ON/retry/expiry events above.

Four later suppressions fell between 2.33s and 2.59s after ON; the journal cannot distinguish a delayed state report from a genuine override. Monitor those cases rather than assuming every later OFF is manual.

### Open: Restore Visibility of Motion Events at the Controller

The WebSocket reset at 11:50 on June 4 and did not log a successful reconnect until 16:45 on September 13.

Across the window, 1,719,202 connection attempts failed, mostly with connection refused. After reconnection the last logged motion decision was October 18 at 08:53. TimescaleDB subsequently recorded 10,183 hall-motion and 7,440 landing-motion device rows; those rows do not record occupancy or prove delivery to the controller. Trace a fresh occupancy event from the bridge to the controller and check how a prolonged disconnect or silent connection is detected. The cause of the October silence is not established.

### Progressing: DHW Tracking Model

Charge completions and draw caps remain visible; treat litres as an estimate, not measured available volume. Resolve the input and capacity issues below before treating full/empty transitions as reliable.

### Open: Reject Impossible HwcStorageTemp Readings

18,113 DHW rows (3.16%, down from 9.11%) stored zero. Zero storage temperature appeared in 743 no-crossover and 33 crossover completion logs.

The problem is not limited to zeros: three DHW rows stored **131,077°C** while T1 was near 45°C; the independent eBUS poll history recorded the same value in the same second on October 15. Reject implausible high and low values before classification, persistence or display.

### Open: Investigate Zero T1 in Persisted DHW State

At 10:26:27 on September 19, a 148 L estimate stored both T1 and storage temperature as zero.

Multical T1 was null at 10:26:10 but 43.19°C at both 10:26:20 and 10:26:30. Trace how missing or failed reads reach the model; the surrounding samples do not establish which read produced the zero.

### Open: Check Capacity Recommendation Freshness Before Restart

No new `dhw_capacity` row arrived. The last recommendation (201 L, April 12) is outside the startup query's 90-day window.

The May startup logged a 177 L config upgraded to 201 L; with that config and no fresh recommendation, a restart would retain 177 L instead. Check the recommendation producer and intended fallback. No restart was performed for this review.

### Open: Investigate PostgreSQL Connection-Error Bursts

Failures recurred, with missing Multical telemetry during major bursts (18h10m on June 19, 8h38m on August 2, 7h59m on October 18).

Correlate those windows with database, host and ingestion logs. Failed attempts are not distinct outages; silence in event-driven DHW writes alone does not establish downtime.

### Open: Review DHW Write Frequency

453,166 of 572,553 adjacent DHW row pairs were 9–11 seconds apart; 53,012 of those repeated all eight payload fields.

On November 28, 20 rows followed the return to zero flow (18:12:30–18:16:14 UTC); 11 repeated the preceding payload. The former gate compared volume with the charge-reset baseline every tick. The revised gate compares consecutive usable meter samples for writes while retaining the original baseline for litre calculations. Verify the next production draw and the idle period after it.

## Backlog

Documentation follow-up is separate from production health.

1. **Open: Reduce or retire `lat.md/tsdb-migration.md`.** No operational evidence changes this documentation decision.
2. **Recurring: Keep plan/review docs current.** Completed for this window; start the next pull at the cutoff above.
