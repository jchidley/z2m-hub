# DHW

This file describes how z2m-hub models the current state of domestic hot water in the cylinder.

## DHW tracking model

z2m-hub estimates remaining usable hot water by combining ebusd state, PostgreSQL/TimescaleDB sensor history, and a physics-based charge/draw model.

## Inputs and polling

The DHW loop polls all required signals every 10 seconds.

The loop reads the physical DHW circuit state and lower cylinder probe from eBUS. It processes Multical rows (T1 outlet, flow in L/h, cumulative litres) in source-time order, including intervening rows if a poll skipped one. The point balance requires a sample no more than 25 seconds old and adjacent rows at most 25 seconds apart. A register-only range can use a sample up to 60 seconds old, dated by the source. A duplicate observation is not a new draw.

Hot outlet T1 and lower-cylinder storage temperature are usable only for a numeric reading strictly between 0°C and 100°C, excluding subnormal-scale float32 values. These broad bounds reject the observed zero and 131,077°C faults without treating a cool cylinder as a sensor failure. A missing, malformed or failed temperature read is unavailable, not zero. Cold inlet T2 is used in capacity analysis, not as a substitute for either sensor in the running estimator.

Missing/invalid meter evidence, a reset, or a meter gap breaks the point balance. The loop logs why it invalidates a previously available estimate. A missing lower or charge reading immediately breaks **charge** tracking, not metered draw accounting. For up to three minutes after a usable heat observation, debit observed water without crediting a recharge; after a longer heat gap, invalidate the point. A range has stricter stability requirements. Never re-anchor a saved number at the time a sensor comes back.

## Charge detection

Only a valid physical `Status01` with pump state `hwc` is active; recognized `on`, `off` and `overrun` are non-DHW. A malformed reply is unknown.

A manual `HwcSFMode=load` request can change the Boost button but is not evidence that the cylinder heated. Charge tracking requires a witnessed idle→active→idle cycle with usable temperatures.

## Crossover rule

Crossover is evidence collected during an active charge. It does not by itself refill the estimate; the controller must also observe the charge end.

Establish a candidate at the first non-drawing sample during that cycle with lower ≥ charge-start T1 **and** ≥45°C, and outlet ≥44°C. Debit all subsequent draws from this candidate, including while charging. Publish it only on witnessed completion with both temperatures still hot. A relative crossover at 35°C, a requested boost with pump off, or an unwitnessed charge end cannot establish calibrated full.

## Hot lower-cylinder reference

Two successive independent lower-probe samples at or above 45°C, corroborated by a hot, non-drawing outlet (T1 ≥44°C at the reference), establish the calibrated full estimate at the **first** hot sample.

The probe is not at the physical bottom. This is usable volume to a 40°C outlet cutoff, not vessel capacity or proof of uniform temperature. See [Usable cylinder capacity](dhw-capacity.md).

On idle recovery look back at most 24 hours for a dated thermal reference. Require an observed DHW compressor episode ending in non-DHW operation and a cool-to-hot lower transition during or immediately after it. At establishment lower reads are at most 60 s apart; after confirmation allow at most 150 s between usable lower or recognized status reads. Replay subsequent continuous Multical samples through the **same draw balance** used live, including washing up with no register step and cooling of the lower probe in standby. Later hot readings cannot redate the original reference. Missing evidence cannot be interpreted as an unwitnessed recharge. Do not use a historical numeric checkpoint as a new full tank.

Recovery runs on demand, at most once per minute while unresolved (or after an observed charge without a verified full completion), not each time the phone polls. The API exposes the thermal reference time separately from crossover. No DHW settings are changed.

## No-crossover completion model

A charge that ends before crossover is interpreted through the temperature gap between T1 and HwcStorage.

The model compares `gap = t1_now - hwc_now` against config thresholds:

- `gap <= gap_dissolved` means the thermocline is effectively dissolved, so credit the inferred refill
- `gap >= gap_sharp` means the thermocline stayed sharp, so keep the previous remaining litres
- gaps between those thresholds interpolate between unchanged and the inferred refill

