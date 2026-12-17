# Domestic hot water

The estimator reports usable cylinder litres to a 40°C outlet cutoff. A **point** requires continuous evidence, a **range** bounds a gap, and **unknown** means neither is supported. Never turn a range into a midpoint, substitute zero for missing data or use [phone history](interfaces.md#hot-water) as input.

## Measurements

Every ten seconds read the physical pump state and lower storage probe from eBUS and a 75-second ordered Multical window from PostgreSQL. Process intervening rows in source order. Take cumulative volume, outlet T1 and flow from the same row; never replace an unusable newest row with an older one.

- A point needs a sample ≤25 s old and gaps ≤25 s. A duplicate is not a draw. Missing or invalid samples, resets and discontinuities break the point balance.
- Accept T1 and lower storage strictly between 0 and 100°C, excluding float32 subnormal-scale values. Cold inlet T2 informs calibration and shower identification, not the balance.
- Missing pump or lower readings break charge tracking immediately. Continue measured debits without heat credit for at most three minutes after the last usable heat observation, then invalidate the point.

## Capacity and charge

[Configured capacity](../z2m-hub.toml) is [220 L](calibration.md). At startup take the maximum of configured and latest recommended litres from `dhw_capacity` within 90 days, ignoring recommendations outside the inclusive configured bounds. Increasing capacity does not refill or rescale the saved balance.

Only a valid [pump report](interfaces.md#ebus) confirms heating. Require an observed idle → active → idle cycle and usable temperatures. A requested Boost is not evidence of delivery.

**Crossover.** Establish a candidate at the first non-drawing sample during that cycle with lower ≥ charge-start T1 **and** ≥45°C, and outlet ≥44°C. Debit all subsequent draws from this candidate, including while charging. Publish it only on witnessed completion with both temperatures still hot. A relative crossover at 35°C, a requested boost with pump off, or an unwitnessed charge end cannot establish calibrated full.

**Partial charge.** Without crossover, credit only a previously known balance, with outlet ≥44°C and lower ≥40°C, no draw or register step during the cycle or at completion. For `gap = T1 − lower`, keep prior litres at or above `gap_sharp`; at or below `gap_dissolved` credit up to the lesser of 177 L and selected capacity. Interpolate between these endpoints. Never reduce a higher prior balance or reset draw reconciliation. Partial credit is not a full reference.

**Standby.** `effective_t1` falls using `t1_decay_rate` from config. On idle ticks, falling below `reduced_t1` or reaching two hours after charge end sets the model state to standby; neither subtracts litres. The tank display uses independently dated meter outlet and lower-probe readings, not this calculated temperature or the heating circuit’s flow and return.

## Draws

Debit draws even while charging. Integrate each valid ending flow over its actual source interval (`L/h × seconds / 3600`), even below the thermal detection threshold. The integral and register measure the same water. Keep net debited draw within one 10 L register step of the cumulative advance; do not add a catch-up pulse to a draw that was already integrated. A register pulse with no flow samples since the last pulse debits missed use. Never increase litres as a meter correction.

During an active draw (> `draw_flow_min`), a lower-probe drop beyond `hwc_crash_threshold` caps remaining at `vol_above_hwc`; an outlet drop >0.5°C caps at 20 L, and >1.5°C or sustained draw below the 40°C outlet cutoff sets zero. Caps apply without waiting for a register step. Debit further use **from the capped amount**. A cold idle outlet alone is not proof of draw.

See [open cap edge cases](../TASKS.md#engineering). [Checkpoint writes](interfaces.md#postgresql) persist points or invalidate them, never ranges.

## Recovery

Start at the last trustworthy evidence, not process shutdown. A warm outlet alone does not establish full. Without a trustworthy meter pair there is no validated maximum tap flow to bound lost water: report unknown until fresh evidence supports recovery. Do not backfill missing estimates.

### Continuous replay from a hot reference

Two successive independent lower-probe samples at or above 45°C, corroborated by a hot, non-drawing outlet (T1 ≥44°C at the reference), establish the calibrated full estimate at the **first** hot sample.

On idle recovery look back at most 24 hours for a dated thermal reference. Require an observed DHW compressor episode ending in non-DHW operation and a cool-to-hot lower transition during or immediately after it. At establishment lower reads are at most 60 s apart; after confirmation allow at most 150 s between usable lower or recognized status reads. Replay subsequent continuous Multical samples through the **same draw balance** used live, including washing up with no register step and cooling of the lower probe in standby. Later hot readings cannot redate the original reference. Missing evidence cannot be interpreted as an unwitnessed recharge. Do not use a historical numeric checkpoint as a new full tank.

Attempt independent recovery while unresolved or after a charge without verified completion. Throttle history checks to once a minute with live heat observations or every 30 seconds when substituting archived observations. Phone polls never initiate recovery.

### Saved checkpoint

Only the newest `dhw` row (up to 24 hours old) is considered. A NULL marker rules out saved-row recovery, not independent replay. A usable saved amount is capped at the selected capacity, not rescaled. The saved-row check runs on the first poll only, and requires a fresh meter reading, known idle pump status and a usable lower temperature. It does not retry this check at the first later good poll. Independent hot-reference recovery can still run.

A numeric row stores write time, T1 and storage, but no meter sample timestamp or serial number. For the single configured Multical stream, infer a bracket only when the register is unchanged across continuous samples from at least 35 seconds before the saved write (covering recent sample age and write delay) through the first fresh startup reading. Require no meter gaps over 15 seconds. Missing values, a backward register, a measured advance, or an unbracketed point are not eligible.

Check heat separately: require recognized non-DHW `Statuscode` and storage history, each covering the bracket at the observed roughly 30-second poll cadence (reject gaps over 60 seconds), with evidence on both sides of the saved write. Both live and historical temperatures must be within 0.5°C of the saved values and require outlet T1 at or above 40°C. This is evidence of stability at sampled resolution, not a reconstruction of the cylinder's thermal profile or proof against an undetectable meter replacement.

An unchanged register supports `[max(0, saved − 10), saved]` litres relative to the saved model estimate. A positive measured advance leaves uncertainty at both ends of the quantized register (a full step can mean roughly 0–20 L of draw), so this path does not display a range after an advance. This path produces a range at most 10 L wide as of the meter sample; the independent register path below can produce wider bounds. Once flow is observed or the register advances, the temperatures no longer support the range, a charge starts, or inputs break continuity, report unknown. The range is not restored across a second restart with only an invalidation marker available.

Apply the restart-range outlet rule on every new row. A later warm sample cannot restore a range invalidated by an intervening cold reading.

### Register recovery after a gap

For a live anchor, capture the exact meter sample and lower temperature while the pump is known non-DHW and the point balance is fresh. Drop it on directly observed DHW operation. For an archived anchor, verify the most recent completed charge: hot lower crossing and confirmation, a hot non-drawing meter bracket across that crossing, then a continuous flat register with no draw through the observed non-DHW hand-off and temperature confirmation. Do not use later partial or older display checkpoints as anchors. Retain the verified-full time even if subsequent evidence does not support a quantity.

For up to 24 hours, compare the anchor and current register using the retained meter history. Reject a conflicting anchor, backward or invalid register, or an observed outlet below 40°C. Missing intermediate flow samples do not veto the register delta. The model assumes the configured meter remained powered during draws; it cannot account for unmetered use or an undetectable replacement. Subtract the total register advance once, allowing one 10 L step of uncertainty across the whole interval and no draw below zero. Subsequent samples continue to update from that original register, so a later catch-up pulse is not charged again as integrated flow.

Use the register route with a recent meter sample and no observed live DHW activity. If live pump or lower readings are missing, use the corresponding independently archived non-DHW status or usable lower temperature, no more than 150 seconds old. Require recognized non-DHW compressor history with no gap over 15 minutes, an unchanged cumulative DHW heat-yield counter with readings no more than one hour apart and a last reading no older than 15 minutes, and valid lower-probe history at intervals no greater than 150 seconds. These are corroborating observations, not proof that arbitrarily small heat input could not have occurred between readings. A lower-probe rise over 1°C above the observed minimum or a conflicting history withholds this range.

Substantial lower-probe decline and observed outlet drops during a draw can cap the upper estimate. Apply subsequent registered draws below the cap; show an upper bound, not a guaranteed minimum. Require a meter sample ≤60 s old, history check ≤90 s old and unexpired archive substitutes. Clear on observed DHW operation or conflicting evidence. Continuous replay takes precedence and can restore a point; the register route cannot.

## Dashboard draw history

The history is a read-only view of the Multical flow and inlet T2 archive, not an input to the remaining-volume model. It shows complete recorded draws since the latest observed DHW compressor run with a recognized non-DHW hand-off, newest first. Draws require adjacent zero-flow bounds and no interval longer than 25 seconds. Integration uses actual intervals and does not add the cumulative register. Missing intervals, open or unbounded draws, or unknown heat coverage can leave the list incomplete; no amount or clock time is invented for a gap. The clock time is the first positive sample and the volume is approximate cylinder-side hot water, not mixed shower water.

**Likely shower** requires a complete draw of at least 10 L, steady cylinder-side flow around 5–8.5 L/min, and at least 45 seconds of inlet warmth consistent with heat recovery: T2 at least 20°C and 4°C above the early in-flow baseline. The initial inlet dip is optional. A shower that starts warm or ends quickly can go unlabeled, and bathroom sinks also share heat recovery. The label is not a fixture identification or a guaranteed minimum detectable shower. Other draws are unlabeled. The last likely shower can predate the current heat boundary; the archive search is bounded to seven days.
