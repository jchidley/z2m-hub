# Usable cylinder capacity

Keep **220 L** for a verified full charge near 45°C to a sustained 40°C outlet cutoff. This is usable cylinder-side water under observed warm-inlet conditions, not vessel volume, mixed shower litres, a cold-inlet minimum or a [restart estimate](dhw.md#recovery).

## Evidence

Times are UTC in 2026. Both draws started hot and reached a sustained cutoff under flow with continuous ten-second meter coverage.

| Draw-down | T1 / lower storage near charge end | Meter register evidence | Estimated flow to sustained 40°C cutoff | T1 immediately before → below cutoff |
|---|---:|---:|---:|---:|
| Apr 26 22:52:44 → Apr 27 11:00:30 | 45.4 / 45.0°C | 220 L advance | **219.4 L** trapezoidal/interpolated; **219–222 L** pulse-anchor bracket | 40.00 → 39.78°C |
| Oct 20 22:56:16 → Oct 21 10:02:00 | 45.5 / 45.0°C | 230 L advance | **226.3 L** trapezoidal/interpolated; **222–224 L** pulse-anchor bracket | 40.63 → 39.66°C |

The eBUS status stream recorded no warm-water compressor operation during either draw-down. April status gaps were at most 44 s. October had a 5m43s status gap; its 36 ten-second heat-pump samples showed heating-circuit flow of 0.858–0.863 m³/h at 28.26–28.33°C, while cumulative DHW yield stayed at 9,007 across the draw-down. This corroborates no DHW reheating but cannot prove no unobserved heat input.

Sensitivity on April 27: the register advanced 210 L to 41°C, 220 L to 40°C and 230 L to 39°C. This is one event measured with three cutoffs, not three independent estimates.

April is the stronger observation. Both estimates use the same Multical stream; the pulse bracket is not an independent confidence interval. Neither a draw ending while the outlet is still hot nor a temperature inflection identifies exhaustion. Heating-circuit return is not stored water and cannot establish a full tank.

## Before changing the setting

1. Obtain multiple comparable full-charge cycles. Prioritise a cold-mains draw bypassing heat recovery; keep warm-inlet results separate. Record inlet T2 under flow, draw rate and delay from charge end.
2. Verify the 45°C target, compressor episode and non-DHW hand-off, two successive lower readings ≥45°C, non-drawing T1 ≥44°C and charge-end register. Reject overlapping draws or incomplete full starts.
3. Draw steadily until T1 stays below 40°C; do not drain the vessel. Log source times for `multical` T1, T2, flow and cumulative register, `ebusd_poll_text.Statuscode`, `ebusd_poll.HwcStorageTemp` and DHW heat yield. Reject meter gaps over 25 s, invalid readings, register reversals or reheating. With missing compressor coverage, check independent circuit data and yield; label uncertain cases corroborating only.
4. Report sustained crossings at 42, 41, 40 and 39°C with their bracketing samples. Integrate adjacent flows using actual intervals and the trapezoid rule, interpolating the final segment to each cutoff. Cross-check the register difference between first and last pulses before cutoff, bounding both partial ends with integrated flow. Allow for 10 L steps.
5. Count independent cycles, not crossings. Compare repeat variability and method disagreement before proposing a change. Without a material difference, retain 220 L.
6. After review, update both `dhw.full_litres` and `dhw.full_litres_max` in [z2m-hub.toml](../z2m-hub.toml). Check [startup autoload](dhw.md#capacity-and-charge), follow the [release procedure](operations.md#release) and record test evidence, installed configuration and live `full_litres`. Do not rewrite history or publish a database recommendation as part of a config change.
