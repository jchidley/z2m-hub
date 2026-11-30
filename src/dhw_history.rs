use crate::dhw_hot::{non_dhw, COMPRESSOR, OVERRUN};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Serialize, Serializer};
use tokio_postgres::GenericClient;

const LOOKBACK: TimeDelta = TimeDelta::days(7);
const RECENT: TimeDelta = TimeDelta::days(1);
const METER_GAP: TimeDelta = TimeDelta::seconds(25);
const STATUS_GAP: TimeDelta = TimeDelta::seconds(150);

// Chrono's serde feature is not enabled in this binary.
fn serialize_time<S: Serializer>(at: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&at.to_rfc3339())
}

fn serialize_optional_time<S: Serializer>(
    at: &Option<DateTime<Utc>>,
    s: S,
) -> Result<S::Ok, S::Error> {
    at.map(|at| at.to_rfc3339()).serialize(s)
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Draw {
    #[serde(serialize_with = "serialize_time")]
    pub started_at: DateTime<Utc>,
    pub litres: f64,
    pub likely_shower: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct History {
    pub last_likely_shower: Option<Draw>,
    pub draws: Vec<Draw>,
    pub observed_litres: f64,
    pub history_incomplete: bool,
    #[serde(serialize_with = "serialize_optional_time")]
    pub heat_at: Option<DateTime<Utc>>,
}

type Status = (DateTime<Utc>, Option<String>);

fn heat_boundary(status: &[Status], now: DateTime<Utc>) -> (Option<DateTime<Utc>>, bool) {
    let mut heat_at = None;
    let mut previous = None;
    let mut saw_compressor = false;
    let mut incomplete = true;
    for (i, (time, value)) in status.iter().enumerate() {
        if previous.is_some_and(|p| *time - p > STATUS_GAP) {
            saw_compressor = false;
            incomplete = true;
        }
        if previous == Some(*time) || status.get(i + 1).is_some_and(|next| next.0 == *time) {
            saw_compressor = false;
            incomplete = true;
            previous = Some(*time);
            continue;
        }
        match value.as_deref() {
            Some(COMPRESSOR) => saw_compressor = true,
            Some(OVERRUN) if saw_compressor => (),
            Some(value) if non_dhw(value) => {
                if saw_compressor {
                    heat_at = Some(*time);
                    saw_compressor = false;
                    incomplete = false;
                }
            }
            _ => {
                saw_compressor = false;
                incomplete = true;
            }
        }
        previous = Some(*time);
    }
    // A later unpaired compressor sighting is not a new heat boundary.
    (
        heat_at,
        incomplete || saw_compressor || previous.is_none_or(|p| now - p > STATUS_GAP),
    )
}

#[derive(Clone, Copy)]
struct Meter {
    time: DateTime<Utc>,
    flow: Option<f64>, // L/h
    t2: Option<f64>,
}

fn valid_flow(meter: &[Meter], i: usize) -> Option<f64> {
    let row = meter[i];
    // A duplicate is ambiguous even if only one of the readings looks valid.
    if (i > 0 && meter[i - 1].time == row.time)
        || meter.get(i + 1).is_some_and(|next| next.time == row.time)
    {
        return None;
    }
    // Broad sanity limit for cylinder-side flow, not a fixture threshold.
    row.flow.filter(|v| (0.0..=5000.0).contains(v))
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    let mid = values.len() / 2;
    (values[(values.len() - 1) / 2] + values[mid]) * 0.5
}

fn segment_litres(a: Meter, b: Meter) -> f64 {
    // Only called on validated, time-adjacent rows. No register corrections.
    (a.flow.unwrap() + b.flow.unwrap()) * 0.5 * (b.time - a.time).as_seconds_f64() / 3600.0
}

fn likely_shower(bounded: &[Meter], litres: f64) -> bool {
    let flowing = &bounded[1..bounded.len() - 1];
    if litres < 10.0 || flowing.len() < 3 {
        return false;
    }
    let mut rates: Vec<_> = flowing.iter().map(|row| row.flow.unwrap()).collect();
    let typical = median(&mut rates);
    let steady = flowing
        .iter()
        .filter(|row| (row.flow.unwrap() - typical).abs() <= typical * 0.20)
        .count();
    if !(300.0..=510.0).contains(&typical) || steady * 5 < flowing.len() * 4 {
        return false;
    }

    let mut early = Vec::new();
    let mut baseline = None;
    let mut through = 0.0;
    let mut recovery = None;
    let mut recovery_samples = 0;
    for pair in bounded.windows(2).take(flowing.len()) {
        let row = pair[1];
        through += segment_litres(pair[0], row);
        let t2 = row.t2.filter(|&v| v > 0.0 && v < 60.0);
        if (2.0..8.0).contains(&through) {
            early.extend(t2);
        } else if through >= 8.0 {
            let baseline = match baseline {
                Some(value) => value,
                None if early.len() >= 2 => *baseline.insert(median(&mut early)),
                None => return false,
            };
            if t2.is_some_and(|t| t >= 20.0 && t - baseline >= 4.0) {
                let start = *recovery.get_or_insert(row.time);
                recovery_samples += 1;
                if recovery_samples >= 3 && row.time - start >= TimeDelta::seconds(45) {
                    return true;
                }
            } else {
                recovery = None;
                recovery_samples = 0;
            }
        }
    }
    false
}

fn summarize(
    meter: &[Meter],
    heat_at: Option<DateTime<Utc>>,
    status_incomplete: bool,
    now: DateTime<Utc>,
) -> History {
    let mut history = History {
        last_likely_shower: None,
        draws: Vec::new(),
        observed_litres: 0.0,
        history_incomplete: status_incomplete
            || heat_at.is_none_or(|heat| meter.first().is_none_or(|row| row.time > heat))
            || meter.last().is_none_or(|row| now - row.time > METER_GAP),
        heat_at,
    };
    let mut zero = None;
    let mut previous = None;
    for (i, row) in meter.iter().enumerate() {
        let flow = valid_flow(meter, i);
        let edge_good = previous.is_some_and(|(time, flow): (_, Option<f64>)| {
            row.time - time <= METER_GAP && flow.is_some()
        });
        if !edge_good || flow.is_none() {
            zero = None;
        }
        if heat_at.is_some_and(|heat| {
            (row.time > heat && !edge_good)
                || (row.time >= heat && (flow.is_none() || (flow != Some(0.0) && zero.is_none())))
        }) {
            history.history_incomplete = true;
        }
        if flow == Some(0.0) {
            if let Some(left) = zero.filter(|&left| i - left > 1) {
                let bounded = &meter[left..=i];
                let started_at = bounded[1].time; // first observed positive sample
                let litres = bounded.windows(2).map(|p| segment_litres(p[0], p[1])).sum();
                let draw = Draw {
                    started_at,
                    litres,
                    likely_shower: likely_shower(bounded, litres),
                };
                if draw.likely_shower {
                    history.last_likely_shower = Some(draw.clone());
                }
                if heat_at.is_some_and(|heat| started_at >= heat) {
                    history.observed_litres += litres;
                    history.draws.push(draw);
                } else if heat_at.is_some_and(|heat| bounded[bounded.len() - 2].time >= heat) {
                    // No split or assumed fraction for a draw spanning the handoff.
                    history.history_incomplete = true;
                }
            }
            zero = Some(i);
        }
        previous = Some((row.time, flow));
    }
    if previous.and_then(|(_, flow)| flow) != Some(0.0) {
        // In-progress or unbounded at the recent edge: never publish as a draw.
        history.history_incomplete = true;
    }
    history.draws.reverse();
    history
}

async fn meter(
    client: &impl GenericClient,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<Meter>, tokio_postgres::Error> {
    client
        .query(
            "SELECT time, dhw_flow::float8, dhw_t2::float8 FROM multical
             WHERE time BETWEEN $1 AND $2 ORDER BY time",
            &[&since, &now],
        )
        .await?
        .iter()
        .map(|row| {
            Ok(Meter {
                time: row.try_get(0)?,
                flow: row.try_get(1)?,
                t2: row.try_get(2)?,
            })
        })
        .collect()
}

pub(super) async fn read(
    client: &impl tokio_postgres::GenericClient,
    now: DateTime<Utc>,
) -> Result<History, tokio_postgres::Error> {
    let floor = now - LOOKBACK;
    let status = client
        .query(
            "SELECT time, value FROM ebusd_poll_text
             WHERE field='Statuscode' AND time BETWEEN $1 AND $2 ORDER BY time",
            &[&floor, &now],
        )
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<Vec<Status>, tokio_postgres::Error>>()?;
    let (heat_at, incomplete) = heat_boundary(&status, now);
    let recent = now - RECENT;
    let since = heat_at
        .map_or(recent, |heat| recent.min(heat - METER_GAP))
        .max(floor);
    let history = summarize(&meter(client, since, now).await?, heat_at, incomplete, now);
    if history.last_likely_shower.is_none() && since > floor {
        // Re-read in one contiguous window so draws at the first query's left
        // edge can still receive real zero bounds, never synthetic joins.
        return Ok(summarize(
            &meter(client, floor, now).await?,
            heat_at,
            incomplete,
            now,
        ));
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    fn readings(rows: &[(i64, f64)]) -> Vec<Meter> {
        rows.iter()
            .map(|&(seconds, flow)| Meter {
                time: t(seconds),
                flow: Some(flow),
                t2: None,
            })
            .collect()
    }

    fn statuses(rows: &[(i64, &str)]) -> Vec<Status> {
        rows.iter()
            .map(|&(seconds, value)| (t(seconds), Some(value.into())))
            .collect()
    }

    #[test]
    fn heat_boundary_requires_a_close_explicit_non_dhw_handoff() {
        let mut status = statuses(&[
            (0, COMPRESSOR),
            (30, OVERRUN),
            (60, "Standby"),
            (90, "Heating_Compressor_active"),
        ]);
        assert_eq!(heat_boundary(&status, t(120)), (Some(t(60)), false));
        assert_eq!(heat_boundary(&status, t(241)), (Some(t(60)), true));
        status.extend(statuses(&[(120, COMPRESSOR), (150, OVERRUN)]));
        assert_eq!(heat_boundary(&status, t(160)), (Some(t(60)), true));
        status.extend(statuses(&[(180, "Heating_Prerun")]));
        assert_eq!(heat_boundary(&status, t(180)), (Some(t(180)), false));

        for observation in [
            statuses(&[(0, COMPRESSOR), (151, "Standby")]),
            statuses(&[(0, COMPRESSOR), (30, "unknown"), (60, "Standby")]),
            statuses(&[(0, COMPRESSOR), (0, "Standby"), (30, "Standby")]),
            statuses(&[(0, OVERRUN), (30, "Standby")]),
        ] {
            assert_eq!(heat_boundary(&observation, t(151)), (None, true));
        }
    }

    #[test]
    fn integrates_complete_draws_at_actual_spacing_including_low_flow() {
        let meter = readings(&[
            (0, 0.),
            (5, 360.),
            (25, 720.),
            (35, 0.),
            (45, 36.),
            (55, 0.),
        ]);
        let history = summarize(&meter, Some(t(0)), false, t(55));
        assert!(!history.history_incomplete);
        assert_eq!(history.draws.len(), 2);
        assert_eq!(history.draws[0].started_at, t(45));
        assert!((history.draws[0].litres - 0.1).abs() < 1e-9);
        assert!((history.draws[1].litres - 4.25).abs() < 1e-9);
        assert!((history.observed_litres - 4.35).abs() < 1e-9);
    }

    #[test]
    fn rejects_broken_draws_but_retains_later_bounded_draws() {
        let base = [
            (0, 0.),
            (10, 360.),
            (20, 360.),
            (39, 0.),
            (40, 360.),
            (50, 0.),
        ];
        let mut gap = readings(&base);
        gap[2].time = t(36);
        let check = |meter: &[Meter]| {
            let history = summarize(meter, Some(t(0)), false, t(50));
            assert!(history.history_incomplete);
            assert_eq!(history.draws.len(), 1);
            assert_eq!(history.draws[0].started_at, t(40));
        };
        check(&gap);
        for flow in [None, Some(-1.0), Some(f64::NAN), Some(5001.0)] {
            let mut meter = readings(&base);
            meter[2].flow = flow;
            check(&meter);
        }

        let mut duplicate = readings(&base);
        duplicate.insert(3, duplicate[3]);
        let history = summarize(&duplicate, Some(t(0)), false, t(50));
        assert!(history.history_incomplete);
        assert!(
            history.draws.is_empty(),
            "ambiguous zero cannot bound either draw"
        );

        let history = summarize(&readings(&base[..5]), Some(t(0)), false, t(40));
        assert!(history.history_incomplete);
        assert_eq!(history.draws.len(), 1);
        assert_eq!(history.draws[0].started_at, t(10));
    }

    #[test]
    fn marks_unknown_coverage_even_without_a_positive_sample() {
        let meter = readings(&[(0, 0.), (10, 0.), (36, 0.)]);
        for (heat, now) in [(Some(t(0)), t(36)), (Some(t(36)), t(62)), (None, t(36))] {
            let history = summarize(&meter, heat, false, now);
            assert!(history.history_incomplete);
            assert!(history.draws.is_empty());
        }
        let history = summarize(&meter[2..], Some(t(30)), false, t(36));
        assert!(history.history_incomplete);
        let history = summarize(&meter[2..], Some(t(36)), false, t(36));
        assert!(!history.history_incomplete);
    }

    fn shower() -> Vec<Meter> {
        // Synthetic 18.4 L event with a steady ~6.5 L/min cylinder draw and
        // an inlet rise during flow, with no required temperature drop first.
        let mut meter = readings(&[(0, 0.)]);
        for i in 1..=17 {
            meter.push(Meter {
                time: t(i * 10),
                flow: Some(18.4 * 360.0 / 17.0),
                t2: Some(if i < 9 { 16.5 } else { 22.5 }),
            });
        }
        meter.extend(readings(&[(180, 0.)]));
        meter
    }

    #[test]
    fn identifies_a_likely_shower_before_heat_without_adding_it_to_recent_volume() {
        let mut meter = shower();
        meter.extend(readings(&[(220, 0.), (230, 360.), (240, 0.)]));
        let history = summarize(&meter, Some(t(220)), false, t(240));
        assert!(!history.history_incomplete);
        assert_eq!(history.draws.len(), 1);
        assert_eq!(history.observed_litres, 1.0);
        let shower = history.last_likely_shower.unwrap();
        assert!(shower.likely_shower);
        assert_eq!(shower.started_at, t(10));
        assert!((shower.litres - 18.4).abs() < 1e-9);
    }

    #[test]
    fn a_draw_spanning_the_handoff_is_not_counted_as_post_heat() {
        let history = summarize(&shower(), Some(t(60)), false, t(180));
        assert!(history.draws.is_empty());
        assert_eq!(history.observed_litres, 0.0);
        assert!(history.history_incomplete);
        assert!(history.last_likely_shower.is_some());
    }

    #[test]
    fn abstains_without_steady_flow_and_sustained_warm_recovery() {
        for (name, vary) in [
            (
                "no rise",
                (|m: &mut [Meter]| m.iter_mut().for_each(|r| r.t2 = Some(22.5)))
                    as fn(&mut [Meter]),
            ),
            ("only idle / late readings", |m| {
                m[0].t2 = Some(16.5);
                m[1..9].iter_mut().for_each(|r| r.t2 = None);
            }),
            ("rise too cold", |m| {
                m[1..9].iter_mut().for_each(|r| r.t2 = Some(12.0));
                m[9..18].iter_mut().for_each(|r| r.t2 = Some(18.0));
            }),
            ("missing or cold mid-rise", |m| {
                m[12].t2 = None;
                m[14].t2 = Some(17.0);
            }),
            ("variable flow", |m| {
                m[1..18]
                    .iter_mut()
                    .step_by(2)
                    .for_each(|r| r.flow = Some(240.0))
            }),
            ("shower-rate too high", |m| {
                m[1..18].iter_mut().for_each(|r| r.flow = Some(530.0))
            }),
        ] {
            let mut meter = shower();
            vary(&mut meter);
            let history = summarize(&meter, Some(t(0)), false, t(180));
            assert_eq!(history.draws.len(), 1);
            assert!(!history.draws[0].likely_shower, "{name}");
            assert!(history.last_likely_shower.is_none(), "{name}");
        }
    }

    #[test]
    fn serializes_nullable_history_fields_and_draw_timestamp() {
        let history = summarize(
            &readings(&[(0, 0.), (10, 36.), (20, 0.)]),
            None,
            true,
            t(20),
        );
        let json = serde_json::to_value(history).unwrap();
        assert!(json["heat_at"].is_null());
        assert!(json["last_likely_shower"].is_null());
        assert_eq!(json["history_incomplete"], true);
        assert_eq!(json["draws"], serde_json::json!([]));
        assert_eq!(json["observed_litres"], 0.0);
        let bounded = summarize(
            &readings(&[(0, 0.), (10, 36.), (20, 0.)]),
            Some(t(0)),
            false,
            t(20),
        );
        let json = serde_json::to_value(bounded).unwrap();
        assert_eq!(json["draws"][0]["started_at"], "1970-01-01T00:00:10+00:00");
    }
}