Without crossover the state is partial. Gap-based credit uses the earlier 177 L inflection estimate (or the selected capacity if lower); it never reduces a higher prior estimate. Credit only on a hot endpoint (outlet ≥44°C, lower ≥40°C), with no draw/step during the cycle or overlapping completion. Retain the register/flow reconciliation across a partial credit; never erase the coincident draw. No-crossover credits require a previously known estimate; they cannot establish a point after a gap. Gap-based partial-charge credit is not a full reference.

## Draw tracking

Water draws reduce remaining litres even if a charge is happening at the same time.

Integrate each valid ending flow over its actual source interval (`L/h × seconds / 3600`), even below the thermal detection threshold. The integral and register measure the same water. Keep net debited draw within one 10 L register step of the cumulative advance; do not add a catch-up pulse to a draw that was already integrated. A register pulse with no flow samples since the last pulse debits missed use. Never increase litres as a meter correction.

During an active draw (> `draw_flow_min`), a lower-probe drop beyond `hwc_crash_threshold` caps remaining at `vol_above_hwc`; an outlet drop >0.5°C caps at 20 L, and >1.5°C or sustained draw below the 40°C outlet cutoff sets zero. Caps apply without waiting for a register step. Debit further use **from the capped amount**. A cold idle outlet alone is not proof of draw.

## Dashboard draw history

The history is a read-only view of the Multical flow and inlet T2 archive, not an input to the remaining-volume model. It shows complete recorded draws since the latest observed DHW compressor run with a recognized non-DHW hand-off, newest first. Draws require adjacent zero-flow bounds and no interval longer than 25 seconds. Integration uses actual intervals and does not add the cumulative register. Missing intervals, open or unbounded draws, or unknown heat coverage can leave the list incomplete; no amount or clock time is invented for a gap. The clock time is the first positive sample and the volume is approximate cylinder-side hot water, not mixed shower water.

**Likely shower** requires a complete draw of at least 10 L, steady cylinder-side flow around 5–8.5 L/min, and at least 45 seconds of inlet warmth consistent with heat recovery: T2 at least 20°C and 4°C above the early in-flow baseline. The initial inlet dip is optional. A shower that starts warm or ends quickly can go unlabeled, and bathroom sinks also share heat recovery. The label is not a fixture identification or a guaranteed minimum detectable shower. Other draws are unlabeled. The last likely shower can predate the current heat boundary; the archive search is bounded to seven days.

## Standby decay

The model cools the effective top temperature over time without deleting litres from the tank.

`effective_t1` falls using `t1_decay_rate` from config. On idle ticks, falling below `reduced_t1` or reaching two hours after charge end sets the model state to standby; neither subtracts litres. The phone shows independently dated meter outlet and lower-probe temperatures, not this calculated temperature or the heating circuit’s flow and return.

## Capacity autoload and persistence

Configured capacity can be upgraded at startup from a recommended database value and the live estimate is written back after updates.

`z2m-hub.toml` provides defaults and sane bounds. At startup, the service loads `recommended_full_litres` from the `dhw_capacity` table in PostgreSQL, takes the max of config and recommended values when the recommendation is sane, and writes the current estimate back to the `dhw` table when live DHW state changes require persistence. Charge completion and draw end each request a write. Model 4 writes a changed flow/temperature balance, a register advance or draw end. Missing lower temperature and its derived hot flag are NULL, not a measurement. An unchanged idle sample does not write, even when the tank is partially drawn. A failed checkpoint write is retried. Startup and loss of a known point request a checkpoint. If the estimate is still unknown or a range when written, the row has NULL litres; if independent recovery has already established a point, the row is numeric. Bounds are not written as point estimates.

The configured full capacity is 220 L for a verified full charge near 45°C to a 40°C outlet cutoff; see [Usable cylinder capacity](dhw-capacity.md). Raising the capacity from 177 L does not increase the saved amount. The deployed 220 L rollout preserved 147.001 L under the previous startup logic; this is a historical result, not proof of zero draw across an interruption.

