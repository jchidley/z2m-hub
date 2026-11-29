//! Independent thermal full reference: date the hot plateau, then debit the meter.
//! Never use query start, process startup, or a later equally-hot poll as a refill.
use super::{dhw_gap::MeterSample, plausible_water_temp};
use chrono::{DateTime, TimeDelta, Utc};
use tokio_postgres::GenericClient;

const FULL_LOWER_C: f64 = 45.0;
const HOT_OUTLET_C: f64 = 44.0;
const LOWER_CADENCE: TimeDelta = TimeDelta::seconds(60);
const METER_CADENCE: TimeDelta = TimeDelta::seconds(25);

#[derive(Clone, Copy, Debug)]
pub(super) struct Reference {
    pub at: DateTime<Utc>,
    pub volume: f64,
    pub t1: f64,
    pub lower: f64,
}

pub(super) fn eligible(meter: MeterSample, now: DateTime<Utc>, lower: f64) -> bool {
    meter.fresh_at(now)
        && meter
            .inputs()
            .is_some_and(|(_, t, f)| t >= HOT_OUTLET_C && f == 0.)
        && (HOT_OUTLET_C..100.).contains(&lower)
}

// Only bridge a bracketed gap *after* a full reference was confirmed. The
// complete meter series is independently validated below; never bridge a
// moving register, observed flow, changing temperature, or an open-ended gap.
fn stable_idle_bracket(meter: &[MeterSample], from: DateTime<Utc>, until: DateTime<Utc>) -> bool {
    let left = meter.partition_point(|m| m.time <= from);
    let right = meter.partition_point(|m| m.time < until);
    let Some(rows) = left.checked_sub(1).and_then(|i| meter.get(i..=right)) else {
        return false;
    };
    let Some(first) = rows.first() else {
        return false;
    };
    let Some((volume, t1, _)) = first.inputs() else {
        return false;
    };
    from - first.time <= METER_CADENCE
        && rows.last().is_some_and(|m| m.time - until <= METER_CADENCE)
        && rows.iter().all(|m| {
            m.inputs().is_some_and(|(v, t, f)| {
                v == volume && f == 0.0 && t >= HOT_OUTLET_C && (t - t1).abs() <= 0.5
            })
        })
}

fn replay(
    boundary: DateTime<Utc>,
    lower: &[(DateTime<Utc>, Option<f64>)],
    meter: &[MeterSample],
    end: MeterSample,
    live_lower: f64,
) -> Option<Reference> {
    let (end_v, _, _) = end.inputs()?;
    if !eligible(end, end.time, live_lower) {
        return None;
    }
    let mut prev = boundary;
    let mut first = None;
    let mut confirmed = false;
    let mut previous_temp: Option<f64> = None;
    for &(t, raw) in lower {
        let temp = raw.filter(|v| plausible_water_temp(*v))?;
        if t <= prev || t > end.time {
            return None;
        }
        if t - prev > LOWER_CADENCE
            && !(confirmed
                && t - prev <= TimeDelta::seconds(90)
                && previous_temp.is_some_and(|v| (temp - v).abs() <= 0.5)
                && stable_idle_bracket(meter, prev, t))
        {
            return None;
        }
        prev = t;
        previous_temp = Some(temp);
        if first.is_none() && temp >= FULL_LOWER_C {
            first = Some((t, temp));
        } else if first.is_some() {
            // A single high sample cannot establish full. Do not move the
            // anchor forward to sidestep a cold reading or a recorded draw.
            if !confirmed && temp < FULL_LOWER_C {
                return None;
            }
            if temp < HOT_OUTLET_C {
                return None;
            }
            confirmed = true;
        }
    }
    if !confirmed || end.time - prev > LOWER_CADENCE {
        return None;
    }
    let (at, lower_c) = first?;
    let i = meter.iter().rposition(|m| m.time <= at)?;
    let m = &meter[i..];
    let (v, t1, flow) = m[0].inputs()?;
    if at - m[0].time > METER_CADENCE
        || t1 < HOT_OUTLET_C
        || flow != 0.0
        || m.last()?.time != end.time
        || m.last()?.inputs()? != end.inputs()?
    {
        return None;
    }
    let mut draw_t1 = None;
    for p in m.windows(2) {
        let (a, _, _) = p[0].inputs()?;
        let (b, t, f) = p[1].inputs()?;
        if p[1].time <= p[0].time || !p[1].follows(p[0]) || t < HOT_OUTLET_C {
            return None;
        }
        if p[1].time >= at && p[0].time < at && (b != a || f != 0.) {
            return None;
        }
        if f > 0. || b > a {
            let start = *draw_t1.get_or_insert(p[0].inputs()?.1);
            if start - t > 0.5 {
                return None;
            } // do not replay through a thermal draw cap
        } else {
            draw_t1 = None
        }
    }
    (end_v >= v).then_some(Reference {
        at,
        volume: v,
        t1,
        lower: lower_c,
    })
}

