use super::*;
use crate::http::{api_hot_water, test_app_state};
use crate::pg::{
    dhw_write_row,
    tests::{dead_test_pg, unreachable_pg_config, FakePg},
    DhwCheckpoint, ReconnectingPg,
};
use axum::{extract::State, Json};

pub(crate) fn test_cfg() -> DhwConfig {
    DhwConfig {
        full_litres: 177.0,
        t1_decay_rate: 0.25,
        reduced_t1: 42.0,
        hwc_crash_threshold: 5.0,
        vol_above_hwc: 148.0,
        draw_flow_min: 100.0,
        gap_sharp: 3.5,
        gap_dissolved: 1.5,
        full_litres_min: 160.0,
        full_litres_max: 220.0,
    }
}

pub(crate) fn sample(time: DateTime<Utc>, volume: f64, t1: f64) -> MeterSample {
    MeterSample {
        time,
        volume: Some(volume),
        t1: Some(t1),
        flow: Some(0.0),
    }
}

fn wt(c: f64) -> WaterTemp {
    WaterTemp::new(c).unwrap()
}

impl DhwState {
    pub(crate) fn set_point(&mut self, m: MeterSample, litres: f64) {
        self.last_meter_time = Some(m.time);
        self.cursor = m.validated();
        self.quantity = Quantity::Known(Balance::new(m.validated().unwrap(), litres).unwrap());
    }
    pub(crate) fn test_litres(&mut self, litres: f64) {
        let m = self
            .last_sample()
            .unwrap_or_else(|| sample(Utc::now(), 1000., 50.).validated().unwrap());
        self.quantity = Quantity::Known(Balance::new(m, litres).unwrap());
    }
}

pub(crate) fn test_state() -> DhwState {
    let mut s = DhwState::new(177.);
    s.set_point(sample(Utc::now(), 1000., 50.), 100.);
    s.test_temperatures(48., 50.);
    s.test_phase(DhwChargeState::Full, false);
    s.charge_status_unavailable = false;
    s
}

impl DhwState {
    pub(crate) fn lose_heat_after_point(&mut self, next: MeterSample) {
        break_dhw_continuity(self);
        apply_dhw_sample(
            self,
            &test_cfg(),
            Some(next),
            next.time,
            ChargeStatus::Unknown,
            None,
        );
        remember_phone_estimate(self, next.time);
    }

    pub(crate) fn test_temperatures(&mut self, lower: f64, effective: f64) {
        self.current_hwc = Some(wt(lower));
        self.effective_t1 = effective;
    }

    pub(crate) fn test_phase(&mut self, state: DhwChargeState, crossover_achieved: bool) {
        self.charge_phase = match state {
            DhwChargeState::ChargingBelow | DhwChargeState::ChargingUniform => {
                ChargePhase::Active {
                    t1_at_start: self.last_sample().unwrap().t1(),
                    had_draw: false,
                    crossover: (state == DhwChargeState::ChargingUniform).then(|| {
                        Balance::new(self.last_sample().unwrap(), self.full_litres).unwrap()
                    }),
                }
            }
            _ => ChargePhase::Idle {
                state: match state {
                    DhwChargeState::Full => IdleState::Full,
                    DhwChargeState::Partial => IdleState::Partial,
                    _ => IdleState::Standby,
                },
                crossover_achieved,
            },
        };
    }
}

#[test]
fn recovered_gap_replays_every_intermediate_row() {
    let cfg = test_cfg();
    let end = Utc::now();
    let base = sample(end - TimeDelta::seconds(60), 1000., 46.);
    let current = sample(end, 1000., 46.);
    for age in [25, 26, 30, 60] {
        for partial in [false, true] {
            let mut s = DhwState::new(220.);
            let now = end + TimeDelta::seconds(age);
            apply_dhw_sample(&mut s, &cfg, Some(current), now, ChargeStatus::Idle, None);
            s.install_gap(dhw_gap::test_gap(base, current, end, end, &cfg));
            assert!(visible_dhw_range(&s, now).is_some());
            let mut cold = sample(end + TimeDelta::seconds(2), 1000., 39.);
            if partial {
                cold.flow = None;
            }
            let warm = sample(now, 1000., 46.);
            advance_intermediate_rows(
                &mut s,
                &cfg,
                &[
                    current,
                    cold,
                    warm,
                    sample(now + TimeDelta::seconds(2), 1000., 46.),
                ],
            );
            assert!(
                matches!(s.quantity, Quantity::Unknown),
                "age={age} partial={partial}"
            );
        }
    }
}

