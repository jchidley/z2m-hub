use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use tokio_postgres::GenericClient;

use crate::{plausible_water_temp, ChargeStatus, StorageTemp};

pub(crate) const POLL_PERIOD: std::time::Duration = std::time::Duration::from_secs(10);
pub(crate) const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

const METER_HISTORY_GAP: TimeDelta = TimeDelta::seconds(15);
const LIVE_METER_GAP: TimeDelta = TimeDelta::seconds(25);
const RANGE_METER_AGE: TimeDelta = TimeDelta::seconds(60);
const THERMAL_HISTORY_GAP: TimeDelta = TimeDelta::seconds(60);
const WRITE_LOOKBACK: TimeDelta = TimeDelta::seconds(35);
const METER_STEP_LITRES: f64 = 10.0;
const OUTLET_CUTOFF_C: f64 = 40.0;
const THERMAL_CHANGE_C: f64 = 0.5;

#[derive(Clone, Copy, Debug)]
pub(crate) struct MeterSample {
    pub time: DateTime<Utc>,
    pub volume: Option<f64>,
    pub t1: Option<f64>,
    pub flow: Option<f64>,
}

impl MeterSample {
    pub(super) fn decode(row: &tokio_postgres::Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            time: row.try_get(0)?,
            volume: row.try_get(1)?,
            t1: row.try_get(2)?,
            flow: row.try_get(3)?,
        })
    }

    pub fn fresh_at(self, now: DateTime<Utc>) -> bool {
        (TimeDelta::zero()..=LIVE_METER_GAP).contains(&(now - self.time))
    }

    pub fn range_fresh_at(self, now: DateTime<Utc>) -> bool {
        (TimeDelta::zero()..=RANGE_METER_AGE).contains(&(now - self.time))
    }

    fn register(self) -> Option<f64> {
        self.volume.filter(|v| v.is_finite() && *v >= 0.)
    }

    pub fn inputs(self) -> Option<(f64, f64, f64)> {
        Some((
            self.register()?,
            self.t1.filter(|v| plausible_water_temp(*v))?,
            self.flow.filter(|v| v.is_finite() && *v >= 0.)?,
        ))
    }

    pub fn follows(self, previous: Self) -> bool {
        let elapsed = self.time - previous.time;
        (TimeDelta::zero()..=LIVE_METER_GAP).contains(&elapsed)
            && match (self.inputs(), previous.inputs()) {
                (Some((v, ..)), Some((prev, ..))) => {
                    v >= prev && (elapsed > TimeDelta::zero() || v == prev)
                }
                _ => false,
            }
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) struct LitresRange {
    pub min: f64,
    pub max: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RestartRange {
    pub litres: LitresRange,
    volume: f64,
    t1: f64,
    storage: f64,
}

impl RestartRange {
    pub fn still_supported_meter(self, sample: MeterSample) -> bool {
        sample.inputs().is_some_and(|(volume, outlet, flow)| {
            volume == self.volume && flow == 0. && stable_outlet(outlet, self.t1)
        })
    }

    pub fn still_supported(self, volume: f64, t1: f64, storage: f64) -> bool {
        volume == self.volume && stable_outlet(t1, self.t1) && stable_storage(storage, self.storage)
    }
}

struct Checkpoint {
    time: DateTime<Utc>,
    litres: f64,
    t1: f64,
    storage: f64,
}

fn stable_outlet(value: f64, baseline: f64) -> bool {
    (OUTLET_CUTOFF_C..100.0).contains(&value) && (value - baseline).abs() <= THERMAL_CHANGE_C
}

fn stable_storage(value: f64, baseline: f64) -> bool {
    plausible_water_temp(value) && (value - baseline).abs() <= THERMAL_CHANGE_C
}

fn non_dhw_status(value: Option<&str>) -> bool {
    matches!(
        value,
        Some(
            "Standby"
                | "Heating_Compressor_active"
                | "Heating_Compressor_blocked"
                | "Heating_Compressor_shutdown"
                | "Heating_Overrun"
                | "Heating_Prerun"
        )
    )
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
    current: MeterSample,
    volume: f64,
) -> Option<DateTime<Utc>> {
    let before = saved.time - WRITE_LOOKBACK;
    let first = history.iter().rposition(|sample| sample.time <= before)?;
    let history = &history[first..];
    let start = history[0].time;
    let covered = history.last()?.time == current.time
        && before - start <= METER_HISTORY_GAP
        && history.windows(2).all(|p| {
            let elapsed = p[1].time - p[0].time;
            elapsed > TimeDelta::zero() && elapsed <= METER_HISTORY_GAP
        });
    let flat_and_stable = history.iter().all(|sample| {
        sample
            .inputs()
            .is_some_and(|(v, t, flow)| flow == 0. && v == volume && stable_outlet(t, saved.t1))
    });
    (covered && flat_and_stable).then_some(start)
}

pub(crate) async fn restart_range(
    pg: &(impl GenericClient + Sync),
    current: MeterSample,
    now: DateTime<Utc>,
    storage: f64,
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
    let saved = Checkpoint {
        time: row.try_get(0)?,
        litres,
        t1,
        storage: lower,
    };
    if !litres.is_finite()
        || litres <= 0.0
        || !stable_outlet(t1, t1)
        || !stable_storage(lower, lower)
        || !matches!(phase.as_str(), "standby" | "partial" | "full")
        || current.time <= saved.time
        || !current.fresh_at(now)
        || !stable_storage(storage, saved.storage)
    {
        return Ok(None);
    }
    let Some((volume, live_t1, _)) = current.inputs() else {
        return Ok(None);
    };
    if !stable_outlet(live_t1, saved.t1) {
        return Ok(None);
    }
    let since = saved.time - WRITE_LOOKBACK - METER_HISTORY_GAP;
    let meter = pg
        .query(
            "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8
         FROM multical WHERE time BETWEEN $1 AND $2 ORDER BY time",
            &[&since, &current.time],
        )
        .await?
        .iter()
        .map(MeterSample::decode)
        .collect::<Result<Vec<_>, _>>()?;

    let Some(start) = flat_meter_bracket(&saved, &meter, current, volume) else {
        return Ok(None);
    };
    let thermal_since = start - THERMAL_HISTORY_GAP;
    let statuses = pg
        .query(
            "SELECT time, value FROM ebusd_poll_text
         WHERE field = 'Statuscode' AND time BETWEEN $1 AND $2 ORDER BY time",
            &[&thermal_since, &now],
        )
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get::<_, Option<String>>(1)?)))
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    let storage_history = pg
        .query(
            "SELECT time, value::float8 FROM ebusd_poll
         WHERE field = 'HwcStorageTemp' AND time BETWEEN $1 AND $2 ORDER BY time",
            &[&thermal_since, &now],
        )
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get::<_, Option<f64>>(1)?)))
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    let no_reported_reheat = covered(
        &statuses,
        start,
        saved.time,
        now,
        THERMAL_HISTORY_GAP,
        |s| non_dhw_status(s.as_deref()),
    );
    let stable_lower_temperature = covered(
        &storage_history,
        start,
        saved.time,
        now,
        THERMAL_HISTORY_GAP,
        |s| s.is_some_and(|t| stable_storage(t, saved.storage)),
    );
    if !no_reported_reheat || !stable_lower_temperature {
        return Ok(None);
    }
    let max = saved.litres.min(capacity);
    let min = (max - METER_STEP_LITRES).max(0.0);
    Ok((min < max).then_some(RestartRange {
        litres: LitresRange { min, max },
        volume,
        t1: saved.t1,
        storage: saved.storage,
    }))
}

