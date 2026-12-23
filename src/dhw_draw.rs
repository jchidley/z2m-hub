use crate::{
    config::DhwConfig,
    dhw_types::{MeterSample, ValidMeterSample, METER_STEP_LITRES, OUTLET_CUTOFF_C},
    ebus::WaterTemp,
};

#[derive(Clone, Copy, Debug)]
struct DrawStart {
    outlet: WaterTemp,
    lower: Option<WaterTemp>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Balance {
    sample: ValidMeterSample,
    litres: f64,
    difference: f64,
    flow_since_pulse: bool,
    last_lower: Option<WaterTemp>,
    draw: Option<DrawStart>,
}

impl Balance {
    pub(super) fn new(sample: ValidMeterSample, litres: f64) -> Option<Self> {
        (litres.is_finite() && litres >= 0.0).then_some(Self {
            sample,
            litres,
            difference: 0.0,
            flow_since_pulse: false,
            last_lower: None,
            draw: None,
        })
    }

    pub(super) fn sample(&self) -> ValidMeterSample {
        self.sample
    }

    pub(super) fn litres(&self) -> f64 {
        self.litres
    }

    pub(super) fn credit_charge(&mut self, litres: f64) {
        self.litres = self.litres.max(litres);
    }

    pub(super) fn cap(&mut self, limit: f64) {
        if limit.is_finite() && limit >= 0.0 {
            self.litres = self.litres.min(limit);
        }
    }

    // Meter-only rows between polls are not failed probe observations.
    // Preserve the pre-draw reference without dating it as a new reading.
    pub(super) fn advance_intermediate(&mut self, sample: MeterSample, cfg: &DhwConfig) -> bool {
        let previous = self.last_lower;
        let accepted = self.advance(sample, None, cfg);
        self.last_lower = previous;
        accepted
    }

