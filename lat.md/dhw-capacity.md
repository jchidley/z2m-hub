# Usable cylinder capacity

Around **220 L at a 40°C outlet cutoff** is supported by household draws after charging to about 45°C. This is an observed usable volume under those conditions, not the vessel size, a guaranteed minimum, or the amount left after a restart.

## Measurements

April 27 is the clean endpoint. October 21 is supporting evidence only: its charge-status log has a gap. Both started with hot upper and lower sensors and reached the cutoff under sustained flow.

Volumes are on the cylinder side, not mixed shower-head litres. Times are UTC in 2026.

| Last warm-water compressor report → first T1 below 40°C during draw | T1 / lower storage near charge end | Cumulative meter advance | Integrated flow with T1 ≥40°C | T1 immediately before → at crossing |
|---|---:|---:|---:|---:|
| Apr 26 22:52:44 → Apr 27 11:00:30 | 45.4 / 45.0°C | 220 L | 220.1 L | 40.00 → 39.78°C |
| Oct 20 22:56:16 → Oct 21 10:02:00 | 45.5 / 45.0°C | 230 L | 226.1 L | 40.63 → 39.66°C |

Both drops persisted under flow. In each interval the meter and temperatures were present every ten seconds, the register did not decrease, and no earlier draw at ≥100 L/h was below 40°C. The meter counts in 10 L steps; the two volume columns are cross-checks, not precise independent measurements. The outlet and inlet are separate probes. Most delivered volume in both cases had inlet T2 ≥20°C, consistent with warm inlet conditions; neither proves cold-mains bath capacity or fixture identity.

The eBUS status stream had no reported warm-water compression after either start. In April its largest interval was 44 s. In October there was a 5m43s status gap: across it all 36 ten-second heat-pump samples showed heating-circuit flow of 0.858–0.863 m³/h at 28.26–28.33°C, and the cumulative DHW yield stayed at 9,007 across the draw-down. This supports, but cannot prove, absence of unobserved heat input.

Sensitivity on April 27: the register advanced 210 L to 41°C, 220 L to 40°C and 230 L to 39°C. This is one event measured with three cutoffs, not three independent estimates.

On Oct 12, by contrast, a single continuous draw delivered about 173 L by integrated flow (180 L register advance) and ended at 44.86°C with the tap closing. Such a draw shows what was delivered, **not** the tank’s limit.

## Method and limits

The read-only check used `multical`, `ebusd_poll_text.Statuscode`, `ebusd_poll.HwcStorageTemp` and the heat-pump circuit telemetry, not the model’s stored `remaining_litres`.

Screen Apr 13 00:00 through Nov 28 19:20 UTC (exclusive). Of 1,889,773 meter samples, 36,592 had flow ≥100 L/h, 264 of those had T1 <40°C. Group consecutive sub-40°C draw samples on the ten-second grid; 15 runs had at least three samples and a warm-water status in the preceding 48 h. A run is not an independent capacity test. Reject starts that are cold or only partly charged, draws while still reheating, incomplete coverage and repeat crossings from the same charge. Inspect both sensors, register continuity, charge history and the samples around each remaining endpoint. Missing temperatures are not zero; a missing inlet reading cannot establish the inlet regime.

A separate charge-first screen (Apr 1 00:00 to Nov 28 19:25 UTC) found 351 near-full starts. It required a bracketed compressor run of ≥10 minutes, storage rising ≥1°C to ≥44.5°C, end T1 ≥44°C within 1.5°C of storage, a 45°C target, and no flow at the end. Stop on reheat, missing meter coverage (>30 s) or unknown charge status (>90 s). Require sustained draw before and through the 40°C crossing. Of 351 windows, 236 stopped at reheat, 74 at unknown status, 38 at missing meter data, one at the export end, one at an unqualified cold reading, and **one at a qualifying endpoint: April 27**. None qualified within six hours of charging. The October window was rightly excluded by that screen; the heat-pump cross-check above explains why it is still useful corroboration. Neither approach establishes the physical maximum.

To reproduce the volume columns, set `st` and `en` to the two timestamps in either row. The last-sample flow sum includes only recorded samples before or at the crossing, with ten seconds per sample; it is valid here because the grid was checked for gaps.

```sql
SELECT max(dhw_volume_v1) - min(dhw_volume_v1) AS register_litres,
       sum(dhw_flow) FILTER (WHERE dhw_t1 >= 40) * 10.0 / 3600 AS hot_flow_litres
FROM multical
WHERE time BETWEEN :'st'::timestamptz AND :'en'::timestamptz;
```

For context, the adjacent `heatpump-analysis/docs/dhw-reference.md` identifies a **300 L nominal** Kingspan AUXSN300ERP with **243 L geometric drawable volume** and an earlier 221 L field observation. The ten old `dhw_inflection` rows detect a temperature slope change, not necessarily exhaustion at 40°C. The nine old `dhw_capacity` recommendations (154–201 L) are not nine independent empty-tank tests.

The configured full-charge calibration is 220 L; adopting it does not publish a database recommendation or refill the cylinder. A maximum across all charge temperatures, waiting times and draw types is not identified. For a cold-mains comparison, capture another independently verified full charge and a sustained bath-like draw to 40°C, with no reheat, continuous meter readings and valid inlet/outlet temperatures. For what remains after an interruption, use [[dhw#Restart recovery]], not a full-cylinder capacity number.

## Heat-pump return temperature

Return is heating-circuit water, not stored domestic water.

At 13:38:48 UTC on November 29 the heat-meter return was 47.36°C, T1 45.24°C and lower storage 43.0°C. One minute before the last DHW compressor report, return was 48.29°C versus T1 46.03°C and lower storage 44.5°C. Lower storage reached 45°C in the following minute. On November 28 at 22:28:05 return had already fallen to 30.31°C while lower storage was 45°C. Status polls and valve transitions are not synchronous. These examples do not validate a return-equals-T1 threshold or a sharp return-temperature rise as a full indication.