#[test]
fn corrupt_storage_and_status_do_not_cap_or_credit_and_recover_cleanly() {
    let cfg = test_cfg();
    let start = Utc::now();
    let row = |sec, flow| MeterSample {
        flow: Some(flow),
        ..sample(start + TimeDelta::seconds(sec), 1000., 46.)
    };
    let mut s = DhwState::new(177.);
    s.set_point(row(0, 0.), 177.);
    let tick = |s: &mut DhwState, sec, flow, status, lower| {
        let m = row(sec, flow);
        apply_dhw_sample(s, &cfg, Some(m), m.time, status, lower);
    };

    // Baseline idle reading establishes pre-draw lower temperature at 45 C.
    tick(&mut s, 0, 0., ChargeStatus::Idle, WaterTemp::parse("45.0"));
    assert_eq!(s.quantity.litres(), Some(177.));

    // Corrupt storage and Status01 replies during draw leave heat unavailable
    // without triggering a false 148 L cap while measured debits continue.
    for (sec, raw_lower, raw_status) in [
        (10, "5.55452e-39", "50.0;37.5;0.0;55.0;49.0;off"),
        (20, "9.01035e-43", "50.0;37.5;0.0;55.0;49.0;off"),
        (30, "2.15352e-41", "50.0;37.5;0.0;55.0;49.0;off"),
        (40, "44.5", "50.0;37.5;2.15352e-41;55.0;49.0;hwc"),
    ] {
        let lower = WaterTemp::parse(raw_lower);
        let status = crate::ebus::classify_charge_status(Some(raw_status));
        assert!(lower.is_none() || status == ChargeStatus::Unknown);
        tick(&mut s, sec, 360., status, lower);
        let DhwCheckpoint::Known(checkpoint) = s.checkpoint() else {
            panic!("expected known checkpoint at {sec}s");
        };
        assert_eq!(checkpoint.charge_state, "unknown");
        if lower.is_none() {
            assert_eq!(checkpoint.hwc_storage, None);
            assert_eq!(checkpoint.bottom_zone_hot, None);
        }
    }
    assert_eq!(s.quantity.litres(), Some(173.));

    // Recovery to 44.5 C restores heat tracking without losing the pre-draw 45 C baseline.
    tick(
        &mut s,
        50,
        360.,
        ChargeStatus::Idle,
        WaterTemp::parse("44.5"),
    );
    assert_eq!(s.quantity.litres(), Some(172.));
    let DhwCheckpoint::Known(checkpoint) = s.checkpoint() else {
        panic!("expected recovered checkpoint");
    };
    assert_eq!(checkpoint.hwc_storage, Some(44.5));
    assert_eq!(checkpoint.bottom_zone_hot, Some(true));
    assert_ne!(checkpoint.charge_state, "unknown");

    // Genuine drop below 45 - 5 = 40 C caps at 148 L.
    tick(
        &mut s,
        60,
        360.,
        ChargeStatus::Idle,
        WaterTemp::parse("39.0"),
    );
    assert_eq!(s.quantity.litres(), Some(148.));

    // Corrupt storage or Status01 mid-charge breaks charge tracking so completion cannot credit.
    for (bad_lower, bad_status) in [
        (WaterTemp::parse("5.55452e-39"), ChargeStatus::Active),
        (
            WaterTemp::parse("46.0"),
            crate::ebus::classify_charge_status(Some("50.0;37.5;2.15352e-41;55.0;49.0;hwc")),
        ),
    ] {
        let mut s = DhwState::new(220.);
        s.set_point(row(0, 0.), 100.);
        tick(&mut s, 0, 0., ChargeStatus::Idle, WaterTemp::parse("42.0"));
        tick(
            &mut s,
            10,
            0.,
            ChargeStatus::Active,
            WaterTemp::parse("46.0"),
        );
        tick(&mut s, 20, 0., bad_status, bad_lower);
        tick(&mut s, 30, 0., ChargeStatus::Idle, WaterTemp::parse("46.0"));
        assert_eq!(s.quantity.litres(), Some(100.));
        assert!(!s.crossover_achieved());
    }

    // Corrupt heat readings lasting longer than 3 minutes invalidate the point.
    let mut s = DhwState::new(177.);
    s.set_point(row(0, 0.), 120.);
    tick(&mut s, 0, 0., ChargeStatus::Idle, WaterTemp::parse("44.5"));
    let mut sec = 10;
    while sec <= 180 {
        tick(
            &mut s,
            sec,
            0.,
            ChargeStatus::Idle,
            WaterTemp::parse("2.15352e-41"),
        );
        assert_eq!(s.quantity.litres(), Some(120.));
        sec += 10;
    }
    tick(
        &mut s,
        190,
        0.,
        ChargeStatus::Idle,
        WaterTemp::parse("2.15352e-41"),
    );
    assert!(matches!(s.quantity, Quantity::Unknown));
}