const GAP_LOOKBACK: TimeDelta = TimeDelta::hours(24);
const GAP_STATUS_CADENCE: TimeDelta = TimeDelta::minutes(15);
const GAP_YIELD_CADENCE: TimeDelta = TimeDelta::hours(1);
const GAP_YIELD_TAIL: TimeDelta = TimeDelta::minutes(15);
const GAP_STORAGE_CADENCE: TimeDelta = TimeDelta::seconds(150);
const GAP_EVIDENCE_AGE: TimeDelta = TimeDelta::seconds(90);
const GAP_ARCHIVE_TAIL: TimeDelta = TimeDelta::seconds(150);

#[derive(Clone, Copy, Debug)]
pub(crate) struct GapAnchor {
    sample: MeterSample,
    litres: f64,
    lower: f64,
}

impl GapAnchor {
    pub fn new(sample: MeterSample, litres: f64, lower: f64) -> Option<Self> {
        let (_, outlet, _) = sample.inputs()?;
        (litres.is_finite()
            && litres > 0.
            && outlet >= OUTLET_CUTOFF_C
            && plausible_water_temp(lower))
        .then_some(Self {
            sample,
            litres,
            lower,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GapEstimate {
    anchor: GapAnchor,
    sample: MeterSample,
    heat_valid_until: DateTime<Utc>,
    draw_outlet: Option<f64>,
    last_lower: f64,
    thermal_limit: Option<ThermalLimit>,
}

#[derive(Clone, Copy, Debug)]
struct ThermalLimit {
    litres: f64,
    register_budget: f64,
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
        let volume = self.sample.volume.unwrap();
        let mut range = after_draw(
            self.anchor.litres,
            self.anchor.sample.volume.unwrap(),
            volume,
        );
        if let Some(limit) = self.thermal_limit {
            let upper = limit.litres.min((limit.register_budget - volume).max(0.));
            if upper < range.max {
                range.max = upper;
                range.min = 0.;
            }
        }
        range
    }

    pub fn sample_time(self) -> DateTime<Utc> {
        self.sample.time
    }

    pub fn meter_fresh_at(self, now: DateTime<Utc>) -> bool {
        self.sample.range_fresh_at(now)
    }

    pub fn fresh_at(self, now: DateTime<Utc>) -> bool {
        self.meter_fresh_at(now) && now <= self.heat_valid_until
    }

    fn cap(&mut self, volume: f64, limit: f64) {
        let register_budget = volume + limit + METER_STEP_LITRES;
        self.thermal_limit = Some(match self.thermal_limit {
            Some(old) => ThermalLimit {
                litres: old.litres.min(limit),
                register_budget: old.register_budget.min(register_budget),
            },
            None => ThermalLimit {
                litres: limit,
                register_budget,
            },
        });
    }

    fn observe_storage(&mut self, lower: f64, volume: f64, cfg: &crate::DhwConfig) -> Option<()> {
        if !plausible_water_temp(lower) || lower > self.last_lower + 1. {
            return None;
        }
        self.last_lower = self.last_lower.min(lower);
        if self.anchor.lower - lower > cfg.hwc_crash_threshold {
            self.cap(volume, cfg.vol_above_hwc);
        }
        Some(())
    }

    fn observe(&mut self, sample: MeterSample, cfg: &crate::DhwConfig) -> Option<()> {
        let volume = sample.register()?;
        let t1 = sample.t1.filter(|t| plausible_water_temp(*t));
        if sample.time <= self.sample.time
            || volume < self.sample.register()?
            || t1.is_some_and(|t| t < OUTLET_CUTOFF_C)
        {
            return None;
        }
        if sample.time - self.sample.time > LIVE_METER_GAP {
            self.draw_outlet = None;
        }
        if let Some(t1) = t1.filter(|_| {
            sample
                .flow
                .is_some_and(|flow| flow.is_finite() && flow > cfg.draw_flow_min)
        }) {
            let prev_t1 = self.sample.t1.filter(|t| plausible_water_temp(*t));
            let start = *self.draw_outlet.get_or_insert(match prev_t1 {
                Some(prev) if sample.time - self.sample.time <= LIVE_METER_GAP => prev.max(t1),
                _ => t1,
            });
            if start - t1 > 1.5 {
                self.cap(volume, 0.);
            } else if start - t1 > 0.5 {
                self.cap(volume, 20.);
            }
        } else {
            self.draw_outlet = None;
        }
        self.sample = sample;
        Some(())
    }

    pub fn advance(
        &mut self,
        sample: MeterSample,
        lower: Option<f64>,
        cfg: &crate::DhwConfig,
    ) -> bool {
        if sample.time > self.sample.time {
            if self.observe(sample, cfg).is_none() {
                return false;
            }
        } else if sample.time != self.sample.time
            || self.sample.register() != sample.register()
            || self.sample.t1 != sample.t1
            || self.sample.flow != sample.flow
        {
            return false;
        }
        match lower {
            Some(lower) => self
                .observe_storage(lower, sample.volume.unwrap(), cfg)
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
    current: MeterSample,
    now: DateTime<Utc>,
    meter: &[MeterSample],
    heat: (&History<String>, &History<f64>, &History<f64>),
    cfg: &crate::DhwConfig,
) -> Option<GapEstimate> {
    let (statuses, yields, lower) = heat;
    let from = anchor.sample.time;
    if !current.range_fresh_at(now)
        || current.time <= from
        || now - from > GAP_LOOKBACK
        || !cfg.vol_above_hwc.is_finite()
        || cfg.vol_above_hwc < 0.
        || !cfg.hwc_crash_threshold.is_finite()
        || cfg.hwc_crash_threshold < 0.
        || !cfg.draw_flow_min.is_finite()
        || cfg.draw_flow_min < 0.
    {
        return None;
    }
    let baseline_yield = yields.iter().rev().find(|(t, _)| *t <= from)?.1?;
    if !baseline_yield.is_finite()
        || baseline_yield < 0.
        || !supports_gap(statuses, from, now, GAP_STATUS_CADENCE, |value| {
            non_dhw_status(value.as_deref())
                || matches!(
                    value.as_deref(),
                    Some("Deicing_active" | "Frost_protection")
                )
        })
        || !supports_gap(yields, from, now, GAP_YIELD_CADENCE, |v| {
            *v == Some(baseline_yield)
        })
        || now - yields.last()?.0 > GAP_YIELD_TAIL
        || !supports_gap(lower, from, now, GAP_STORAGE_CADENCE, |v| {
            v.is_some_and(plausible_water_temp)
        })
    {
        return None;
    }
    let (&recorded_anchor, meter) = meter.split_first()?;
    if recorded_anchor.time != from || recorded_anchor.inputs() != anchor.sample.inputs() {
        return None;
    }
    let mut estimate = GapEstimate {
        anchor,
        sample: anchor.sample,
        heat_valid_until: now + GAP_EVIDENCE_AGE,
        draw_outlet: None,
        last_lower: anchor.lower,
        thermal_limit: None,
    };
    let mut lower = lower.iter().filter(|(time, _)| *time > from).peekable();
    for &sample in meter {
        estimate.observe(sample, cfg)?;
        while let Some((_, value)) = lower.next_if(|(time, _)| *time <= sample.time) {
            estimate.observe_storage((*value)?, sample.volume?, cfg)?;
        }
    }
    if estimate.sample.time != current.time || estimate.sample.inputs() != current.inputs() {
        return None;
    }
    for (_, value) in lower {
        estimate.observe_storage((*value)?, current.volume?, cfg)?;
    }
    Some(estimate)
}

pub(crate) async fn recover_register_gap(
    pg: &(impl GenericClient + Sync),
    anchor: GapAnchor,
    current: MeterSample,
    now: DateTime<Utc>,
    live_status: ChargeStatus,
    live_lower: Option<StorageTemp>,
    cfg: &crate::DhwConfig,
) -> Result<Option<GapEstimate>, tokio_postgres::Error> {
    if live_status == ChargeStatus::Active
        || !current.range_fresh_at(now)
        || current.time <= anchor.sample.time
        || now - anchor.sample.time > GAP_LOOKBACK
    {
        return Ok(None);
    }
    let from = anchor.sample.time;
    let meter_args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&from, &current.time];
    let heat_args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&from, &now];
    let (meter, statuses, values) = tokio::try_join!(
        pg.query(
            "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8
             FROM multical WHERE time BETWEEN $1 AND $2 ORDER BY time",
            meter_args,
        ),
        pg.query(
            "SELECT time, value FROM ebusd_poll_text WHERE field='Statuscode'
             AND time BETWEEN $1::timestamptz - interval '15 minutes' AND $2 ORDER BY time",
            heat_args,
        ),
        pg.query(
            "SELECT time, field, value::float8 FROM ebusd_poll
             WHERE (field='HwcStorageTemp' AND time >= $1::timestamptz - interval '150 seconds'
                 OR field='YieldHwc' AND time >= $1::timestamptz - interval '1 hour')
             AND time <= $2 ORDER BY time",
            heat_args,
        ),
    )?;
    let meter = meter
        .iter()
        .map(MeterSample::decode)
        .collect::<Result<Vec<_>, _>>()?;
    let statuses = statuses
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    let (mut yields, mut lower) = (Vec::new(), Vec::new());
    for row in values {
        let field = row.try_get::<_, &str>(1)?;
        let datum: (DateTime<Utc>, Option<f64>) = (row.try_get(0)?, row.try_get(2)?);
        if field == "YieldHwc" {
            yields.push(datum);
        } else if datum.1.is_some_and(plausible_water_temp) {
            lower.push(datum);
        }
    }
    Ok(register_gap(
        anchor,
        current,
        now,
        &meter,
        (&statuses, &yields, &lower),
        cfg,
    )
    .and_then(|mut estimate| {
        // Direct evidence has priority. If eBUS misses, bound display by the
        // age of both independent archived signals, not just the query time.
        if live_status == ChargeStatus::Unknown {
            estimate.heat_valid_until = estimate
                .heat_valid_until
                .min(statuses.last()?.0 + GAP_ARCHIVE_TAIL);
        }
        if let Some(StorageTemp(temp)) = live_lower {
            estimate.observe_storage(temp, current.volume?, cfg)?;
        } else {
            estimate.heat_valid_until = estimate
                .heat_valid_until
                .min(lower.last()?.0 + GAP_ARCHIVE_TAIL);
        }
        estimate.fresh_at(now).then_some(estimate)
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

    #[test]
    fn gap_bounds_overnight_and_shower_from_the_single_register_delta() {
        let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
        let end = from + TimeDelta::hours(7) + TimeDelta::minutes(30);
        let baseline = sample(from, 140140., 47.65, 0.);
        let current = sample(end, 140200., 45.65, 0.);
        let anchor = GapAnchor::new(baseline, 219.6, 45.5).unwrap();
        let cfg = crate::HubConfig::default().dhw;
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
                current,
                end,
                &meter,
                (&statuses, &yields, lower),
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
        assert!(estimate.fresh_at(end));
        let latest = sample(end + TimeDelta::seconds(30), 140210., 45.65, 360.);
        assert!(estimate.advance(latest, Some(45.5), &cfg));
        assert_eq!(
            estimate.litres(),
            LitresRange {
                min: 139.6,
                max: 159.6
            }
        );
        assert!(estimate.fresh_at(end + TimeDelta::seconds(56)));
        assert!(!estimate.fresh_at(end + TimeDelta::seconds(91)));
        lower.last_mut().unwrap().1 = Some(36.);
        assert_eq!(check(&lower).litres().max, 148.);
        for row in lower.iter_mut().rev().take(2) {
            row.1 = Some(36.);
        }
        assert_eq!(check(&lower).litres(), LitresRange { min: 0., max: 138. });
    }

    #[test]
    fn gap_refuses_reheat_unproven_history_and_contradictory_meter_rows() {
        let from = DateTime::from_timestamp(1_795_998_460, 0).unwrap();
        let end = from + TimeDelta::minutes(2);
        let baseline = sample(from, 100., 46., 0.);
        let current = sample(end, 110., 45., 0.);
        let anchor = GapAnchor::new(baseline, 200., 46.).unwrap();
        let cfg = crate::HubConfig::default().dhw;
        let idle = Some("Heating_Compressor_active".to_owned());
        let statuses = [(from, idle.clone()), (end, idle)];
        let yields = [(from, Some(50.)), (end, Some(50.))];
        let lower = [(from, Some(46.)), (end, Some(45.5))];
        let meter = [baseline, current];
        let try_gap =
            |m: &[MeterSample], s: &History<String>, y: &History<f64>, l: &History<f64>| {
                register_gap(anchor, current, end, m, (s, y, l), &cfg)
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
}
