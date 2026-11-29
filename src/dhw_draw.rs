//! Running balance from one known litre estimate. The two meter channels measure
//! the *same* water. Use the ending flow (L/h) over each elapsed source interval;
//! the register is a cross-check, not another debit. Since the position within
//! the 10 L register step at either endpoint is unknown, total measured draw
//! can be one step either side of the register advance since the anchor.
//!
//! Keep just the signed difference (debited draw minus register advance).
//! Choose the flow debit nearest to the observed flow integral that leaves this
//! difference in [-10, 10]. This lets small draws precede a pulse, and forces
//! a debit when repeated pulses show that flow snapshots missed a draw. No
//! correction credits water back. Temperature and external caps change only
//! usable litres, not this meter accounting.

use crate::{dhw_gap::MeterSample, DhwConfig};

const STEP_L: f64 = 10.0;
const OUTLET_CUTOFF_C: f64 = 40.0;

#[derive(Clone, Copy, Debug)]
struct DrawStart {
    outlet: f64,
    lower: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Balance {
    sample: MeterSample,
    litres: f64,
    difference: f64,
    flow_since_pulse: bool,
    last_lower: Option<f64>,
    draw: Option<DrawStart>,
}

impl Balance {
    pub(super) fn new(sample: MeterSample, litres: f64) -> Option<Self> {
        sample.inputs()?;
        (litres.is_finite() && litres >= 0.0).then_some(Self {
            sample,
            litres,
            difference: 0.0,
            flow_since_pulse: false,
            last_lower: None,
            draw: None,
        })
    }

    pub(super) fn sample(&self) -> MeterSample {
        self.sample
    }

    pub(super) fn litres(&self) -> f64 {
        self.litres
    }

    // A witnessed partial recharge changes useful heat, not the meter's step phase.
    pub(super) fn credit_charge(&mut self, litres: f64) {
        self.litres = self.litres.max(litres);
    }

    pub(super) fn cap(&mut self, limit: f64) {
        if limit.is_finite() && limit >= 0.0 {
            self.litres = self.litres.min(limit);
        }
    }

    pub(super) fn advance(
        &mut self,
        sample: MeterSample,
        lower: Option<f64>,
        cfg: &DhwConfig,
    ) -> bool {
        if !sample.follows(self.sample)
            || lower.is_some_and(|v| !crate::plausible_water_temp(v))
            || [
                cfg.draw_flow_min,
                cfg.hwc_crash_threshold,
                cfg.vol_above_hwc,
            ]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
        {
            return false;
        }
        // follows() validated both rows, including monotonic time and volume.
        let (volume, t1, flow) = sample.inputs().unwrap();
        let (last_volume, last_t1, last_flow) = self.sample.inputs().unwrap();
        if sample.time == self.sample.time {
            // Same register but revised flow/temperature is not a replay.
            return t1 == last_t1 && flow == last_flow;
        }

        let elapsed = (sample.time - self.sample.time).to_std().unwrap();
        let integrated = flow * (elapsed.as_secs_f64() / 3600.0);
        let behind = (volume - last_volume) - self.difference;
        let pulse = volume - last_volume;
        self.flow_since_pulse |= flow > 0.;
        // With no sampled flow at all since the last pulse, the register is our
        // only measurement. Otherwise it reconciles, not replaces, observed flow.
        let measured = if pulse > 0. && !self.flow_since_pulse {
            pulse
        } else {
            integrated
        };
        if pulse > 0. {
            self.flow_since_pulse = false;
        }
        let debit = measured.clamp((behind - STEP_L).max(0.0), (behind + STEP_L).max(0.0));
        self.difference = (debit - behind).clamp(-STEP_L, STEP_L);
        self.litres = (self.litres - debit).max(0.0);

        // The flow threshold gates temperature evidence, never measured volume.
        // Use the hotter of the last idle and first drawing readings at onset:
        // the first flowing row may already show the thermocline passing.
        if flow > cfg.draw_flow_min {
            let start = self.draw.get_or_insert_with(|| DrawStart {
                outlet: last_t1.max(t1),
                lower: match (self.last_lower, lower) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                },
            });
            if let Some(now) = lower {
                let reference = *start.lower.get_or_insert(now);
                if reference - now > cfg.hwc_crash_threshold {
                    self.litres = self.litres.min(cfg.vol_above_hwc);
                }
            }
            let drop = start.outlet - t1;
            // Require two consecutive drawing samples for the absolute cutoff;
            // a lone cool reading at startup/idle isn't a sustained cold outlet.
            if drop > 1.5 || (last_flow > cfg.draw_flow_min && t1 < OUTLET_CUTOFF_C) {
                self.litres = 0.0;
            } else if drop > 0.5 {
                self.litres = self.litres.min(20.0);
            }
        } else {
            self.draw = None;
        }
        self.last_lower = lower;
        self.sample = sample;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    fn cfg() -> DhwConfig {
        crate::HubConfig::default().dhw
    }