#[test]
fn december_draw_reconciles_register_and_one_lower_cap() {
    let cfg = crate::config::HubConfig::default().dhw;
    let mut s = DhwState::new(220.);
    let mut uncapped = None;
    let mut integrated = 0.;
    let mut writes = 0;
    let mut last = None;
    let mut charging = false;
    // Source buckets are not checkpoint times. Replay the inferred pairing,
    // not an invented lower-probe series in the no-write intervals.
    for line in include_str!("../../tests/fixtures/dhw-2026-12-06.csv")
        .lines()
        .skip(1)
    {
        let fields: Vec<_> = line.split(',').collect();
        let [time, flow, volume, outlet, lower, expected, written] = fields.as_slice() else {
            panic!("{line}")
        };
        let time: DateTime<Utc> = format!("2026-12-06T{time}Z").parse().unwrap();
        let flow: f64 = flow.parse().unwrap();
        let meter = MeterSample {
            flow: Some(flow),
            ..sample(time, volume.parse().unwrap(), outlet.parse().unwrap())
        };
        if last.is_none() {
            s.set_point(meter, 220.);
            s.test_phase(DhwChargeState::Full, true);
            uncapped = Balance::new(meter.validated().unwrap(), 220.);
        } else {
            assert_eq!(Some(time - TimeDelta::seconds(10)), last);
            integrated += flow / 360.;
        }
        last = Some(time);
        let control = uncapped.as_mut().unwrap();
        assert!(control.advance(meter, None, &cfg));
        charging |= *written == "15:07:16";
        let status = if charging {
            ChargeStatus::Active
        } else {
            ChargeStatus::Idle
        };
        let probe = lower.parse().ok().map(wt);
        let write = apply_dhw_sample(
            &mut s,
            &cfg,
            Some(meter),
            time + TimeDelta::seconds(16),
            status,
            probe,
        );
        assert_eq!(write, !expected.is_empty(), "{line}");
        if write {
            writes += 1;
            let litres = s.quantity.litres().unwrap();
            assert!(
                (litres - expected.parse::<f64>().unwrap()).abs() < 1e-8,
                "{line}"
            );
            let cap = if charging { 17.901220703125 } else { 0. };
            assert!((control.litres() - litres - cap).abs() < 1e-8, "{line}");
        }
    }
    assert_eq!(writes, 95);
    assert!((integrated - 104.08055556).abs() < 1e-8);
    assert!((uncapped.unwrap().litres() - 119.99823134).abs() < 1e-8);
    assert_eq!(s.charge_state(), DhwChargeState::ChargingBelow);
}

#[test]
fn intermediate_idle_rows_preserve_pre_draw_lower() {
    let cfg = test_cfg();
    let start = Utc::now();
    let row = |sec, flow| MeterSample {
        flow: Some(flow),
        ..sample(start + TimeDelta::seconds(sec), 1000., 46.)
    };
    for (lower, expected) in [(41., 176.), (40.99, 148.)] {
        let mut s = DhwState::new(177.);
        s.set_point(row(0, 0.), 177.);
        let tick = |s: &mut DhwState, m: MeterSample, temp| {
            apply_dhw_sample(s, &cfg, Some(m), m.time, ChargeStatus::Idle, Some(wt(temp)));
        };
        tick(&mut s, row(2, 0.), 46.);
        let latest = row(16, 360.);
        advance_intermediate_rows(
            &mut s,
            &cfg,
            &[row(4, 0.), row(6, 0.), row(11, 360.), latest],
        );
        tick(&mut s, latest, lower);
        assert_eq!(s.quantity.litres(), Some(expected));
        tick(&mut s, row(26, 360.), lower);
        assert_eq!(s.quantity.litres(), Some(expected - 1.));
    }
}

