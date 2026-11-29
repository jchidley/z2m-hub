# DHW

This file describes how z2m-hub models the current state of domestic hot water in the cylinder.

## DHW tracking model

z2m-hub estimates remaining usable hot water by combining ebusd state, PostgreSQL/TimescaleDB sensor history, and a physics-based charge/draw model.

## Inputs and polling

The DHW loop polls all required signals every 10 seconds.

The model reads charge status and `HwcStorageTemp` directly from eBUS, and T1, draw flow, and cumulative volume from a single newest Multical row. All three fields must be usable. The sample must be no more than 25 seconds old and the register must not go backwards or jump over more than 25 seconds of source time between usable live polls. The loop bounds its I/O so failed requests become unavailable inputs rather than blocking tracking indefinitely. The dashboard distinguishes unknown from exhausted hot water.

Hot outlet T1 and lower-cylinder storage temperature are usable only for a numeric reading strictly between 0°C and 100°C, excluding subnormal-scale float32 values. These broad bounds reject the observed zero and 131,077°C faults without treating a cool cylinder as a sensor failure. A missing, malformed or failed temperature read is unavailable, not zero. Cold inlet T2 is used in capacity analysis, not as a substitute for either sensor in the running estimator.

Missing or invalid storage, meter or charge status, or a discontinuous register, invalidates the litres estimate and charge evidence. Resuming fresh telemetry does not re-anchor a saved number. The controller writes one invalidation event when it loses a point; failed writes are retried. After a gap, either a newly tracked crossover completion or independently dated hot lower-cylinder evidence can establish a new estimate.

## Charge detection

A charge is active when either the Vaillant SF mode is `load` or a valid `Status01` reports pump state `hwc`, even if the other read fails.

Idle requires both a recognized non-load mode and a valid non-DHW pump state. A failed, missing, or malformed reply without a valid positive leaves charge status unknown.

Charge tracking begins only on a usable idle-to-active transition. On that transition the loop snapshots `t1_at_charge_start` and begins watching for crossover. While charging, the state is `charging_below` until crossover happens and `charging_uniform` after it does. Booting into an already-active charge or losing inputs mid-cycle cannot earn a completion reset from that cycle.

## Crossover rule

Crossover is evidence collected during an active charge. It does not by itself refill the estimate; the controller must also observe the charge end.

Once `hwc_now >= t1_at_charge_start`, the cycle is marked as having achieved crossover. On charge completion with crossover, remaining litres are reset to `full_litres`, the state becomes `full`, and the end-of-charge T1/HwcStorage snapshot becomes the baseline for later standby decay.

## Hot lower-cylinder reference

Two successive independent lower-probe samples at or above 45°C, corroborated by a hot, non-drawing outlet (T1 ≥44°C at the reference), establish the calibrated full estimate at the **first** hot sample.

The probe is not at the physical bottom. This is usable volume to a 40°C outlet cutoff, not vessel capacity or proof of uniform temperature. See [[dhw-capacity]].

On idle recovery, look back up to 24 hours from the fresh Multical sample for the last recorded DHW compressor activity or a distinctly cooler lower zone (5–42°C). Start the thermal sequence there, not at restart. To establish full, require lower history at most 60 s apart. After confirmation only, a bracket up to 90 s may bridge missing lower reads if both lower endpoints agree within 0.5°C and the warm outlet stays within 0.5°C of the bracketing meter sample, with zero flow and an unchanged register throughout. The latest lower read must still be within 60 s. Meter history must remain continuous (at most 25 s between samples). Debit the actual cumulative meter change from that reference; a still-hot probe does not restore drawn litres. No saved litre value establishes the number.

Replay is for a still-warm cylinder: both current probes must be at least 44°C, charge status idle and flow zero. Cold or missing samples, register resets, a draw at the reference, a thermal draw cap or conflicting lower checkpoint block replay. Ordinary live draw and crossover tracking continue unchanged. Thermal-reference rows use model version 3; the API exposes the reference timestamp separately from the crossover flag. No DHW control settings are changed.

## No-crossover completion model

A charge that ends before crossover is interpreted through the temperature gap between T1 and HwcStorage.

The model compares `gap = t1_now - hwc_now` against config thresholds:

- `gap < gap_dissolved` means the thermocline is effectively dissolved, so credit the inferred refill
- `gap > gap_sharp` means the thermocline stayed sharp, so keep the previous remaining litres
- gaps between those thresholds interpolate between unchanged and the inferred refill
- the equality boundaries stay on the interpolation path, so exact `gap_dissolved` and `gap_sharp` do not take the strict outer branches

Without crossover the state is partial. Gap-based credit uses the earlier 177 L inflection estimate (or the selected capacity if lower); it never reduces a higher prior estimate. Re-anchor draw tracking to the credited litres at charge end. No-crossover credits require a previously known estimate; they cannot establish a point after a gap. Gap-based partial-charge credit is not a full reference.

## Draw tracking

Water draws reduce remaining litres even if a charge is happening at the same time.

With a known estimate, the loop applies draw tracking when flow exceeds `draw_flow_min`. It subtracts drawn volume from the last reset point and then applies temperature-based caps:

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

`z2m-hub.toml` provides defaults and sane bounds. At startup, the service loads `recommended_full_litres` from the `dhw_capacity` table in PostgreSQL, takes the max of config and recommended values when the recommendation is sane, and writes the current estimate back to the `dhw` table when live DHW state changes require persistence. Charge completion and draw end each request a write. Draw volume is still calculated from the charge-reset baseline, but a new write requires a register advance since the previous usable sample or a thermal cap that reduces remaining litres. An unchanged idle sample does not write, even when the tank is partially drawn. A failed checkpoint write is retried. At startup and when a numeric estimate is invalidated, write an authoritative row with NULL litres instead of a numeric checkpoint. Bounds are not written as point estimates.