The runtime contract is one-way and defensive: a sane database recommendation may increase `full_litres`, but it must never decrease it. If the recommendation is absent, stale, or outside sane bounds, z2m-hub keeps the configured capacity.

## Restart recovery

Saved-row recovery reports a range or unknown, never a point. Independently, a verified archived charge supports either a continuous [hot-reference replay](#hot-lower-cylinder-reference) or a [register-based range](#register-recovery-after-a-telemetry-gap).

Only the newest `dhw` row (up to 24 hours old) is considered. A NULL marker is authoritative. A usable saved amount is capped at the selected capacity, not rescaled. The saved-row check runs on the first poll only, and requires a fresh meter reading, known idle pump status and a usable lower temperature. It does not retry this check at the first later good poll. Independent hot-reference recovery can still run.

A numeric row stores write time, T1 and storage, but no meter sample timestamp or serial number. For the single configured Multical stream, infer a bracket only when the register is unchanged across continuous samples from at least 35 seconds before the saved write (covering recent sample age and write delay) through the first fresh startup reading. Require no meter gaps over 15 seconds. Missing values, a backward register, a measured advance, or an unbracketed point are not eligible.

Check heat separately: require recognized non-DHW `Statuscode` and storage history, each covering the bracket at the observed roughly 30-second poll cadence (reject gaps over 60 seconds), with evidence on both sides of the saved write. Both live and historical temperatures must be within 0.5°C of the saved values and require outlet T1 at or above 40°C. This is evidence of stability at sampled resolution, not a reconstruction of the cylinder's thermal profile or proof against an undetectable meter replacement.

An unchanged register supports `[max(0, saved − 10), saved]` litres relative to the saved model estimate. A positive measured advance leaves uncertainty at both ends of the quantized register (a full step can mean roughly 0–20 L of draw), so this path does not display a range after an advance. The dashboard shows at most a 10 L-wide approximate range as of the meter sample, not a promise about water drawn after it. Once flow is observed or the register advances, the temperatures no longer support the range, a charge starts, or inputs break continuity, report unknown. The range is not restored across a second restart with only an invalidation marker available.

Apply the restart-range outlet rule on every new row. A later warm sample cannot restore a range invalidated by an intervening cold reading.

`GET /api/hot-water` returns NULL live litres for a range or unknown, never a midpoint or implied zero. A supported range uses `remaining_litres_range`. The phone keeps the last supported amount visible and dates it with its source timestamp; loss of a live estimate does not blank the number or refresh that timestamp. See [HTTP API](interfaces.md#http-api).

Vaillant owns DHW scheduling; the space-heating trial does not use the litre estimate to start a charge. The NULL marker matters to any consumer of the table: read the latest row before checking for NULL. A failed write can leave an older numeric row visible. The November 28 release note below refers to the older scheduler.

## Register recovery after a telemetry gap

The single meter’s cumulative register survives a hub or Pi restart. Missing polls do not erase metered water. A trusted live balance or a verified archived full charge supplies the starting register for an estimated range.

For a live anchor, capture the exact meter sample and lower temperature while the pump is known non-DHW and the point balance is fresh. Drop it on directly observed DHW operation. For an archived anchor, verify the most recent completed charge: hot lower crossing and confirmation, a hot non-drawing meter bracket across that crossing, then a continuous flat register with no draw through the observed non-DHW hand-off and temperature confirmation. Do not use later partial or older display checkpoints as anchors. Retain the verified-full time even if subsequent evidence does not support a quantity.

For up to 24 hours, compare the anchor and current register using the retained meter history. Reject a conflicting anchor, backward or invalid register, or an observed outlet below 40°C. Missing intermediate flow samples do not veto the register delta. The model assumes the configured meter remained powered during draws; it cannot account for unmetered use or an undetectable replacement. Subtract the total register advance once, allowing one 10 L step of uncertainty across the whole interval and no draw below zero. Subsequent samples continue to update from that original register, so a later catch-up pulse is not charged again as integrated flow.

Use the register route with a recent meter sample and no observed live DHW activity. If live pump or lower readings are missing, use the corresponding independently archived non-DHW status or usable lower temperature, no more than 150 seconds old. Require recognized non-DHW compressor history with no gap over 15 minutes, an unchanged cumulative DHW heat-yield counter with readings no more than one hour apart and a last reading no older than 15 minutes, and valid lower-probe history at intervals no greater than 150 seconds. These are corroborating observations, not proof that arbitrarily small heat input could not have occurred between readings. A lower-probe rise over 1°C above the observed minimum or a conflicting history withholds this range.

Substantial lower-probe decline and observed outlet drops in a draw can cap the upper estimate. Apply further registered draws below an earlier cap; when a cap limits the estimate, show the upper bound, not a guaranteed minimum. Refresh history every minute while a point is unresolved, or every 30 seconds when using archived heat observations in place of live ones. Display the range only for a register sample up to 60 seconds old, a history check up to 90 seconds old, and no expired archived substitute. Observed DHW operation or contradictory evidence clears it immediately. A fully supported hot-reference replay takes precedence and can restore a point. The register path does not write a numeric checkpoint.

### November 30 overnight replay

A read-only slice of the retained meter, eBUS status and heat-yield records was replayed in a disposable database. This checked the range logic, not the running tracker’s original invalidation trigger.

For the replay only, pair the 219.644 L checkpoint written at 00:28:03 UTC with the 00:28:00 meter sample and the 45.5°C lower reading. The actual meter timestamp was not saved with the old checkpoint. At 08:00:10 UTC the register had advanced about 60 L, with no observed DHW heating or change in recorded heat yield. The register alone suggests roughly 150–170 L; the observed lower-probe decline limits the replay to **up to 148 L**, without establishing a positive minimum. The subsequent restart enhancement rebuilds the anchor from the independently verified archived charge instead; the earlier numeric checkpoint is not used.

## Restart gap requirement

After an unobserved interval, report unknown unless the last trustworthy estimate and subsequent measurements justify a useful bound. The implemented restart and live register paths are described above.

- Start the interval at the **last trustworthy estimate**, not process shutdown. A new warm T1 proves the outlet is warm, not that the cylinder is full.
- Prefer the change between timestamped readings of the **same monotonic meter** bracketing the interval. Account for its 10 L steps, sampling time and resets. An unchanged register does not rule out a small draw. Account separately for reheating, cooling and invalid temperatures; the meter measures water removed, not heat added.
- Without a trustworthy register pair, a validated maximum tap-side flow `Q` (L/min) bounds the draw by `Q × gap_minutes`. For a previously known range `[L, U]`, with no reheating or material cooling, the remaining interval is `[max(0, L − Q × gap_minutes), U]`. It is not a point estimate. If there is no credible flow ceiling, the range is too wide, or thermal history is unknown, keep the amount unknown until fresh evidence such as a verified full charge.
- **Short-gap replay:** on November 28 the last pre-restart DHW row (18:23:45 UTC) held 157 L. Meter samples from 18:23:40 through 18:24:10 showed 139,840 L, zero flow and T1 near 44.85°C. This supports continuity within meter precision, not exactly zero loss. At the April–November observed peak of 1,167 L/h, 15 s corresponds to 4.9 L; that peak is an illustration, **not** a certified physical limit.
- **Long-gap replay:** June 19, 01:27:10–19:37:30 UTC: the register rose from 115,720 to 115,820 L. About 100 L passed despite zero flow at both endpoints. The near-18-hour hole in charge-status telemetry prevents reconstructing usable litres from that delta alone. Return unknown, not “last estimate minus 100 L”.

The no-meter-pair fallback remains disabled: no validated tap-side flow ceiling has been established. Do not change calibrated capacity or insert historical estimates to paper over a gap.

## Gap reporting release check: 2026-11-28

See [Gap reporting release check: 2026-11-28](reviews.md#gap-reporting-release-check-2026-11-28) for the observed NULL checkpoint and the then-disabled scheduler.

## Metered draw release check: 2026-11-29

See [Metered draw release check: 2026-11-29](reviews.md#metered-draw-release-check-2026-11-29) for the original meter replay, gated hub restart and phone reading.