#[test]
fn gap_visibility_tracks_each_live_to_archive_transition() {
    let cfg = test_cfg();
    let from = Utc::now();
    let end = from + TimeDelta::seconds(240);
    let current = sample(end, 1000., 46.);
    let mut s = DhwState::new(220.);
    s.install_gap(dhw_gap::test_gap(
        sample(from, 1000., 46.),
        current,
        from + TimeDelta::seconds(60),
        from + TimeDelta::seconds(100),
        &cfg,
    ));
    for (offset, status, lower, visible) in [
        (0, ChargeStatus::Idle, Some(wt(41.2)), true),
        (1, ChargeStatus::Unknown, Some(wt(41.2)), false),
        (10, ChargeStatus::Idle, None, true),
        (11, ChargeStatus::Idle, None, false),
        (12, ChargeStatus::Idle, Some(wt(41.2)), true),
        (13, ChargeStatus::Active, Some(wt(41.2)), false),
    ] {
        let now = end + TimeDelta::seconds(offset);
        apply_dhw_sample(&mut s, &cfg, Some(current), now, status, lower);
        assert_eq!(
            visible_dhw_range(&s, now).is_some(),
            visible,
            "tick {offset}"
        );
    }
}

proptest::proptest! {
    #[test]
    fn refresh_preserves_live_caps_across_draws_and_outages(
        steps in proptest::collection::vec((0u8..4, proptest::bool::ANY, proptest::bool::ANY), 1..12)
    ) {
        let cfg = test_cfg();
        let from = Utc::now();
        let base = sample(from, 1000., 46.);
        let mut now = from + TimeDelta::seconds(20);
        let mut meter = sample(now, 1000., 46.);
        let mut s = DhwState::new(220.);
        s.install_gap(dhw_gap::test_gap(base, meter, now, now, &cfg));
        apply_dhw_sample(&mut s, &cfg, Some(meter), now, ChargeStatus::Idle, Some(wt(40.5)));
        let mut expected = LitresRange {min: 0., max: 148.};
        assert_eq!(visible_dhw_range(&s, now).unwrap().1, expected);
        let mut moved = 0.;
        for (steps, outage, refresh) in steps {
            now += TimeDelta::seconds(10);
            moved += f64::from(steps) * 10.;
            meter = sample(now, 1000. + moved, 46.);
            if outage {
                apply_dhw_sample(&mut s, &cfg, None, now, ChargeStatus::Unknown, None);
                assert!(visible_dhw_range(&s, now).is_none());
            }
            apply_dhw_sample(&mut s, &cfg, Some(meter), now, ChargeStatus::Idle, Some(wt(41.2)));
            if outage || refresh || visible_dhw_range(&s, now).is_none() {
                s.install_gap(dhw_gap::test_gap(base, meter, now, now, &cfg));
            }
            expected.max = (148. - (moved - 10.).max(0.)).max(0.);
            proptest::prop_assert_eq!(visible_dhw_range(&s, now).unwrap().1, expected);
        }
    }
}

#[test]
fn partial_credit_interpolates_but_never_claims_calibrated_full() {
    let cfg = test_cfg();
    for (gap, expected) in [(1., 177.), (1.5, 177.), (2.5, 128.5), (3.5, 80.), (4., 80.)] {
        assert_eq!(partial_charge_litres(80., 220., gap, &cfg), expected);
    }
    assert_eq!(partial_charge_litres(200., 220., 1., &cfg), 200.);
}

fn after_hours(s: &mut DhwState, hours: u64) -> Instant {
    let observed = Instant::now();
    s.charge_end = Some(ChargeEnd {
        outlet: wt(50.),
        observed,
        age_at_observation: Duration::ZERO,
    });
    observed + Duration::from_secs(hours * 3600)
}

#[test]
fn recovered_charge_includes_archive_age_before_monotonic_decay() {
    let cfg = test_cfg();
    let mut s = test_state();
    let now = Instant::now();
    let at = Utc::now() - TimeDelta::hours(3);
    let r = dhw_hot::Reference {
        at,
        t1: wt(50.),
        volume: 1000.,
        lower: 46.,
    };
    let b = Balance::new(sample(Utc::now(), 1000., 50.).validated().unwrap(), 177.).unwrap();
    apply_hot_reference(&mut s, r, b, Duration::from_secs(10800), now, &cfg);
    assert_eq!(s.effective_t1, 49.25);
    assert_eq!(s.charge_state(), DhwChargeState::Standby);
    apply_standby_decay(&mut s, &cfg, now + Duration::from_secs(3600));
    assert_eq!(s.effective_t1, 49.);
}

#[test]
fn standby_decay_no_charge_end_time_is_noop() {
    let cfg = test_cfg();
    let mut s = test_state();
    s.charge_end = None;
    s.effective_t1 = 50.0;
    s.test_phase(DhwChargeState::Full, false);

    apply_standby_decay(&mut s, &cfg, Instant::now());

    assert_eq!(s.effective_t1, 50.0);
    assert_eq!(s.charge_state(), DhwChargeState::Full);
}