    fn row(ms: i64, volume: f64, flow: f64, t1: f64) -> MeterSample {
        MeterSample {
            time: DateTime::from_timestamp_millis(ms).unwrap(),
            volume: Some(volume),
            flow: Some(flow),
            t1: Some(t1),
        }
    }

    #[test]
    // @lat: [[tests#DHW draw tracking]]
    fn six_litre_draw_and_delayed_pulse_are_one_draw() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 2000., 0., 45.), 100.).unwrap();
        // 720 L/h = 0.2 L/s. If a poll period is assumed instead of using
        // source timestamps, neither intermediate balance will be correct.
        for (ms, expected) in [(7500, 98.5), (19_000, 96.2), (30_000, 94.)] {
            assert!(b.advance(row(ms, 2000., 720., 45.), None, &cfg));
            assert!((b.litres() - expected).abs() < 1e-10);
        }
        let pulse = row(40_000, 2010., 0., 45.);
        for _ in 0..3 {
            assert!(b.advance(pulse, None, &cfg));
            assert!((b.litres() - 94.).abs() < 1e-10);
        }
        assert!(b.advance(row(50_000, 2010., 360., 45.), None, &cfg));
        assert!((b.litres() - 93.).abs() < 1e-10);
    }

    #[test]
    fn low_flow_and_external_cap_do_not_wait_for_register() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 0., 0., 45.), cfg.full_litres).unwrap();
        assert!(b.advance(row(25_000, 0., 72., 45.), None, &cfg));
        assert_eq!(b.litres(), cfg.full_litres - 0.5);
        b.cap(100.);
        b.cap(200.);
        assert!(b.advance(row(50_000, 0., 72., 45.), None, &cfg));
        assert_eq!(b.litres(), 99.5);
    }

    #[test]
    fn missed_flow_is_bounded_by_one_register_step_from_anchor() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 2000., 0., 45.), 100.).unwrap();
        for i in 1..=4 {
            let advance = 10. * i as f64;
            assert!(b.advance(row(i * 10_000, 2000. + advance, 0., 45.), None, &cfg));
            assert_eq!(100. - b.litres(), advance);
        }
    }

    #[test]
    fn flow_cannot_run_ahead_by_more_than_one_step() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 0., 0., 45.), 100.).unwrap();
        for (ms, volume, flow, expected) in [
            (10_000, 0., 3600., 90.),
            (20_000, 0., 3600., 90.),
            (30_000, 10., 0., 90.),
            (40_000, 10., 720., 88.),
        ] {
            assert!(b.advance(row(ms, volume, flow, 45.), None, &cfg));
            assert_eq!(b.litres(), expected);
        }
    }

    #[test]
    fn first_draw_uses_pre_draw_lower_at_flat_register_then_debits_from_cap() {
        let mut cfg = cfg();
        cfg.vol_above_hwc = 110.;
        cfg.hwc_crash_threshold = 4.;
        let mut b = Balance::new(row(0, 0., 0., 45.), cfg.full_litres).unwrap();
        assert!(b.advance(row(10_000, 0., 0., 45.), Some(46.), &cfg));
        assert!(b.advance(row(20_000, 0., 360., 45.), Some(42.), &cfg));
        assert_eq!(b.litres(), cfg.full_litres - 1.);
        assert!(b.advance(row(30_000, 0., 360., 45.), Some(41.), &cfg));
        assert_eq!(b.litres(), 110.);
        assert!(b.advance(row(40_000, 0., 360., 45.), Some(40.), &cfg));
        assert_eq!(b.litres(), 109.);
    }

    #[test]
    fn outlet_caps_use_pre_draw_hot_outlet_and_strict_drop_thresholds() {
        let cfg = cfg();
        for (t1, expected) in [(44.5, 219.), (44.49, 20.), (43.5, 20.), (43.49, 0.)] {
            let mut b = Balance::new(row(0, 0., 0., 45.), 220.).unwrap();
            assert!(b.advance(row(10_000, 0., 360., t1), None, &cfg));
            assert_eq!(b.litres(), expected);
            assert!(b.advance(row(20_000, 0., 360., t1), None, &cfg));
            assert_eq!(b.litres(), (expected - 1.).max(0.));
        }
    }

    #[test]
    fn sustained_outlet_cutoff_is_absolute_and_strict() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 0., 0., 39.9), 100.).unwrap();
        for (ms, flow, t1, expected) in [
            (10_000, 0., 39.9, 100.),  // idle
            (20_000, 360., 39.9, 99.), // first drawing sample only
            (30_000, 360., 40., 98.),  // sustained, exactly at cutoff
            (40_000, 360., 39.9, 0.),  // no relative drop large enough
            (50_000, 0., 45., 0.),     // real exhaustion is sticky
        ] {
            assert!(b.advance(row(ms, 0., flow, t1), None, &cfg));
            assert_eq!(b.litres(), expected);
            // In particular, replaying the first cold drawing row is not a
            // second observation establishing sustained flow.
            assert!(b.advance(row(ms, 0., flow, t1), None, &cfg));
            assert_eq!(b.litres(), expected);
        }
    }

    #[test]
    fn zero_is_not_missing_and_invalid_anchors_are_rejected() {
        let s = row(0, 0., 0., 45.);
        let b = Balance::new(s, 0.).unwrap();
        assert_eq!(b.litres(), 0.);
        for litres in [-1., f64::INFINITY, f64::NAN] {
            assert!(Balance::new(s, litres).is_none());
        }
        assert!(Balance::new(MeterSample { volume: None, ..s }, 0.).is_none());
    }

    #[test]
    fn rejects_bad_rows_without_consuming_time_volume_or_thermal_reference() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 20., 0., 45.), 100.).unwrap();
        let last = row(10_000, 20., 360., 45.);
        assert!(b.advance(last, Some(46.), &cfg));
        let next = row(20_000, 20., 360., 45.);
        for (bad, lower) in [
            (row(35_001, 30., 360., 40.), None), // true gap, not just a missed poll
            (row(9000, 20., 360., 45.), None),
            (row(20_000, 19., 360., 45.), None), // reset
            (row(10_000, 30., 360., 45.), None), // conflicting same-time rows
            (row(10_000, 20., 0., 45.), None),
            (row(10_000, 20., 360., 43.), None),
            (MeterSample { flow: None, ..next }, None),
            (MeterSample { t1: None, ..next }, None),
            (row(20_000, f64::NAN, 360., 45.), None),
            (row(20_000, 20., -1., 45.), None),
            (row(20_000, 20., 360., 0.), None),
            (next, Some(f64::INFINITY)),
        ] {
            assert!(!b.advance(bad, lower, &cfg));
            assert_eq!(b.sample().time, last.time);
            assert_eq!(b.sample().inputs(), last.inputs());
            assert_eq!(b.litres(), 99.);
        }
        assert!(b.advance(row(35_000, 20., 360., 44.), None, &cfg)); // 25 s valid
        assert_eq!(b.litres(), 20.);
    }
}
