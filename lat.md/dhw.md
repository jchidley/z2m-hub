# DHW

This file describes how z2m-hub models the current state of domestic hot water in the cylinder.

## DHW tracking model

z2m-hub estimates remaining usable hot water by combining ebusd state, PostgreSQL/TimescaleDB sensor history, and a physics-based charge/draw model.

## Inputs and polling

The DHW loop polls all required signals every 10 seconds.

The model reads charge state from eBUS, `HwcStorageTemp` from eBUS, and T1, draw flow, and cumulative volume from PostgreSQL. If the required Multical-backed volume/T1 snapshot is missing, the service marks the hot-water view as stale/unknown instead of presenting persisted litres as if they were live. The dashboard renders that state distinctly rather than as an empty tank so operators can tell the difference between "unknown" and genuinely exhausted hot water. The shared state for this model lives in `DhwState`, while the highest-value state transitions now sit in small pure charge-completion and draw-tracking helpers that the loop calls after polling.

Hot outlet T1 and lower-cylinder storage temperature are usable only for a numeric reading strictly between 0°C and 100°C, excluding subnormal-scale float32 values. These broad bounds reject the observed zero and 131,077°C faults without treating a cool cylinder as a sensor failure. A missing, malformed or failed temperature read is unavailable, not zero. Cold inlet T2 is used in capacity analysis, not as a substitute for either sensor in the running estimator.

Without a usable storage reading the estimate is unknown. Hold the last valid snapshot: do not classify crossover or completion, apply draw caps, reset the volume offset, or write a DHW row. Startup recovery waits for usable storage as well as fresh Multical inputs. If a tracked charge ends during the gap, use the first usable idle sample for completion; retain the first fresh volume register at or after the observed end and subtract any subsequent draw from the completion estimate. If another charge starts first, discard the pending end and its meter reading, and establish a new baseline if the new charge is still active. A whole charge missed during the gap earns no completion credit. This does not reconstruct events missed between polls or correct historical rows.

## Charge detection

A charge is active when either the Vaillant SF mode is `load` or a valid `Status01` reports pump state `hwc`, even if the other read fails.

Idle requires both a recognized non-load mode and a valid non-DHW pump state. A failed, missing, or malformed reply without a valid positive leaves charge status unknown.

With unknown charge status, hold the estimate and charge evidence without recording a start or end, applying draw or cooling logic, or persisting. Storage and Multical availability still update independently. When status returns, a valid idle tick can complete the tracked charge if the other inputs are usable; otherwise the observed end waits for those inputs. If status returns active and no idle was observed, tracking continues from the existing baseline. If a known idle-to-active transition was observed while other inputs were unavailable, the gap rules above apply.

On a charge start, the loop snapshots `t1_at_charge_start` and begins watching for crossover. While charging, the state is `charging_below` until crossover happens and `charging_uniform` after it does.

## Crossover rule

A charge is considered fully successful when `HwcStorageTemp` reaches the T1 value measured at charge start.

Once `hwc_now >= t1_at_charge_start`, the cycle is marked as having achieved crossover. On charge completion with crossover, remaining litres are reset to `full_litres`, the state becomes `full`, and the end-of-charge T1/HwcStorage snapshot becomes the baseline for later standby decay.

## No-crossover completion model

A charge that ends before crossover is interpreted through the temperature gap between T1 and HwcStorage.

The model compares `gap = t1_now - hwc_now` against config thresholds:

- `gap < gap_dissolved` means the thermocline is effectively dissolved, so credit the inferred refill
- `gap > gap_sharp` means the thermocline stayed sharp, so keep the previous remaining litres
- gaps between those thresholds interpolate between unchanged and the inferred refill
- the equality boundaries stay on the interpolation path, so exact `gap_dissolved` and `gap_sharp` do not take the strict outer branches

Without crossover the state is partial. Gap-based credit uses the earlier 177 L inflection estimate (or the selected capacity if lower); it never reduces a higher prior estimate. Re-anchor draw tracking to the credited litres at charge end, including any measured draw since a deferred end. Only crossover completion resets to the calibrated 220 L.

## Draw tracking

Water draws reduce remaining litres even if a charge is happening at the same time.

The loop always applies draw tracking when flow exceeds `draw_flow_min`. It subtracts drawn volume from the last reset point and then applies temperature-based caps:

- a first `HwcStorageTemp` crash beyond `hwc_crash_threshold` caps remaining at `vol_above_hwc` and sets a one-draw crash flag so the first-crash branch is not re-applied on every later tick
- a T1 drop above 0.5°C caps remaining at 20L
- a T1 drop above 1.5°C sets remaining to zero
- exact T1 drops of 0.5°C or 1.5°C stay on the weaker branch because both thresholds are strict `>` checks
- if both the HwcStorage crash and severe T1-drop conditions appear in the same update, the zero-litre T1 rule wins

This protects against overestimating usable water late in a shower sequence. The async loop still owns sensor polling and persistence, but the litre/cap calculations themselves are factored so they can be unit-tested without database or eBUS fixtures.

## Standby decay

The model cools the effective top temperature over time without deleting litres from the tank.

`effective_t1` falls using `t1_decay_rate` from config. When the effective top temperature drops below `reduced_t1`, the UI should treat the water as cooler, but the litres estimate still reflects water volume rather than comfort temperature.

## Capacity autoload and persistence

Configured capacity can be upgraded at startup from a recommended database value and the live estimate is written back after updates.

`z2m-hub.toml` provides defaults and sane bounds. At startup, the service loads `recommended_full_litres` from the `dhw_capacity` table in PostgreSQL, takes the max of config and recommended values when the recommendation is sane, and writes the current estimate back to the `dhw` table when live DHW state changes require persistence. Charge completion and draw end each request a write. Draw volume is still calculated from the charge-reset baseline, but a new write requires a register advance since the previous usable sample or a thermal cap that reduces remaining litres. An unchanged idle sample does not write, even when the tank is partially drawn. A failed write or a draw measured during deferred startup is checkpointed on the next usable tick.

The configured full capacity is 220 L for a verified full charge near 45°C to a 40°C outlet cutoff; see [[dhw-capacity]]. Raising the capacity from 177 L does not increase the persisted remaining litres on restart: 147 L stays 147 L.

The runtime contract is one-way and defensive: a sane database recommendation may increase `full_litres`, but it must never decrease it. If the recommendation is absent, stale, or outside sane bounds, z2m-hub keeps the configured capacity.

## Restart recovery

A process restart must reconstruct DHW tracking from persisted PostgreSQL state without operator intervention.

On startup, z2m-hub reloads the latest `remaining_litres` row from `dhw`, combines it with the current Multical cumulative volume register, and reconstructs `volume_at_reset` so draw tracking resumes from the right offset instead of treating the next shower as a fresh cylinder. Recovery caps persisted litres at the already-selected runtime capacity before reconstructing the offset. For example, 201 L persisted with 177 L selected restores at most 177 L; it does not change the capacity recommendation or rewrite the saved row. The first fresh volume register anchors this estimate, even if storage or T1 is missing. At recovery, subtract only the advance measured since that reading; never treat the zero returned for a missing register as a measurement. Startup defers offset reconstruction and keeps the dashboard unknown until charge status is known, storage temperature is usable, and the Multical volume/T1 snapshot is fresh. If the persisted row is missing or unusable, the broader fail-safe contract from [[constraints#Restart recovery assumptions]] still applies: the model can fall back to safe defaults and recover from new live readings.