#[test]
fn standby_decay_at_exact_two_hours_marks_standby() {
    let cfg = test_cfg();
    let mut s = test_state();
    s.test_phase(DhwChargeState::Full, false);

    let now = after_hours(&mut s, 2);
    apply_standby_decay(&mut s, &cfg, now);

    assert_eq!(s.effective_t1, 49.5);
    assert_eq!(s.charge_state(), DhwChargeState::Standby);
}

#[test]
fn standby_decay_below_reduced_t1_sets_standby() {
    let cfg = test_cfg();
    let mut s = test_state();
    let now = after_hours(&mut s, 40);
    s.test_phase(DhwChargeState::Full, false);

    apply_standby_decay(&mut s, &cfg, now);

    assert!(s.effective_t1 < cfg.reduced_t1);
    assert_eq!(s.charge_state(), DhwChargeState::Standby);
}

#[test]
fn standby_decay_under_2h_preserves_full_state() {
    let cfg = test_cfg();
    let mut s = test_state();
    let now = after_hours(&mut s, 1);
    s.test_phase(DhwChargeState::Full, false);

    apply_standby_decay(&mut s, &cfg, now);

    assert!(s.effective_t1 > cfg.reduced_t1);
    assert_eq!(s.charge_state(), DhwChargeState::Full);
}

#[test]
fn standby_decay_does_not_override_charging_state_after_two_hours() {
    let cfg = test_cfg();
    let mut s = test_state();
    s.test_phase(DhwChargeState::ChargingBelow, false);

    let now = after_hours(&mut s, 3);
    apply_standby_decay(&mut s, &cfg, now);

    assert_eq!(s.effective_t1, 49.25);
    assert_eq!(s.charge_state(), DhwChargeState::ChargingBelow);
}

#[test]
fn standby_decay_below_reduced_t1_does_not_override_active_charging_state() {
    let cfg = test_cfg();
    let mut s = test_state();
    s.test_phase(DhwChargeState::ChargingUniform, false);

    let now = after_hours(&mut s, 40);
    apply_standby_decay(&mut s, &cfg, now);

    assert!(s.effective_t1 < cfg.reduced_t1);
    assert_eq!(s.charge_state(), DhwChargeState::ChargingUniform);
}

#[test]
fn autoload_applies_max_when_in_sane_range() {
    assert_eq!(apply_autoload(150.0, 177.0, 100.0, 250.0), Some(177.0));
    assert_eq!(apply_autoload(177.0, 150.0, 100.0, 250.0), Some(177.0));
    assert_eq!(apply_autoload(177.0, 177.0, 100.0, 250.0), Some(177.0));
}

#[test]
fn autoload_rejects_outside_sane_bounds() {
    assert_eq!(apply_autoload(177.0, 300.0, 100.0, 250.0), None);
    assert_eq!(apply_autoload(177.0, 50.0, 100.0, 250.0), None);
}

#[test]
fn autoload_accepts_at_exact_boundaries() {
    assert_eq!(apply_autoload(80.0, 100.0, 100.0, 250.0), Some(100.0));
    assert_eq!(apply_autoload(177.0, 250.0, 100.0, 250.0), Some(250.0));
}

#[tokio::test]
async fn small_draw_during_charge_and_bus_dropout_reaches_the_phone_once() {
    let app = test_app_state(dead_test_pg());
    let cfg = test_cfg();
    let start = Utc::now() - TimeDelta::seconds(100);
    let mut s = app.dhw_state.lock().await;
    s.clear_quantity();
    s.full_litres = 220.;
    let tick = |s: &mut DhwState, sec: i64, vol, flow, status, lower: Option<f64>| {
        let time = start + TimeDelta::seconds(sec);
        apply_dhw_sample(
            s,
            &cfg,
            Some(MeterSample {
                flow: Some(flow),
                ..sample(time, vol, 46.)
            }),
            time,
            status,
            lower.and_then(WaterTemp::new),
        )
    };
    use ChargeStatus::*;
    tick(&mut s, 0, 1000., 0., Idle, Some(42.));
    tick(&mut s, 10, 1000., 0., Active, Some(42.));
    tick(&mut s, 20, 1000., 0., Active, Some(46.));
    assert!(s.quantity.litres().is_none());
    tick(&mut s, 30, 1000., 360., Active, Some(46.));
    assert!(tick(&mut s, 40, 1000., 360., Idle, Some(46.)));
    assert_eq!(s.quantity.litres(), Some(218.));
    for sec in [50, 60, 70, 80] {
        assert!(tick(&mut s, sec, 1000., 360., Unknown, None));
    }
    assert!(!tick(&mut s, 80, 1000., 360., Unknown, None));
    let DhwCheckpoint::Known(row) = dhw_write_row(&s) else {
        panic!("expected known row");
    };
    assert_eq!(row.hwc_storage, None);
    drop(s);
    let Json(view) = api_hot_water(State(app.clone())).await;
    assert_eq!(view["remaining_litres"], 214.);
    assert_eq!(view["charge_state"], "unknown");
    assert!(view["hwc_storage"].is_null());
    let mut s = app.dhw_state.lock().await;
    assert!(tick(&mut s, 90, 1010., 0., Idle, Some(43.5)));
    let DhwCheckpoint::Known(row) = dhw_write_row(&s) else {
        panic!("expected known row");
    };
    assert_eq!(row.remaining_litres, 214.);
    assert!(!tick(&mut s, 100, 1010., 0., Idle, Some(43.5)));
    drop(s);
    let Json(view) = api_hot_water(State(app)).await;
    assert_eq!(view["remaining_litres"], 214.);
    assert!(view["last_known_estimate"].is_null());
}