The configured full capacity is 220 L for a verified full charge near 45°C to a 40°C outlet cutoff; see [[dhw-capacity]]. Raising the capacity from 177 L does not increase the saved amount. The deployed 220 L rollout preserved 147.001 L under the previous startup logic; this is a historical result, not proof of zero draw across an interruption.

The runtime contract is one-way and defensive: a sane database recommendation may increase `full_litres`, but it must never decrease it. If the recommendation is absent, stale, or outside sane bounds, z2m-hub keeps the configured capacity.

## Restart recovery

The saved-row restart path reports a range or unknown, never a point. Independently, [[dhw#Hot lower-cylinder reference]] can establish a new temperature-based estimate.

Only the newest `dhw` row (up to 24 hours old) is considered. A NULL marker is authoritative. A usable saved amount is capped at the selected capacity, not rescaled. The first fresh snapshot is the recovery endpoint, not an anchor stamped onto the old estimate.

A numeric row stores write time, T1 and storage, but no meter sample timestamp or serial number. For the single configured Multical stream, infer a bracket only when the register is unchanged across continuous samples from at least 35 seconds before the saved write (covering recent sample age and write delay) through the first fresh startup reading. Require no meter gaps over 15 seconds. Missing values, a backward register, a measured advance, or an unbracketed point are not eligible.

Check heat separately: require recognized non-DHW `Statuscode` and storage history, each covering the bracket at the observed roughly 30-second poll cadence (reject gaps over 60 seconds), with evidence on both sides of the saved write. Both live and historical temperatures must be within 0.5°C of the saved values and require outlet T1 at or above 40°C. This is evidence of stability at sampled resolution, not a reconstruction of the cylinder's thermal profile or proof against an undetectable meter replacement.

An unchanged register supports `[max(0, saved − 10), saved]` litres relative to the saved model estimate. A positive measured advance leaves uncertainty at both ends of the quantized register (a full step can mean roughly 0–20 L of draw), so this path does not display a range after an advance. The dashboard shows at most a 10 L-wide approximate range as of the meter sample, not a promise about water drawn after it. Once a new draw is reflected in the register, the temperatures no longer support the range, a charge starts, or inputs break continuity, report unknown. The range is not restored across a second restart with only an invalidation marker available.

The dashboard and scheduler never receive a midpoint or an implied zero. `GET /api/hot-water` has NULL `remaining_litres` for a range or unknown, and a separate display-only `remaining_litres_range` for a bound. The scheduler reads the newest database row (including NULL) and retains its independent temperature triggers. Until the hub can actually write the marker, a separate scheduler can still see an older eligible numeric row. A tracked crossover completion or an independently verified hot lower-cylinder reference can restore a point estimate.

## Restart gap requirement

After an unobserved interval, report unknown unless the last trustworthy estimate and subsequent measurements justify a useful bound. The implemented restart path is described above.

- Start the interval at the **last trustworthy estimate**, not process shutdown. A new warm T1 proves the outlet is warm, not that the cylinder is full.
- Prefer the change between timestamped readings of the **same monotonic meter** bracketing the interval. Account for its 10 L steps, sampling time and resets. An unchanged register does not rule out a small draw. Account separately for reheating, cooling and invalid temperatures; the meter measures water removed, not heat added.
- Without a trustworthy register pair, a validated maximum tap-side flow `Q` (L/min) bounds the draw by `Q × gap_minutes`. For a previously known range `[L, U]`, with no reheating or material cooling, the remaining interval is `[max(0, L − Q × gap_minutes), U]`. It is not a point estimate. If there is no credible flow ceiling, the range is too wide, or thermal history is unknown, keep the amount unknown until fresh evidence such as a verified full charge.
- **Short-gap replay:** on November 28 the last pre-restart DHW row (18:23:45 UTC) held 157 L. Meter samples from 18:23:40 through 18:24:10 showed 139,840 L, zero flow and T1 near 44.85°C. This supports continuity within meter precision, not exactly zero loss. At the April–November observed peak of 1,167 L/h, 15 s corresponds to 4.9 L; that peak is an illustration, **not** a certified physical limit.
- **Long-gap replay:** June 19, 01:27:10–19:37:30 UTC: the register rose from 115,720 to 115,820 L. About 100 L passed despite zero flow at both endpoints. The near-18-hour hole in charge-status telemetry prevents reconstructing usable litres from that delta alone. Return unknown, not “last estimate minus 100 L”.

The no-meter-pair fallback remains disabled: no validated tap-side flow ceiling has been established. Do not change calibrated capacity or insert historical estimates to paper over a gap.

## Gap reporting release check: 2026-11-28

Both patched services started on pi5data. The hub reported unknown and saved one NULL marker; the scheduler's latest-row query selected it rather than the previous 220 L estimate.

The scheduler started at 22:39:16 UTC and remained disabled, as configured. The hub started at 22:39:33 UTC after the natural charge ended. Its 220 L capacity and config were unchanged, meter telemetry continued, and the Zigbee bridge came online. One transient charge-status read was unavailable and subsequent polls recovered. No charge was forced; the bounded November replay and post-gap crossover recovery were verified in disposable database tests, not forced in production.

Backups on pi5data: `/var/backups/adaptive-heating-mvp/20261128T223839Z-dhw-gap/` and `/var/backups/z2m-hub/20261128T223925Z-dhw-gap/`. Do not roll either service back on its own while a NULL marker can be consumed by the older implementation.