pub(super) async fn lookup(
    pg: &(impl GenericClient + Sync),
    end: MeterSample,
    live_lower: f64,
    capacity: f64,
) -> Result<Option<Reference>, tokio_postgres::Error> {
    // A real heating episode or distinctly cool lower zone delimits the next
    // hot episode. If neither is present, a sliding lookback must not create one.
    let since = end.time - TimeDelta::hours(24);
    let boundary: Option<DateTime<Utc>> = pg.query_one(
        "SELECT greatest(
         (SELECT time FROM ebusd_poll_text WHERE field='Statuscode' AND value='Warm_Water_Compressor_active'
          AND time BETWEEN $1 AND $2 ORDER BY time DESC LIMIT 1),
         (SELECT time FROM ebusd_poll WHERE field='HwcStorageTemp' AND value BETWEEN 5 AND 42
          AND time BETWEEN $1 AND $2 ORDER BY time DESC LIMIT 1))",
        &[&since, &end.time],
    ).await?.try_get(0)?;
    let Some(start) = boundary else {
        return Ok(None);
    };
    let lower: Vec<(DateTime<Utc>, Option<f64>)> = pg
        .query(
            "SELECT time,value::float8 FROM ebusd_poll WHERE field='HwcStorageTemp'
        AND time>$1 AND time<=$2 ORDER BY time",
            &[&start, &end.time],
        )
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    let Some((at, _)) = lower
        .iter()
        .find(|(_, v)| v.is_some_and(|v| (FULL_LOWER_C..100.).contains(&v)))
    else {
        return Ok(None);
    };
    let from = *at - METER_CADENCE;
    let meter = pg
        .query(
            "SELECT time,dhw_volume_v1::float8,dhw_t1::float8,dhw_flow::float8 FROM multical
        WHERE time BETWEEN $1 AND $2 ORDER BY time",
            &[&from, &end.time],
        )
        .await?
        .iter()
        .map(MeterSample::decode)
        .collect::<Result<Vec<_>, _>>()?;
    let Some(reference) = replay(start, &lower, &meter, end, live_lower) else {
        return Ok(None);
    };
    let litres = (capacity - (end.inputs().unwrap().0 - reference.volume)).max(0.);
    // A later numeric checkpoint is a veto, never an input to derive litres.
    // Don't undo a cap the live loop saw but independent samples missed.
    let conflict: bool = pg
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM dhw WHERE time>$1 AND time<=$2
        AND remaining_litres < $3::float8 - 0.01)",
            &[&reference.at, &end.time, &litres],
        )
        .await?
        .try_get(0)?;
    Ok((!conflict).then_some(reference))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1795959800 + n, 0).unwrap()
    }
    fn meter(n: i64) -> MeterSample {
        MeterSample {
            time: t(n),
            volume: Some(if n >= 70 { 140060.0 } else { 140050.0 }),
            t1: Some(46.3),
            flow: Some(if n == 70 { 407.0 } else { 0.0 }),
        }
    }
    // @lat: [[tests#DHW loop orchestration#Hot lower-probe recovery]]
    #[test]
    fn november_heat_soak_counts_draw_after_first_hot_read_not_after_restart() {
        let lower = [
            (t(10), Some(44.5)),
            (t(40), Some(45.0)),
            (t(65), Some(45.5)),
            (t(90), Some(44.5)),
        ];
        let history: Vec<_> = (1..=10).map(|n| meter(n * 10)).collect();
        let r = replay(t(0), &lower, &history, meter(100), 44.5).unwrap();
        assert_eq!(r.at, t(40));
        assert_eq!(220.0 - (meter(100).volume.unwrap() - r.volume), 210.0);
    }
    #[test]
    fn brief_lower_gap_only_after_reference_with_flat_warm_idle_meter() {
        let lower = [
            (t(10), Some(45.0)),
            (t(40), Some(45.0)),
            (t(70), Some(44.5)),
            (t(144), Some(44.5)),
        ];
        let meter: Vec<_> = (0..=15)
            .map(|n| MeterSample {
                time: t(n * 10),
                volume: Some(120.),
                flow: Some(0.),
                t1: Some(46.26),
            })
            .collect();
        let run = |l: &[(_, _)], m: &[MeterSample]| {
            replay(t(0), l, m, *m.last().unwrap(), 44.5).is_some()
        };
        assert!(run(&lower, &meter));
        for which in 0..5 {
            let mut m = meter.clone();
            match which {
                0 => m[9].flow = Some(12.),
                1 => m[9].t1 = Some(45.5),
                2 => {
                    for s in &mut m[10..] {
                        s.volume = Some(130.);
                    }
                }
                3 => {
                    m.drain(9..12);
                }
                _ => {
                    m.pop();
                }
            }
            assert!(!run(&lower, &m));
        }
        let mut moving = lower;
        moving[3].1 = Some(45.5);
        assert!(!run(&moving, &meter));
        let mut long = lower;
        long[2].0 = t(50);
        assert!(!run(&long, &meter));
        assert!(!run(
            &[
                (t(10), Some(45.0)),
                (t(80), Some(45.0)),
                (t(130), Some(45.0))
            ],
            &meter
        ));
    }

    #[test]
    fn no_reset_from_single_hot_spike_cold_outlet_draw_at_anchor_gap_reset_or_cap() {
        let times = [
            (t(10), Some(44.5)),
            (t(40), Some(45.0)),
            (t(60), Some(45.5)),
            (t(90), Some(44.5)),
        ];
        let base: Vec<_> = (1..=10).map(|n| meter(n * 10)).collect();
        let run = |lower: &[(_, _)], m: &[MeterSample]| {
            replay(t(0), lower, m, meter(100), 44.5).is_some()
        };
        for (i, v) in [(1, None), (2, Some(44.5)), (3, Some(41.5))] {
            let mut bad = times;
            bad[i].1 = v;
            assert!(!run(&bad, &base));
        }
        let mut bad = times;
        bad[1].0 = t(75);
        assert!(!run(&bad, &base));
        for (i, key) in [(3, 0), (3, 1), (7, 2), (7, 3), (7, 4)] {
            let mut m = base.clone();
            match key {
                0 => m[i].t1 = Some(40.),
                1 => m[i].flow = Some(200.),
                2 => m[i].volume = Some(120.),
                3 => {
                    m[i].t1 = Some(45.2);
                    m[i].flow = Some(400.)
                }
                _ => m[i].time = t(10),
            }
            assert!(!run(&times, &m), "{i} {key}");
        }
    }
}