#[test]
fn draw_in_a_known_partial_charge_survives_until_idle_completion() {
    let cfg = test_cfg();
    let mut s = test_state();
    let at = Utc::now();
    let m = |sec, flow| MeterSample {
        flow: Some(flow),
        ..sample(at + TimeDelta::seconds(sec), 1000., 46.)
    };
    s.set_point(m(0, 0.), 120.);
    let tick = |s: &mut DhwState, sec, flow, status| {
        apply_dhw_sample(
            s,
            &cfg,
            Some(m(sec, flow)),
            m(sec, flow).time,
            status,
            Some(wt(44.8)),
        )
    };
    tick(&mut s, 0, 0., ChargeStatus::Idle);
    tick(&mut s, 10, 0., ChargeStatus::Active);
    assert!(tick(&mut s, 20, 360., ChargeStatus::Active));
    assert_eq!(s.quantity.litres(), Some(119.));
    let window = [m(20, 360.), m(30, 360.), m(40, 0.)];
    assert!(advance_intermediate_rows(&mut s, &cfg, &window));
    tick(&mut s, 40, 0., ChargeStatus::Active);
    tick(&mut s, 50, 0., ChargeStatus::Idle);
    assert_eq!(s.quantity.litres(), Some(118.));
}

#[test]
fn missing_heat_never_refills_or_carries_a_point_across_a_long_gap() {
    let mut s = test_state();
    let cfg = test_cfg();
    let start = Utc::now();
    let m = sample(start, 1000., 45.);
    s.set_point(m, 120.);
    for i in 0..=22 {
        let time = start + TimeDelta::seconds(i * 10);
        let status = match i {
            0 | 4 | 22 => ChargeStatus::Idle,
            1 | 3 => ChargeStatus::Active,
            _ => ChargeStatus::Unknown,
        };
        apply_dhw_sample(
            &mut s,
            &cfg,
            Some(MeterSample { time, ..m }),
            time,
            status,
            Some(wt(45.)),
        );
        if i <= 21 {
            assert_eq!(s.quantity.litres(), Some(120.));
        }
    }
    for i in 23..=42 {
        let time = start + TimeDelta::seconds(i * 10);
        apply_dhw_sample(
            &mut s,
            &cfg,
            Some(MeterSample { time, ..m }),
            time,
            ChargeStatus::Unknown,
            None,
        );
    }
    assert!(s.quantity.litres().is_none());
}

#[test]
fn partial_end_with_meter_step_and_cool_crossover_cannot_invent_a_refill() {
    let cfg = test_cfg();
    for (t1, lower, step) in [(46., 42., 20.), (35., 35., 0.)] {
        let mut s = test_state();
        let at = Utc::now();
        s.set_point(sample(at, 1000., t1), 120.);
        for (i, status, vol) in [
            (0, ChargeStatus::Idle, 1000.),
            (1, ChargeStatus::Active, 1000.),
            (2, ChargeStatus::Idle, 1000. + step),
        ] {
            let time = at + TimeDelta::seconds(i * 10);
            apply_dhw_sample(
                &mut s,
                &cfg,
                Some(sample(time, vol, t1)),
                time,
                status,
                Some(wt(lower)),
            );
        }
        assert_eq!(s.quantity.litres(), Some(120. - step));
    }
}

