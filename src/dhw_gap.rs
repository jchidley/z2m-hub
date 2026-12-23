use chrono::{DateTime, TimeDelta, Utc};
use tokio_postgres::GenericClient;

use crate::{
    config::DhwConfig,
    dhw_types::{
        is_non_dhw_normal, is_non_dhw_status, LitresRange, MeterSample, RegisteredMeterSample,
        ValidMeterSample, LIVE_METER_GAP, METER_STEP_LITRES, OUTLET_CUTOFF_C,
    },
    ebus::{ChargeStatus, WaterTemp},
    pg::{query_meter_window, query_status_history, query_storage_history},
};

const METER_HISTORY_GAP: TimeDelta = TimeDelta::seconds(15);
const THERMAL_HISTORY_GAP: TimeDelta = TimeDelta::seconds(60);
const WRITE_LOOKBACK: TimeDelta = TimeDelta::seconds(35);
const THERMAL_CHANGE_C: f64 = 0.5;

pub(crate) async fn poll_window(
    pg: &(impl GenericClient + Sync),
) -> Result<Vec<MeterSample>, tokio_postgres::Error> {
    pg.query(
        "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8
        FROM multical WHERE time >= now() - interval '75 seconds' ORDER BY time",
        &[],
    )
    .await?
    .iter()
    .map(MeterSample::decode)
    .collect()
}