    pub(super) fn advance(
        &mut self,
        sample: MeterSample,
        lower: Option<WaterTemp>,
        cfg: &DhwConfig,
    ) -> bool {
        if !cfg.has_valid_draw_params() {
            return false;
        }
        let Some(next) = sample.validated() else {
            return false;
        };
        if !next.follows(self.sample) {
            return false;
        }
        if next.time() == self.sample.time() {
            return next.t1() == self.sample.t1() && next.flow() == self.sample.flow();
        }

        let elapsed = (next.time() - self.sample.time()).to_std().unwrap();
        let integrated = next.flow() * (elapsed.as_secs_f64() / 3600.0);
        let pulse = next.volume() - self.sample.volume();
        let behind = pulse - self.difference;
        self.flow_since_pulse |= next.flow() > 0.;
        let measured = if pulse > 0. && !self.flow_since_pulse {
            pulse
        } else {
            integrated
        };
        if pulse > 0. {
            self.flow_since_pulse = false;
        }
        let debit = measured.clamp(
            (behind - METER_STEP_LITRES).max(0.0),
            (behind + METER_STEP_LITRES).max(0.0),
        );
        self.difference = (debit - behind).clamp(-METER_STEP_LITRES, METER_STEP_LITRES);
        self.litres = (self.litres - debit).max(0.0);

        if next.flow() > cfg.draw_flow_min {
            let start = self.draw.get_or_insert_with(|| DrawStart {
                outlet: if next.t1().celsius() >= self.sample.t1().celsius() {
                    next.t1()
                } else {
                    self.sample.t1()
                },
                lower: match (self.last_lower, lower) {
                    (Some(a), Some(b)) => Some(if b.celsius() >= a.celsius() { b } else { a }),
                    (a, b) => a.or(b),
                },
            });
            if let Some(now) = lower {
                let reference = *start.lower.get_or_insert(now);
                if reference.celsius() - now.celsius() > cfg.hwc_crash_threshold {
                    self.litres = self.litres.min(cfg.vol_above_hwc);
                }
            }
            let drop = start.outlet.celsius() - next.t1().celsius();
            if drop > 1.5
                || (self.sample.flow() > cfg.draw_flow_min && next.t1().celsius() < OUTLET_CUTOFF_C)
            {
                self.litres = 0.0;
            } else if drop > 0.5 {
                self.litres = self.litres.min(20.0);
            }
        } else {
            self.draw = None;
        }
        self.last_lower = lower;
        self.sample = next;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    fn cfg() -> DhwConfig {
        crate::config::HubConfig::default().dhw
    }

    fn row(ms: i64, volume: f64, flow: f64, t1: f64) -> MeterSample {
        MeterSample {
            time: DateTime::from_timestamp_millis(ms).unwrap(),
            volume: Some(volume),
            flow: Some(flow),
            t1: Some(t1),
        }
    }

    fn wt(c: f64) -> WaterTemp {
        WaterTemp::new(c).unwrap()
    }

    #[test]
    fn six_litre_draw_and_delayed_pulse_are_one_draw() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 2000., 0., 45.).validated().unwrap(), 100.).unwrap();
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
        let mut b =
            Balance::new(row(0, 0., 0., 45.).validated().unwrap(), cfg.full_litres).unwrap();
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
        let mut b = Balance::new(row(0, 2000., 0., 45.).validated().unwrap(), 100.).unwrap();
        for i in 1..=4 {
            let advance = 10. * i as f64;
            assert!(b.advance(row(i * 10_000, 2000. + advance, 0., 45.), None, &cfg));
            assert_eq!(100. - b.litres(), advance);
        }
    }

    #[test]
    fn flow_cannot_run_ahead_by_more_than_one_step() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 0., 0., 45.).validated().unwrap(), 100.).unwrap();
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
        let mut b =
            Balance::new(row(0, 0., 0., 45.).validated().unwrap(), cfg.full_litres).unwrap();
        assert!(b.advance(row(10_000, 0., 0., 45.), Some(wt(46.)), &cfg));
        assert!(b.advance(row(20_000, 0., 360., 45.), Some(wt(42.)), &cfg));
        assert_eq!(b.litres(), cfg.full_litres - 1.);
        assert!(b.advance(row(30_000, 0., 360., 45.), Some(wt(41.)), &cfg));
        assert_eq!(b.litres(), 110.);
        assert!(b.advance(row(40_000, 0., 360., 45.), Some(wt(40.)), &cfg));
        assert_eq!(b.litres(), 109.);
    }

    #[test]
    fn outlet_caps_use_pre_draw_hot_outlet_and_strict_drop_thresholds() {
        let cfg = cfg();
        for (t1, expected) in [(44.5, 219.), (44.49, 20.), (43.5, 20.), (43.49, 0.)] {
            let mut b = Balance::new(row(0, 0., 0., 45.).validated().unwrap(), 220.).unwrap();
            assert!(b.advance(row(10_000, 0., 360., t1), None, &cfg));
            assert_eq!(b.litres(), expected);
            assert!(b.advance(row(20_000, 0., 360., t1), None, &cfg));
            assert_eq!(b.litres(), (expected - 1.).max(0.));
        }
    }

    #[test]
    fn sustained_outlet_cutoff_is_absolute_and_strict() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 0., 0., 39.9).validated().unwrap(), 100.).unwrap();
        for (ms, flow, t1, expected) in [
            (10_000, 0., 39.9, 100.),
            (20_000, 360., 39.9, 99.),
            (30_000, 360., 40., 98.),
            (40_000, 360., 39.9, 0.),
            (50_000, 0., 45., 0.),
        ] {
            assert!(b.advance(row(ms, 0., flow, t1), None, &cfg));
            assert_eq!(b.litres(), expected);
            assert!(b.advance(row(ms, 0., flow, t1), None, &cfg));
            assert_eq!(b.litres(), expected);
        }
    }

    #[test]
    fn zero_is_not_missing_and_invalid_anchors_are_rejected() {
        let s = row(0, 0., 0., 45.);
        let v = s.validated().unwrap();
        let b = Balance::new(v, 0.).unwrap();
        assert_eq!(b.litres(), 0.);
        for litres in [-1., f64::INFINITY, f64::NAN] {
            assert!(Balance::new(v, litres).is_none());
        }
        assert!(MeterSample { volume: None, ..s }.validated().is_none());
    }

    #[test]
    fn rejects_bad_rows_without_consuming_time_volume_or_thermal_reference() {
        let cfg = cfg();
        let mut b = Balance::new(row(0, 20., 0., 45.).validated().unwrap(), 100.).unwrap();
        let last = row(10_000, 20., 360., 45.);
        assert!(b.advance(last, Some(wt(46.)), &cfg));
        let next = row(20_000, 20., 360., 45.);
        assert!(WaterTemp::new(f64::INFINITY).is_none());
        for bad in [
            row(35_001, 30., 360., 40.),
            row(9000, 20., 360., 45.),
            row(20_000, 19., 360., 45.),
            row(10_000, 30., 360., 45.),
            row(10_000, 20., 0., 45.),
            row(10_000, 20., 360., 43.),
            MeterSample { flow: None, ..next },
            MeterSample { t1: None, ..next },
            row(20_000, f64::NAN, 360., 45.),
            row(20_000, 20., -1., 45.),
            row(20_000, 20., 360., 0.),
        ] {
            assert!(!b.advance(bad, None, &cfg));
            assert_eq!(b.sample().time(), last.time);
            assert_eq!(b.sample().as_sample().inputs(), last.inputs());
            assert_eq!(b.litres(), 99.);
        }
        assert!(b.advance(row(35_000, 20., 360., 44.), None, &cfg));
        assert_eq!(b.litres(), 20.);
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn balance_is_monotone_non_increasing_and_non_negative_across_valid_sequences(
                prior in 0.0..=250.0_f64,
                steps in proptest::collection::vec(
                    (
                        1i64..=25_000,
                        0.0..=20.0_f64,
                        0.0..=1500.0_f64,
                        35.0..=55.0_f64,
                        proptest::option::of(40.0..=55.0_f64),
                    ),
                    1..=20,
                ),
            ) {
                let cfg = cfg();
                let mut time_ms = 0i64;
                let mut volume = 1000.0;
                let mut b = Balance::new(row(time_ms, volume, 0.0, 46.0).validated().unwrap(), prior).unwrap();
                let mut prev = b.litres();
                for (dt_ms, delta_vol, flow, t1, lower) in steps {
                    time_ms += dt_ms;
                    volume += delta_vol;
                    prop_assert!(b.advance(row(time_ms, volume, flow, t1), lower.and_then(WaterTemp::new), &cfg));
                    let next = b.litres();
                    prop_assert!(next.is_finite());
                    prop_assert!(next >= 0.0);
                    prop_assert!(next <= prev + 1e-12, "litres rose from {prev} to {next}");
                    prev = next;
                }
            }

            #[test]
            fn balance_net_draw_stays_within_one_step_of_register_advance_without_thermal_caps(
                steps in proptest::collection::vec(
                    (1i64..=25, 0.0..=20.0_f64, 0.0..=1500.0_f64),
                    1..=20,
                ),
            ) {
                let cfg = cfg();
                let prior = 1000.0;
                let start_volume = 2000.0;
                let mut time_ms = 0i64;
                let mut volume = start_volume;
                let mut b = Balance::new(row(time_ms, volume, 0.0, 46.0).validated().unwrap(), prior).unwrap();
                for (dt_s, delta_vol, flow) in steps {
                    time_ms += dt_s * 1000;
                    volume += delta_vol;
                    prop_assert!(b.advance(row(time_ms, volume, flow, 46.0), None, &cfg));
                    let net_draw = prior - b.litres();
                    let reg_advance = volume - start_volume;
                    prop_assert!(
                        (net_draw - reg_advance).abs() <= METER_STEP_LITRES + 1e-9,
                        "net_draw={net_draw}, reg_advance={reg_advance}"
                    );
                }
            }
        }
    }
}