#[test]
fn invalid_or_discontinuous_inputs_never_resume_the_old_point() {
    let cfg = test_cfg();
    let now = Utc::now();
    let fresh = sample(now, 500.0, 45.0);
    let at = |seconds| now + TimeDelta::seconds(seconds);
    let idle = ChargeStatus::Idle;
    let full = Some(wt(45.0));
    for (sample, now, storage) in [
        (None, at(10), full),
        (
            Some(MeterSample {
                volume: None,
                ..fresh
            }),
            at(10),
            full,
        ),
        (
            Some(MeterSample {
                t1: Some(0.0),
                ..fresh
            }),
            at(10),
            full,
        ),
        (
            Some(MeterSample {
                flow: None,
                ..fresh
            }),
            at(10),
            full,
        ),
        (Some(fresh), at(26), full),
        (Some(self::sample(at(30), 510.0, 45.0)), at(30), full),
        (Some(self::sample(at(10), 0.0, 45.0)), at(10), full),
        (Some(self::sample(at(-1), 510.0, 45.0)), at(10), full),
    ] {
        let mut s = test_state();
        s.set_point(fresh, 100.);
        assert!(apply_dhw_sample(&mut s, &cfg, sample, now, idle, storage));
        assert!(matches!(s.quantity, Quantity::Unknown));
        s.pending_write = false;
        let recovery = self::sample(at(40), 520.0, 45.0);
        assert!(!apply_dhw_sample(
            &mut s,
            &cfg,
            Some(recovery),
            at(40),
            idle,
            full
        ));
        assert!(matches!(s.quantity, Quantity::Unknown));
    }
}

#[tokio::test]
async fn failed_invalidation_is_retried_even_without_telemetry() {
    let mut s = test_state();
    let should_write = apply_dhw_sample(
        &mut s,
        &test_cfg(),
        None,
        Utc::now(),
        ChargeStatus::Unknown,
        None,
    );
    persist_dhw_tick(
        &mut s,
        should_write,
        &ReconnectingPg::new(unreachable_pg_config()),
    )
    .await;
    assert!(s.pending_write && matches!(s.quantity, Quantity::Unknown));
    let should_write = apply_dhw_sample(
        &mut s,
        &test_cfg(),
        None,
        Utc::now(),
        ChargeStatus::Unknown,
        None,
    );
    assert!(should_write);
    persist_dhw_tick(&mut s, should_write, &FakePg::default()).await;
    assert!(!s.pending_write);
    assert!(!apply_dhw_sample(
        &mut s,
        &test_cfg(),
        None,
        Utc::now(),
        ChargeStatus::Unknown,
        None
    ));
}

mod prop {
    use super::*;
    use proptest::prelude::*;

    fn arb_cfg() -> impl Strategy<Value = DhwConfig> {
        (
            100.0..300.0_f64,
            0.1..1.0_f64,
            35.0..45.0_f64,
            2.0..10.0_f64,
            50.0..200.0_f64,
            50.0..200.0_f64,
        )
            .prop_flat_map(|(full, decay, reduced, crash, vol, flow)| {
                (0.5..5.0_f64).prop_flat_map(move |gap_d| {
                    ((gap_d + 0.1)..10.0_f64).prop_map(move |gap_s| DhwConfig {
                        full_litres: full,
                        t1_decay_rate: decay,
                        reduced_t1: reduced,
                        hwc_crash_threshold: crash,
                        vol_above_hwc: vol,
                        draw_flow_min: flow,
                        gap_sharp: gap_s,
                        gap_dissolved: gap_d,
                        full_litres_min: 160.0,
                        full_litres_max: 220.0,
                    })
                })
            })
    }