#[cfg(test)]
pub(crate) async fn latest_meter(
    pg: &(impl GenericClient + Sync),
) -> Result<Option<MeterSample>, tokio_postgres::Error> {
    pg.query_opt(
        "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8
         FROM multical ORDER BY time DESC LIMIT 1",
        &[],
    )
    .await?
    .as_ref()
    .map(MeterSample::decode)
    .transpose()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RestartRange {
    pub litres: LitresRange,
    volume: f64,
    t1: WaterTemp,
    storage: WaterTemp,
}

impl RestartRange {
    pub fn still_supported_meter(self, sample: ValidMeterSample) -> bool {
        sample.volume() == self.volume
            && sample.flow() == 0.
            && stable_outlet(sample.t1().celsius(), self.t1.celsius())
    }

    pub fn still_supported(self, volume: f64, t1: WaterTemp, storage: WaterTemp) -> bool {
        volume == self.volume
            && stable_outlet(t1.celsius(), self.t1.celsius())
            && stable_storage(storage.celsius(), self.storage.celsius())
    }
}

struct Checkpoint {
    time: DateTime<Utc>,
    litres: f64,
    t1: WaterTemp,
    storage: WaterTemp,
}

fn stable_outlet(value: f64, baseline: f64) -> bool {
    (OUTLET_CUTOFF_C..100.0).contains(&value) && (value - baseline).abs() <= THERMAL_CHANGE_C
}

fn stable_storage(value: f64, baseline: f64) -> bool {
    WaterTemp::new(value).is_some() && (value - baseline).abs() <= THERMAL_CHANGE_C
}

fn covered<T>(
    history: &[(DateTime<Utc>, T)],
    start: DateTime<Utc>,
    checkpoint: DateTime<Utc>,
    end: DateTime<Utc>,
    cadence: TimeDelta,
    valid: impl Fn(&T) -> bool,
) -> bool {
    let Some(first) = history.iter().rposition(|(time, _)| *time <= start) else {
        return false;
    };
    let history = &history[first..];
    let from = history[0].0;
    let to = history.last().unwrap().0;
    start - from <= cadence
        && checkpoint < to
        && to <= end
        && end - to <= cadence
        && history.iter().all(|(_, value)| valid(value))
        && history.windows(2).all(|p| {
            let elapsed = p[1].0 - p[0].0;
            elapsed > TimeDelta::zero() && elapsed <= cadence
        })
}

fn flat_meter_bracket(
    saved: &Checkpoint,
    history: &[MeterSample],
    current: ValidMeterSample,
    volume: f64,
) -> Option<DateTime<Utc>> {
    let before = saved.time - WRITE_LOOKBACK;
    let first = history.iter().rposition(|sample| sample.time <= before)?;
    let history = &history[first..];
    let start = history[0].time;
    let covered = history.last()?.time == current.time()
        && before - start <= METER_HISTORY_GAP
        && history.windows(2).all(|p| {
            let elapsed = p[1].time - p[0].time;
            elapsed > TimeDelta::zero() && elapsed <= METER_HISTORY_GAP
        });
    let flat_and_stable = history.iter().all(|sample| {
        sample.validated().is_some_and(|v| {
            v.flow() == 0.
                && v.volume() == volume
                && stable_outlet(v.t1().celsius(), saved.t1.celsius())
        })
    });
    (covered && flat_and_stable).then_some(start)
}

pub(crate) async fn restart_range(
    pg: &(impl GenericClient + Sync),
    current: MeterSample,
    now: DateTime<Utc>,
    storage: WaterTemp,
    capacity: f64,
) -> Result<Option<RestartRange>, tokio_postgres::Error> {
    let Some(row) = pg
        .query_opt(
            "SELECT time, remaining_litres, t1, hwc_storage, charge_state FROM dhw
         WHERE time >= $1::timestamptz - interval '24 hours'
         ORDER BY time DESC, (remaining_litres IS NULL) DESC LIMIT 1",
            &[&now],
        )
        .await?
    else {
        return Ok(None);
    };
    let (Some(litres), Some(t1), Some(lower), Some(phase)) = (
        row.try_get::<_, Option<f64>>(1)?,
        row.try_get::<_, Option<f64>>(2)?,
        row.try_get::<_, Option<f64>>(3)?,
        row.try_get::<_, Option<String>>(4)?,
    ) else {
        return Ok(None);
    };
    let (Some(saved_t1), Some(saved_storage)) = (WaterTemp::new(t1), WaterTemp::new(lower)) else {
        return Ok(None);
    };
    let saved = Checkpoint {
        time: row.try_get(0)?,
        litres,
        t1: saved_t1,
        storage: saved_storage,
    };
    if !litres.is_finite()
        || litres <= 0.0
        || !stable_outlet(saved.t1.celsius(), saved.t1.celsius())
        || !matches!(phase.as_str(), "standby" | "partial" | "full")
        || current.time <= saved.time
        || !current.fresh_at(now)
        || !stable_storage(storage.celsius(), saved.storage.celsius())
    {
        return Ok(None);
    }
    let Some(live) = current.validated() else {
        return Ok(None);
    };
    if !stable_outlet(live.t1().celsius(), saved.t1.celsius()) {
        return Ok(None);
    }
    let since = saved.time - WRITE_LOOKBACK - METER_HISTORY_GAP;
    let meter = query_meter_window(pg, since, live.time()).await?;

    let Some(start) = flat_meter_bracket(&saved, &meter, live, live.volume()) else {
        return Ok(None);
    };
    let thermal_since = start - THERMAL_HISTORY_GAP;
    let statuses = query_status_history(pg, thermal_since, now).await?;
    let storage_history = query_storage_history(pg, thermal_since, now).await?;
    let no_reported_reheat = covered(
        &statuses,
        start,
        saved.time,
        now,
        THERMAL_HISTORY_GAP,
        |s| s.as_deref().is_some_and(is_non_dhw_normal),
    );
    let stable_lower_temperature = covered(
        &storage_history,
        start,
        saved.time,
        now,
        THERMAL_HISTORY_GAP,
        |s| s.is_some_and(|t| stable_storage(t, saved.storage.celsius())),
    );
    if !no_reported_reheat || !stable_lower_temperature {
        return Ok(None);
    }
    let max = saved.litres.min(capacity);
    let min = (max - METER_STEP_LITRES).max(0.0);
    Ok((min < max).then_some(RestartRange {
        litres: LitresRange { min, max },
        volume: live.volume(),
        t1: saved.t1,
        storage: saved.storage,
    }))
}

pub(crate) const GAP_LOOKBACK: TimeDelta = TimeDelta::hours(24);
const GAP_STATUS_CADENCE: TimeDelta = TimeDelta::minutes(15);
const GAP_YIELD_CADENCE: TimeDelta = TimeDelta::hours(1);
const GAP_YIELD_TAIL: TimeDelta = TimeDelta::minutes(15);
const GAP_STORAGE_CADENCE: TimeDelta = TimeDelta::seconds(150);
const GAP_EVIDENCE_AGE: TimeDelta = TimeDelta::seconds(90);
const GAP_ARCHIVE_TAIL: TimeDelta = TimeDelta::seconds(150);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GapAnchor {
    sample: ValidMeterSample,
    litres: f64,
    lower: WaterTemp,
}

impl GapAnchor {
    pub fn new(sample: ValidMeterSample, litres: f64, lower: WaterTemp) -> Option<Self> {
        (litres.is_finite() && litres > 0. && sample.t1().celsius() >= OUTLET_CUTOFF_C).then_some(
            Self {
                sample,
                litres,
                lower,
            },
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GapEstimate {
    anchor: GapAnchor,
    sample: RegisteredMeterSample,
    history_until: DateTime<Utc>,
    status_until: DateTime<Utc>,
    lower_until: DateTime<Utc>,
    draw_outlet: Option<WaterTemp>,
    last_lower: WaterTemp,
    thermal_limit: Option<ThermalLimit>,
}

#[derive(Clone, Copy, Debug)]
struct ThermalLimit {
    litres: f64,
    register_budget: f64,
    active: bool,
}

fn after_draw(litres: f64, from: f64, to: f64) -> LitresRange {
    let moved = to - from;
    LitresRange {
        min: (litres - moved - METER_STEP_LITRES).max(0.),
        max: (litres - (moved - METER_STEP_LITRES).max(0.)).max(0.),
    }
}

impl GapEstimate {
    pub fn litres(self) -> LitresRange {
        let volume = self.sample.volume();
        let mut range = after_draw(self.anchor.litres, self.anchor.sample.volume(), volume);
        if let Some(limit) = self.thermal_limit {
            let upper = limit.litres.min((limit.register_budget - volume).max(0.));
            if limit.active || upper < range.max {
                range.max = range.max.min(upper);
                range.min = 0.;
            }
        }
        range
    }

    pub fn sample_time(self) -> DateTime<Utc> {
        self.sample.time()
    }

    pub fn meter_fresh_at(self, now: DateTime<Utc>) -> bool {
        self.sample.range_fresh_at(now)
    }

    pub fn fresh_at(self, now: DateTime<Utc>, live_status: bool, live_lower: bool) -> bool {
        self.meter_fresh_at(now)
            && now <= self.history_until
            && (live_status || now <= self.status_until)
            && (live_lower || now <= self.lower_until)
    }

    // A history query refreshes coverage, not the water in the cylinder.
    // Live probe excursions can fall between archive samples.
    pub fn reconcile(mut self, previous: Self, live_lower: Option<WaterTemp>) -> Option<Self> {
        if self.anchor != previous.anchor {
            return Some(self);
        }
        if self.sample.time() < previous.sample.time()
            || self.sample.volume() < previous.sample.volume()
            || (self.sample.time() == previous.sample.time() && self.sample != previous.sample)
            || live_lower.is_some_and(|t| t.celsius() > previous.last_lower.celsius() + 1.)
        {
            return None;
        }
        if previous.last_lower.celsius() < self.last_lower.celsius() {
            self.last_lower = previous.last_lower;
        }
        if let Some(old) = previous.thermal_limit {
            self.tighten(old);
        }
        Some(self)
    }

    fn cap(&mut self, volume: f64, limit: f64) {
        let register_budget = volume + limit + METER_STEP_LITRES;
        let tightened =
            limit < after_draw(self.anchor.litres, self.anchor.sample.volume(), volume).max;
        self.tighten(ThermalLimit {
            litres: limit,
            register_budget,
            active: tightened,
        });
    }

    fn tighten(&mut self, new: ThermalLimit) {
        self.thermal_limit = Some(match self.thermal_limit {
            Some(old) => ThermalLimit {
                litres: old.litres.min(new.litres),
                register_budget: old.register_budget.min(new.register_budget),
                active: old.active || new.active,
            },
            None => new,
        });
    }

    fn observe_storage(&mut self, lower: WaterTemp, volume: f64, cfg: &DhwConfig) -> Option<()> {
        if lower.celsius() > self.last_lower.celsius() + 1. {
            return None;
        }
        if lower.celsius() < self.last_lower.celsius() {
            self.last_lower = lower;
        }
        if self.anchor.lower.celsius() - lower.celsius() > cfg.hwc_crash_threshold {
            self.cap(volume, cfg.vol_above_hwc);
        }
        Some(())
    }

    fn observe(&mut self, sample: MeterSample, cfg: &DhwConfig) -> Option<()> {
        let next = sample.registered()?;
        if next.time() <= self.sample.time()
            || next.volume() < self.sample.volume()
            || next.t1().is_some_and(|t| t.celsius() < OUTLET_CUTOFF_C)
        {
            return None;
        }
        if next.time() - self.sample.time() > LIVE_METER_GAP {
            self.draw_outlet = None;
        }
        if let Some(t1) = next
            .t1()
            .filter(|_| next.flow().is_some_and(|flow| flow > cfg.draw_flow_min))
        {
            let prev_t1 = self.sample.t1();
            let start = *self.draw_outlet.get_or_insert(match prev_t1 {
                Some(prev) if next.time() - self.sample.time() <= LIVE_METER_GAP => {
                    if prev.celsius() >= t1.celsius() {
                        prev
                    } else {
                        t1
                    }
                }
                _ => t1,
            });
            let drop = start.celsius() - t1.celsius();
            if drop > 1.5 {
                self.cap(next.volume(), 0.);
            } else if drop > 0.5 {
                self.cap(next.volume(), 20.);
            }
        } else {
            self.draw_outlet = None;
        }
        self.sample = next;
        Some(())
    }

    pub fn advance(
        &mut self,
        sample: MeterSample,
        lower: Option<WaterTemp>,
        cfg: &DhwConfig,
    ) -> bool {
        if sample.time > self.sample.time() {
            if self.observe(sample, cfg).is_none() {
                return false;
            }
        } else if sample.registered() != Some(self.sample)
            || sample.t1.is_some() != self.sample.t1().is_some()
            || sample.flow.is_some() != self.sample.flow().is_some()
        {
            return false;
        }
        match lower {
            Some(lower) => self
                .observe_storage(lower, self.sample.volume(), cfg)
                .is_some(),
            None => true,
        }
    }
}

type History<T> = [(DateTime<Utc>, Option<T>)];

fn supports_gap<T>(
    history: &History<T>,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    cadence: TimeDelta,
    valid: impl Fn(&Option<T>) -> bool,
) -> bool {
    covered(history, from, from, until, cadence, valid)
}

fn register_gap(
    anchor: GapAnchor,
    current: RegisteredMeterSample,
    now: DateTime<Utc>,
    meter: &[MeterSample],
    heat: (&History<String>, &History<f64>, &History<f64>),
    live: &[(DateTime<Utc>, WaterTemp)],
    cfg: &DhwConfig,
) -> Option<GapEstimate> {
    let (statuses, yields, lower) = heat;
    let from = anchor.sample.time();
    if !current.range_fresh_at(now)
        || current.time() <= from
        || now - from > GAP_LOOKBACK
        || !cfg.has_valid_draw_params()
    {
        return None;
    }
    let baseline_yield = yields.iter().rev().find(|(t, _)| *t <= from)?.1?;
    if !baseline_yield.is_finite()
        || baseline_yield < 0.
        || (baseline_yield > 0. && baseline_yield < f64::from(f32::MIN_POSITIVE))
        || !supports_gap(statuses, from, now, GAP_STATUS_CADENCE, |value| {
            value.as_deref().is_some_and(is_non_dhw_status)
        })
        || !supports_gap(yields, from, now, GAP_YIELD_CADENCE, |v| {
            *v == Some(baseline_yield)
        })
        || now - yields.last()?.0 > GAP_YIELD_TAIL
        || !supports_gap(lower, from, now, GAP_STORAGE_CADENCE, |v| {
            v.and_then(WaterTemp::new).is_some()
        })
    {
        return None;
    }
    let (&recorded_anchor, meter) = meter.split_first()?;
    if recorded_anchor.validated() != Some(anchor.sample) {
        return None;
    }
    let mut estimate = GapEstimate {
        anchor,
        sample: anchor.sample.as_sample().registered()?,
        history_until: now + GAP_EVIDENCE_AGE,
        status_until: statuses.last()?.0 + GAP_ARCHIVE_TAIL,
        lower_until: lower.last()?.0 + GAP_ARCHIVE_TAIL,
        draw_outlet: None,
        last_lower: anchor.lower,
        thermal_limit: None,
    };
    // Live observations can contradict the archive, but cannot fill its
    // coverage gaps or extend its expiry. Merge only after checking both.
    let mut observations = lower.to_vec();
    observations.extend(live.iter().map(|&(at, temp)| (at, Some(temp.celsius()))));
    observations.sort_by_key(|&(at, _)| at);
    let mut lower = observations
        .iter()
        .filter(|(time, _)| *time > from && *time <= now)
        .peekable();
    for &sample in meter {
        estimate.observe(sample, cfg)?;
        while let Some((_, value)) = lower.next_if(|(time, _)| *time <= sample.time) {
            estimate.observe_storage(WaterTemp::new((*value)?)?, estimate.sample.volume(), cfg)?;
        }
    }
    if estimate.sample != current {
        return None;
    }
    for (_, value) in lower {
        estimate.observe_storage(WaterTemp::new((*value)?)?, current.volume(), cfg)?;
    }
    Some(estimate)
}

#[cfg(test)]
pub(crate) fn test_gap(
    baseline: MeterSample,
    current: MeterSample,
    status_at: DateTime<Utc>,
    lower_at: DateTime<Utc>,
    cfg: &DhwConfig,
) -> GapEstimate {
    let from = baseline.time;
    let idle = Some("Standby".to_string());
    let anchor = GapAnchor::new(
        baseline.validated().unwrap(),
        220.,
        WaterTemp::new(46.).unwrap(),
    )
    .unwrap();
    register_gap(
        anchor,
        current.registered().unwrap(),
        current.time,
        &[baseline, current],
        (
            &[(from, idle.clone()), (status_at, idle)],
            &[(from, Some(50.)), (current.time, Some(50.))],
            &[(from, Some(46.)), (lower_at, Some(41.2))],
        ),
        &[],
        cfg,
    )
    .unwrap()
}

pub(crate) async fn recover_register_gap(
    pg: &(impl GenericClient + Sync),
    anchor: GapAnchor,
    current: MeterSample,
    now: DateTime<Utc>,
    (live_status, live_lower): (ChargeStatus, Option<WaterTemp>),
    previous_lower: &[(DateTime<Utc>, WaterTemp)],
    cfg: &DhwConfig,
) -> Result<Option<GapEstimate>, tokio_postgres::Error> {
    let Some(live_current) = current.registered() else {
        return Ok(None);
    };
    if live_status == ChargeStatus::Active
        || !live_current.range_fresh_at(now)
        || live_current.time() <= anchor.sample.time()
        || now - anchor.sample.time() > GAP_LOOKBACK
    {
        return Ok(None);
    }
    let from = anchor.sample.time();
    let heat_args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&from, &now];
    let (meter, statuses, values) = tokio::try_join!(
        query_meter_window(pg, from, live_current.time()),
        query_status_history(pg, from - GAP_STATUS_CADENCE, now),
        pg.query(
            "SELECT time, field, value::float8 FROM ebusd_poll
             WHERE (field='HwcStorageTemp' AND time >= $1::timestamptz - interval '150 seconds'
                 OR field='YieldHwc' AND time >= $1::timestamptz - interval '1 hour')
             AND time <= $2 ORDER BY time",
            heat_args,
        ),
    )?;
    let (mut yields, mut lower) = (Vec::new(), Vec::new());
    for row in values {
        let field = row.try_get::<_, &str>(1)?;
        let datum: (DateTime<Utc>, Option<f64>) = (row.try_get(0)?, row.try_get(2)?);
        if field == "YieldHwc" {
            yields.push(datum);
        } else if datum.1.and_then(WaterTemp::new).is_some() {
            lower.push(datum);
        }
    }
    Ok(register_gap(
        anchor,
        live_current,
        now,
        &meter,
        (&statuses, &yields, &lower),
        previous_lower,
        cfg,
    )
    .and_then(|mut estimate| {
        if let Some(temp) = live_lower {
            estimate.observe_storage(temp, live_current.volume(), cfg)?;
        }
        estimate
            .fresh_at(now, live_status == ChargeStatus::Idle, live_lower.is_some())
            .then_some(estimate)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(time: DateTime<Utc>, volume: f64, t1: f64, flow: f64) -> MeterSample {
        MeterSample {
            time,
            volume: Some(volume),
            t1: Some(t1),
            flow: Some(flow),
        }
    }

    fn wt(c: f64) -> WaterTemp {
        WaterTemp::new(c).unwrap()
    }

    #[test]
    fn gap_bounds_overnight_and_shower_from_the_single_register_delta() {
        let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
        let end = from + TimeDelta::hours(7) + TimeDelta::minutes(30);
        let baseline = sample(from, 140140., 47.65, 0.);
        let current = sample(end, 140200., 45.65, 0.);
        let anchor = GapAnchor::new(baseline.validated().unwrap(), 219.6, wt(45.5)).unwrap();
        let cfg = crate::config::HubConfig::default().dhw;
        let statuses = (0..=90)
            .map(|i| {
                (
                    from + TimeDelta::minutes(5 * i),
                    Some("Heating_Compressor_active".to_string()),
                )
            })
            .collect::<Vec<_>>();
        let yields = (0..=30)
            .map(|i| (from + TimeDelta::minutes(15 * i), Some(9561.)))
            .collect::<Vec<_>>();
        let mut lower = (0..=225)
            .map(|i| (from + TimeDelta::minutes(2 * i), Some(45.5)))
            .collect::<Vec<_>>();
        let mut meter = vec![
            baseline,
            sample(end - TimeDelta::minutes(10), 140150., 45.8, 0.),
        ];
        for i in 0..49 {
            meter.push(sample(
                end - TimeDelta::seconds(490 - i * 10),
                140150. + (i / 10) as f64 * 10.,
                45.65,
                360.,
            ));
        }
        meter.push(current);

        let check = |lower: &History<f64>| {
            register_gap(
                anchor,
                current.registered().unwrap(),
                end,
                &meter,
                (&statuses, &yields, lower),
                &[],
                &cfg,
            )
            .unwrap()
        };
        let mut estimate = check(&lower);
        assert_eq!(
            estimate.litres(),
            LitresRange {
                min: 149.6,
                max: 169.6
            }
        );
        assert!(estimate.fresh_at(end, true, true));
        let latest = sample(end + TimeDelta::seconds(30), 140210., 45.65, 360.);
        assert!(estimate.advance(latest, Some(wt(45.5)), &cfg));
        assert_eq!(
            estimate.litres(),
            LitresRange {
                min: 139.6,
                max: 159.6
            }
        );
        assert!(estimate.fresh_at(end + TimeDelta::seconds(56), true, true));
        assert!(!estimate.fresh_at(end + TimeDelta::seconds(91), true, true));
        lower.last_mut().unwrap().1 = Some(36.);
        assert_eq!(check(&lower).litres().max, 148.);
        for row in lower.iter_mut().rev().take(2) {
            row.1 = Some(36.);
        }
        assert_eq!(check(&lower).litres(), LitresRange { min: 0., max: 138. });
    }

    proptest::proptest! {
        #[test]
        fn refresh_checks_archived_rise_after_live_minimum(
            delay in 1i64..50, rise in 0u8..31
        ) {
            let from = Utc::now();
            let t = |sec| from + TimeDelta::seconds(sec);
            let base = sample(from, 100., 46., 0.);
            let current = sample(t(120), 100., 46., 0.);
            let anchor = GapAnchor::new(base.validated().unwrap(), 200., wt(46.)).unwrap();
            let idle = Some("Standby".to_owned());
            let statuses = [(from, idle.clone()), (t(120), idle)];
            let yields = [(from, Some(50.)), (t(120), Some(50.))];
            // A warmer reading before the live minimum is legitimate. A later
            // rise cannot be hidden by a further fall before refresh.
            let archived = [
                (from, Some(46.)),
                (t(20), Some(44.)),
                (t(60 + delay), Some(40. + f64::from(rise) / 10.)),
                (t(120), Some(39.)),
            ];
            let gap = register_gap(
                anchor,
                current.registered().unwrap(),
                t(120),
                &[base, current],
                (&statuses, &yields, &archived),
                &[(t(60), wt(40.))],
                &crate::config::HubConfig::default().dhw,
            );
            proptest::prop_assert_eq!(gap.is_some(), rise <= 10);
        }
    }

    #[test]
    fn gap_refuses_reheat_unproven_history_and_contradictory_meter_rows() {
        let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
        let end = from + TimeDelta::minutes(2);
        let baseline = sample(from, 100., 46., 0.);
        let current = sample(end, 110., 45., 0.);
        let anchor = GapAnchor::new(baseline.validated().unwrap(), 200., wt(46.)).unwrap();
        let cfg = crate::config::HubConfig::default().dhw;
        let idle = Some("Heating_Compressor_active".to_owned());
        let statuses = [(from, idle.clone()), (end, idle)];
        let yields = [(from, Some(50.)), (end, Some(50.))];
        let lower = [(from, Some(46.)), (end, Some(45.5))];
        let meter = [baseline, current];
        let try_gap =
            |m: &[MeterSample], s: &History<String>, y: &History<f64>, l: &History<f64>| {
                register_gap(
                    anchor,
                    current.registered().unwrap(),
                    end,
                    m,
                    (s, y, l),
                    &[],
                    &cfg,
                )
            };
        assert!(try_gap(&meter, &statuses, &yields, &lower).is_some());
        let mut partial = sample(from + TimeDelta::seconds(30), 100., 45., 0.);
        partial.flow = None;
        assert!(try_gap(&[baseline, partial, current], &statuses, &yields, &lower).is_some());
        partial.volume = None;
        assert!(try_gap(&[baseline, partial, current], &statuses, &yields, &lower).is_none());
        assert!(try_gap(&meter, &statuses, &[], &lower).is_none());
        assert!(try_gap(
            &meter,
            &statuses,
            &[(from, Some(50.)), (end, Some(51.))],
            &lower
        )
        .is_none());
        assert!(try_gap(
            &meter,
            &[
                statuses[0].clone(),
                (end, Some("Warm_Water_Compressor_active".to_owned()))
            ],
            &yields,
            &lower,
        )
        .is_none());
        assert!(try_gap(
            &meter,
            &statuses,
            &yields,
            &[(from, Some(46.)), (end, Some(48.))]
        )
        .is_none());
        for (volume, outlet) in [(90., 45.), (100., 38.)] {
            let bad = sample(from + TimeDelta::seconds(30), volume, outlet, 0.);
            assert!(try_gap(&[baseline, bad, current], &statuses, &yields, &lower).is_none());
        }
        let conflicting_anchor = sample(from, 90., 46., 0.);
        assert!(try_gap(&[conflicting_anchor, current], &statuses, &yields, &lower).is_none());
    }

    #[test]
    fn gap_rejects_subnormal_yield_and_preserves_genuine_zero_yield() {
        let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
        let end = from + TimeDelta::minutes(2);
        let baseline = sample(from, 100., 46., 0.);
        let current = sample(end, 110., 45., 0.);
        let anchor = GapAnchor::new(baseline.validated().unwrap(), 200., wt(46.)).unwrap();
        let cfg = crate::config::HubConfig::default().dhw;
        let idle = Some("Heating_Compressor_active".to_owned());
        let statuses = [(from, idle.clone()), (end, idle)];
        let lower = [(from, Some(46.)), (end, Some(45.5))];
        let meter = [baseline, current];

        assert!(register_gap(
            anchor,
            current.registered().unwrap(),
            end,
            &meter,
            (&statuses, &[(from, Some(0.)), (end, Some(0.))], &lower),
            &[],
            &cfg,
        )
        .is_some());
        assert!(register_gap(
            anchor,
            current.registered().unwrap(),
            end,
            &meter,
            (
                &statuses,
                &[(from, Some(5.55452e-39)), (end, Some(5.55452e-39))],
                &lower,
            ),
            &[],
            &cfg,
        )
        .is_none());
    }

    #[test]
    fn thermal_cap_keeps_minimum_at_zero_across_later_register_advances() {
        let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
        let end = from + TimeDelta::seconds(30);
        let baseline = sample(from, 1000.0, 46.0, 0.0);
        let current = sample(end, 1104.2, 45.0, 0.0);
        let anchor = GapAnchor::new(baseline.validated().unwrap(), 243.54, wt(45.5)).unwrap();
        let cfg = crate::config::HubConfig::default().dhw;
        let idle = Some("Heating_Compressor_active".to_owned());
        let statuses = [(from, idle.clone()), (end, idle)];
        let yields = [(from, Some(50.0)), (end, Some(50.0))];
        let lower_hist = [(from, Some(45.5)), (end, Some(40.0))];
        let mut estimate = register_gap(
            anchor,
            current.registered().unwrap(),
            end,
            &[baseline, current],
            (&statuses, &yields, &lower_hist),
            &[],
            &cfg,
        )
        .unwrap();

        let capped = estimate.litres();
        assert_eq!(
            capped,
            LitresRange {
                min: 0.0,
                max: 148.0
            }
        );

        let later = sample(end + TimeDelta::seconds(10), 1129.01, 45.0, 0.0);
        assert!(estimate.advance(later, Some(wt(40.0)), &cfg));
        let after = estimate.litres();
        assert_eq!(after.min, 0.0);
        assert!(after.max < capped.max);
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn gap_estimate_bounds_stay_ordered_and_non_increasing_on_draws(
                litres in 50.0..=250.0_f64,
                steps in proptest::collection::vec(
                    (1i64..=60, 0.0..=25.0_f64, 0.0..=1500.0_f64, 40.0..=50.0_f64, 0.0..=2.0_f64),
                    1..=20,
                ),
            ) {
                let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
                let first_end = from + TimeDelta::seconds(30);
                let baseline = sample(from, 1000.0, 46.0, 0.0);
                let current = sample(first_end, 1000.0, 46.0, 0.0);
                let anchor = GapAnchor::new(baseline.validated().unwrap(), litres, wt(45.5)).unwrap();
                let cfg = crate::config::HubConfig::default().dhw;
                let idle = Some("Heating_Compressor_active".to_owned());
                let statuses = [(from, idle.clone()), (first_end, idle)];
                let yields = [(from, Some(50.0)), (first_end, Some(50.0))];
                let lower_hist = [(from, Some(45.5)), (first_end, Some(45.5))];
                let mut estimate = register_gap(
                    anchor,
                    current.registered().unwrap(),
                    first_end,
                    &[baseline, current],
                    (&statuses, &yields, &lower_hist),
                    &[],
                    &cfg,
                )
                .unwrap();

                let mut prev = estimate.litres();
                prop_assert!(prev.min >= 0.0 && prev.min <= prev.max);
                let mut time = first_end;
                let mut volume = 1000.0;
                let mut lower = 45.5;
                for (dt_s, delta_vol, flow, t1, lower_drop) in steps {
                    time += TimeDelta::seconds(dt_s);
                    volume += delta_vol;
                    lower = (lower - lower_drop).max(30.0);
                    prop_assert!(estimate.advance(sample(time, volume, t1, flow), WaterTemp::new(lower), &cfg));
                    let next = estimate.litres();
                    prop_assert!(next.min >= 0.0 && next.min <= next.max);
                    prop_assert!(next.max <= prev.max + 1e-9, "max rose from {} to {}", prev.max, next.max);
                    prop_assert!(next.min <= prev.min + 1e-9, "min rose from {} to {}", prev.min, next.min);
                    prev = next;
                }
            }
        }
    }
}
