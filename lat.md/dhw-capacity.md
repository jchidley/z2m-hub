# Usable cylinder capacity

Keep the TOML operating calibration at **220 L** for a verified normal full charge near 45°C. This is a practical estimated usable volume to a sustained 40°C outlet cutoff under observed warm-inlet conditions, not vessel volume, a physical maximum, a cold-inlet minimum, or the amount left after a restart. Evidence below supports the low 220s; it does not justify raising the setting.

## Measurements

April 27 is the clean endpoint. October 21 is corroborating evidence with a 5m43s charge-status gap. Both began after a charge with hot upper and lower sensors and reached the outlet cutoff under sustained flow.

Volumes are on the cylinder side, not mixed shower-head litres. Times are UTC in 2026.

| Draw-down | T1 / lower storage near charge end | Meter register evidence | Estimated flow to sustained 40°C cutoff | T1 immediately before → below cutoff |
|---|---:|---:|---:|---:|
| Apr 26 22:52:44 → Apr 27 11:00:30 | 45.4 / 45.0°C | 220 L advance | **219.4 L** trapezoidal/interpolated; **219–222 L** pulse-anchor bracket | 40.00 → 39.78°C |
| Oct 20 22:56:16 → Oct 21 10:02:00 | 45.5 / 45.0°C | 230 L advance | **226.3 L** trapezoidal/interpolated; **222–224 L** pulse-anchor bracket | 40.63 → 39.66°C |

Both cutoffs persisted under flow. The meter and temperatures were sampled every ten seconds, the register did not decrease, and no earlier draw at ≥100 L/h was below 40°C. The register advances in 10 L steps. Flow integration and pulse anchoring agree encouragingly, but are derived from the same meter stream, not independent measurements or precision bounds. Both events were warm-inlet draws; neither establishes a cold-inlet minimum, physical maximum, or fixture identity.

The eBUS status stream recorded no warm-water compressor operation during either draw-down. April status gaps were at most 44 s. October had a 5m43s status gap; its 36 ten-second heat-pump samples showed heating-circuit flow of 0.858–0.863 m³/h at 28.26–28.33°C, while cumulative DHW yield stayed at 9,007 across the draw-down. This corroborates no DHW reheating but cannot prove no unobserved heat input.

Sensitivity on April 27: the register advanced 210 L to 41°C, 220 L to 40°C and 230 L to 39°C. This is one event measured with three cutoffs, not three independent estimates.

On Oct 12, by contrast, a single continuous draw delivered about 173 L by integrated flow (180 L register advance) and ended at 44.86°C with the tap closing. Such a draw shows what was delivered, **not** the tank’s limit.

## Method and limits

The extended retained record covers **2026-03-19 through 2026-11-30 08:10 UTC**: **4,874,547 meter rows**, with about **38,155 L** of classified integrated flow versus **37,360 L** of cumulative register advance (about 2% difference). This agreement is encouraging for aggregate metering consistency, not an independent validation: both totals derive from the same meter and sensor stream. It does not imply that an individual draw or cutoff volume is accurate to 2%. Numerous draws ended while the outlet was still hot; these establish delivered-volume lower bounds, not full capacity. Repeated samples from the same charge are not independent capacity tests.

The read-only check used `multical`, `ebusd_poll_text.Statuscode`, `ebusd_poll.HwcStorageTemp` and the heat-pump circuit telemetry, not the model’s stored `remaining_litres`.

The earlier Apr 13–Nov 28 screen (1,889,773 meter samples) is historical evidence for candidate discovery, not a current completeness claim. It found 36,592 samples with flow ≥100 L/h, 264 below 40°C; 15 sustained cold runs followed a warm-water status within 48 hours. A recent compressor status alone does not prove a full charge. For a candidate, inspect both temperatures, the meter path, charge completion and inlet regime. Reject partial/cold starts, reheating, incomplete coverage, and repeat crossings from the same charge. A missing inlet reading cannot establish its regime.

The earlier charge-first screen (Apr 1–Nov 28) found 351 candidate near-full starts, but only April 27 passed its strict coverage screen. It required a bracketed compressor run of at least 10 minutes, storage rising at least 1°C to at least 44.5°C, end T1 at least 44°C and within 1.5°C of storage, a 45°C target, and no flow at charge end; it excluded reheat, meter gaps over 30 seconds, and unknown charge-status gaps over 90 seconds. The screen excluded October because of its 5m43s status gap. The independent circuit-flow and unchanged-yield observations make October useful corroboration, but not as strong as April. Neither event establishes a physical maximum.

To reproduce the register advance and original last-sample flow cross-check (220.1 and 226.1 L), set `st` and `en` to either row’s timestamps. For the revised cutoff estimate, integrate adjacent flow samples by their actual timestamps using the trapezoid rule and interpolate the final segment to the 40°C crossing. For the pulse bracket, use the exact register difference between the first and last observed pulses before the cutoff and use integrated flow to bracket the two partial ends. The checked ten-second grid makes the simplified cross-check below useful but it does not reproduce those two revised estimates.