    proptest! {
        #[test]
        fn no_crossover_remaining_bounded(
            cfg in arb_cfg(),
            prior_remaining in 0.0..300.0_f64,
            t1 in 30.0..60.0_f64,
            hwc in 20.0..60.0_f64,
        ) {
            let after = partial_charge_litres(prior_remaining.min(cfg.full_litres),cfg.full_litres,t1-hwc,&cfg);
            prop_assert!((0.0..=cfg.full_litres).contains(&after));
        }

        #[test]
        fn no_crossover_monotonic_in_gap(
            cfg in arb_cfg(),
            prior_remaining in 0.0..300.0_f64,
            t1_base in 35.0..55.0_f64,
            hwc_hi in 30.0..50.0_f64,
        ) {
            let hwc_lo = hwc_hi - 2.0;
            if hwc_lo < 0.0 || hwc_hi >= t1_base {
                return Ok(());
            }

            let prior=prior_remaining.min(cfg.full_litres);
            prop_assert!(partial_charge_litres(prior,cfg.full_litres,t1_base-hwc_hi,&cfg)
                >= partial_charge_litres(prior,cfg.full_litres,t1_base-hwc_lo,&cfg));
        }

        #[test]
        fn autoload_never_decreases_current(
            current in 50.0..300.0_f64,
            recommended in 50.0..300.0_f64,
            min in 50.0..150.0_f64,
            max_offset in 50.0..200.0_f64,
        ) {
            let max = min + max_offset;
            if let Some(result) = apply_autoload(current, recommended, min, max) {
                prop_assert!(result >= current,
                    "autoload {} < current {}", result, current);
            }
        }

        #[test]
        fn poll_partition_matches_replay_and_checkpoint(
            steps in proptest::collection::vec((1i64..=10, 0u8..=2, 0u16..=1500, 390u16..=470, any::<bool>()), 1..32)
        ) {
            let cfg = test_cfg();
            let mut now = Utc::now();
            let mut volume = 1000.;
            let mut rows = vec![sample(now, volume, 46.)];
            let mut live = test_state();
            live.set_point(rows[0], cfg.full_litres);
            let mut start = 0;
            let count = steps.len();
            for (i, (dt, pulses, flow, outlet, poll)) in steps.into_iter().enumerate() {
                now += TimeDelta::seconds(dt);
                volume += f64::from(pulses) * 10.;
                let mut m = sample(now, volume, f64::from(outlet) / 10.);
                m.flow = Some(f64::from(flow));
                rows.push(m);
                if poll || i+1 == count || i+1-start == 5 {
                    // The previous endpoint is repeated in the next poll window.
                    advance_intermediate_rows(&mut live, &cfg, &rows[start..]);
                    apply_dhw_sample(&mut live, &cfg, Some(m), now, ChargeStatus::Idle, Some(wt(46.)));
                    let replay = dhw_hot::replay_idle_draws(&rows, &cfg);
                    let view = live.view(now);
                    prop_assert_eq!(view.litres, Some(replay.litres()));
                    prop_assert_eq!(view.current_t1, Some(replay.sample().t1()));
                    prop_assert_eq!(view.multical_timestamp, Some(now.to_rfc3339()));
                    let DhwCheckpoint::Known(row) = live.checkpoint() else {
                        return Err(TestCaseError::fail("continuous draw lost its checkpoint"));
                    };
                    prop_assert_eq!(row.remaining_litres, replay.litres());
                    prop_assert_eq!(row.t1, replay.sample().t1().celsius());
                    start = i+1;
                }
            }
        }

        #[test]
        fn standby_decay_t1_never_increases(
            cfg in arb_cfg(),
            t1_end in 40.0..55.0_f64,
            steps in proptest::collection::vec((1u64..3600, -9i64..=9), 2..20),
        ) {
            let mut s = test_state();
            let mut tick = Instant::now();
            let mut wall = Utc::now();
            s.set_point(sample(wall, 1000., t1_end), 100.);
            s.effective_t1 = t1_end;
            s.charge_end = Some(ChargeEnd { outlet: wt(t1_end), observed: tick, age_at_observation: Duration::ZERO });
            let mut elapsed = 0;
            for (seconds, skew) in steps {
                let prior = s.effective_t1;
                elapsed += seconds;
                tick += Duration::from_secs(seconds);
                wall += TimeDelta::seconds(10);
                let m = sample(wall, 1000., t1_end);
                apply_dhw_sample_at(&mut s, &cfg, Some(m), wall + TimeDelta::seconds(9 + skew), tick, ChargeStatus::Idle, Some(wt(45.)));
                prop_assert!(s.effective_t1 <= prior);
                prop_assert_eq!(s.effective_t1, t1_end - cfg.t1_decay_rate * (elapsed as f64 / 3600.));
            }
        }

        #[test]
        fn measured_draw_cannot_raise_a_balance(prior in 0.0..220.0, flow in 0.0..1500.0, step in 0.0..20.0) {
            let m = sample(Utc::now(), 1000., 46.);
            let mut b = Balance::new(m.validated().unwrap(), prior).unwrap();
            let next = MeterSample {
                time: m.time + TimeDelta::seconds(10),
                volume: Some(1000. + step),
                flow: Some(flow),
                ..m
            };
            prop_assert!(b.advance(next, Some(wt(45.)), &test_cfg()));
            prop_assert!((0.0..=prior).contains(&b.litres()));
        }
    }
}
