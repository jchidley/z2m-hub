use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use tokio_postgres::GenericClient;

use crate::plausible_water_temp;

pub(crate) const POLL_PERIOD: std::time::Duration = std::time::Duration::from_secs(10);
pub(crate) const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// The source in the restart replays is on a ten-second grid. Tolerate polling
// jitter, not an entire missed history sample. Live polls can miss a source
// sample by racing the ingester, so use a separate live continuity limit.
const METER_HISTORY_GAP: TimeDelta = TimeDelta::seconds(15);
const LIVE_METER_GAP: TimeDelta = TimeDelta::seconds(25);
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

    pub fn inputs(self) -> Option<(f64, f64, f64)> {
        let nonnegative = |v: &f64| v.is_finite() && *v >= 0.0;
        Some((
            self.volume.filter(nonnegative)?,
            self.t1.filter(|v| plausible_water_temp(*v))?,
            self.flow.filter(nonnegative)?,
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

/// Include short wash-up readings between loop polls. Only the last row is
/// paired with the current eBUS observation. A real hole still fails follows().
pub(crate) async fn poll_window(
    pg: &(impl GenericClient + Sync),
) -> Result<Vec<MeterSample>, tokio_postgres::Error> {
    pg.query(
        "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8
        FROM multical WHERE time >= now() - interval '50 seconds' ORDER BY time",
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
    pub fn still_supported(self, volume: f64, t1: f64, storage: f64) -> bool {
        // Any advance introduces uncertainty at both quantized endpoints (up
        // to 20 L wide). Don't roll the lower/upper bounds forward as points.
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

// In a non-flat bracket the true draw can differ from the advance
// by one 10 L step in either direction. That cannot support this range.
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
    // LIMIT before checking eligibility: NULL is an authoritative invalidation,
    // not permission to try the preceding numeric checkpoint.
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
    // Never infer what heat was added or lost from the meter. Check both
    // independent history streams over the interval established by its bracket.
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
    // The single configured stream stayed flat over a bracket wider than
    // sample-to-write lag. This limits draw to one step, not exactly zero.
    let max = saved.litres.min(capacity);
    let min = (max - METER_STEP_LITRES).max(0.0);
    Ok((min < max).then_some(RestartRange {
        litres: LitresRange { min, max },
        volume,
        t1: saved.t1,
        storage: saved.storage,
    }))
}