```sql
SELECT max(dhw_volume_v1) - min(dhw_volume_v1) AS register_litres,
       sum(dhw_flow) FILTER (WHERE dhw_t1 >= 40) * 10.0 / 3600 AS hot_flow_litres
FROM multical
WHERE time BETWEEN :'st'::timestamptz AND :'en'::timestamptz;
```

For context, the adjacent `heatpump-analysis/docs/dhw-reference.md` identifies a **300 L nominal** Kingspan AUXSN300ERP with **243 L geometric drawable volume** and an earlier 221 L field observation. The ten old `dhw_inflection` rows detect a temperature slope change, not necessarily exhaustion at 40°C. The nine old `dhw_capacity` recommendations (154–201 L) are not nine independent empty-tank tests.

The configured full-charge calibration is 220 L; adopting it does not publish a database recommendation or refill the cylinder. A maximum across all charge temperatures, waiting times and draw types is not identified. For a cold-mains comparison, capture another independently verified full charge and a sustained bath-like draw to 40°C, with no reheat, continuous meter readings and valid inlet/outlet temperatures. For what remains after an interruption, use [Restart recovery](dhw.md#restart-recovery), not a full-cylinder capacity number.

## Deliberate calibration update

Do not change the setting because the meter briefly reports a value above it, because one draw ended at a chosen temperature, or because a historical `dhw_capacity` recommendation changed. The existing 220 L setting is a calibration, not a continuously learned maximum. A calibration change is a reviewed engineering decision based on repeated comparable draw-downs.

1. **Choose the target condition.** The operating calibration is litres delivered at the cylinder meter from a verified normal full charge near 45°C until outlet T1 remains below 40°C under sustained flow. Record inlet T2 while flowing. Run a cold-inlet test first, such as a bath draw that bypasses heat recovery; retain warm-inlet shower draws as a separate condition, not as interchangeable repeats.
2. **Verify each full start.** Record the warm-water compressor episode and observed idle hand-off, the 45°C target, two successive lower-storage readings at or above 45°C, corroborating non-drawing T1 at or above 44°C, and meter values at charge end. Record the delay from charge completion to draw start. Exclude starts that do not meet these checks or overlap a draw.
3. **Run a controlled, steady draw without reheating.** Keep the draw continuous to a sustained outlet below 40°C; do not drain the vessel. Log source timestamps for T1, T2, flow, cumulative register, compressor status, lower storage, and DHW heat yield through the cutoff. If compressor status is missing, inspect independent heating-circuit telemetry and DHW yield, and mark the event corroborating rather than fully verified when absence of reheat cannot be established. Reject a test with meter gaps over 25 seconds, invalid readings, register decrease/reset, or evidence of reheating.
4. **Report a cutoff curve, not just one number.** For each draw, report cylinder-side litres at 42°C, 41°C, 40°C, and 39°C. At every threshold require the outlet decline to persist under flow, record the bracketing readings and crossing interval, and state the interpolation rule. Show both flow-integrated volume and a register-pulse bracket that accounts for 10 L quantization and partial volume at the start/end. They are two analyses of the same sensor stream, not independent confidence bounds. Keep warm- and cold-inlet results, charge delay, and draw rate alongside the litre figures.
5. **Repeat and decide.** Use multiple independent full-charge/draw cycles under the same declared condition; count charge cycles, not temperature thresholds or draws from one charge, as repeats. Compare the spread and meter-method disagreement with the proposed setting change. If results do not separate a different setting from measurement/repeat variability, keep 220 L and state the uncertainty. Do not claim the tank’s physical maximum or a cold-inlet minimum from warm-inlet evidence.
6. **Update only after review.** If repeated comparable results support a material change, update both `dhw.full_litres` and `dhw.full_litres_max` in `z2m-hub.toml`; the current startup autoload can raise capacity from a recent database recommendation up to the configured maximum. Review that interaction before approving a release. The setting change does not rewrite saved `dhw` history or publish a new database recommendation. Follow the [safe deployment procedure](infrastructure.md#build-and-deploy-path): preserve and verify the prior binary, check compressor/pump/DHW mode immediately before restart, stop if any signal is uncertain or charging, then verify the running binary, service, and live API `full_litres`. Record test evidence and the resulting configuration together.

A full vessel drain is unnecessary and is not the acceptance criterion. This procedure measures repeatable usable delivery for stated conditions, not total vessel volume.

## Heat-pump return temperature

Return is heating-circuit water, not stored domestic water.

At 13:38:48 UTC on November 29 the heat-meter return was 47.36°C, T1 45.24°C and lower storage 43.0°C. One minute before the last DHW compressor report, return was 48.29°C versus T1 46.03°C and lower storage 44.5°C. Lower storage reached 45°C in the following minute. On November 28 at 22:28:05 return had already fallen to 30.31°C while lower storage was 45°C. Status polls and valve transitions are not synchronous. These examples do not validate a return-equals-T1 threshold or a sharp return-temperature rise as a full indication.
