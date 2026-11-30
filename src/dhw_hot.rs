use crate::{
    dhw_draw::Balance,
    dhw_gap::{GapAnchor, MeterSample},
    plausible_water_temp, DhwConfig,
};
use chrono::{DateTime, TimeDelta, Utc};
use tokio_postgres::GenericClient;

const LOOKBACK: TimeDelta = TimeDelta::hours(24);
const FULL_LOWER_C: f64 = 45.0;
const HOT_OUTLET_C: f64 = 44.0;
const LOWER_CADENCE: TimeDelta = TimeDelta::seconds(60);
const METER_CADENCE: TimeDelta = TimeDelta::seconds(25);
const LOWER_GAP: TimeDelta = TimeDelta::seconds(150);
const STATUS_GAP: TimeDelta = TimeDelta::seconds(150);
pub(super) const COMPRESSOR: &str = "Warm_Water_Compressor_active";
pub(super) const OVERRUN: &str = "Warm_Water_Overrun";
const LEGACY_REGISTER_STEP: f64 = 10.02;

type Lower = (DateTime<Utc>, Option<f64>);
type Status = (DateTime<Utc>, Option<String>);

#[derive(Clone, Copy, Debug)]
pub(super) struct Reference {
    pub at: DateTime<Utc>,
    pub volume: f64,
    pub t1: f64,
    pub lower: f64,
}

pub(super) fn non_dhw(value: &str) -> bool {
    matches!(
        value,
        "Standby"
            | "Heating_Compressor_active"
            | "Heating_Compressor_blocked"
            | "Heating_Compressor_shutdown"
            | "Heating_Overrun"
            | "Heating_Prerun"
            | "Deicing_active"
            | "Frost_protection"
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CompressorEpisode {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
}

fn charge_episode(
    status: &[Status],
    end: DateTime<Utc>,
    require_dense_tail: bool,
) -> Option<(CompressorEpisode, DateTime<Utc>)> {
    let last_heat = status.iter().rposition(|(_, value)| {
        value
            .as_deref()
            .is_some_and(|s| s.starts_with("Warm_Water_") && s != OVERRUN)
    })?;
    let (last_active, value) = &status[last_heat];
    if value.as_deref() != Some(COMPRESSOR) {
        return None;
    }
    let mut previous = *last_active;
    let mut first_idle = None;
    for (at, value) in &status[last_heat + 1..] {
        let Some(value) = value.as_deref() else {
            continue;
        };
        let idle = non_dhw(value);
        if value == OVERRUN && first_idle.is_some() {
            return None;
        }
        if (!require_dense_tail && first_idle.is_some()) || (!idle && value != OVERRUN) {
            continue;
        }
        if *at <= previous || *at - previous > STATUS_GAP {
            return None;
        }
        previous = *at;
        if idle {
            first_idle.get_or_insert(*at);
        }
    }
    let idle_at = first_idle?;
    if require_dense_tail && end - previous > STATUS_GAP {
        return None;
    }
    let mut first = *last_active;
    for (at, value) in status[..last_heat].iter().rev() {
        if first - *at > STATUS_GAP {
            break;
        }
        match value.as_deref() {
            Some(COMPRESSOR) => first = *at,
            Some(value) if non_dhw(value) || value.starts_with("Warm_Water_") => break,
            _ => (),
        }
    }
    Some((
        CompressorEpisode {
            first,
            last: *last_active,
        },
        idle_at,
    ))
}

fn completed_charge(status: &[Status], end: DateTime<Utc>) -> Option<CompressorEpisode> {
    charge_episode(status, end, true).map(|(episode, _)| episode)
}

fn valid_lower(value: Option<f64>) -> Option<f64> {
    value.filter(|v| plausible_water_temp(*v))
}

fn hot_crossing(
    episode: CompressorEpisode,
    lower: &[Lower],
) -> Option<((DateTime<Utc>, f64), usize)> {
    let i = lower.iter().position(|&(at, value)| {
        at >= episode.first && valid_lower(value).is_some_and(|v| v >= FULL_LOWER_C)
    })?;
    let (at, value) = lower[i];
    let (before, before_c) = *lower.get(i.checked_sub(1)?)?;
    let (confirmed, confirmed_c) = *lower.get(i + 1)?;
    if at - episode.last > LOWER_CADENCE
        || before >= at
        || at - before > LOWER_CADENCE
        || valid_lower(before_c)? >= FULL_LOWER_C
        || confirmed <= at
        || confirmed - at > LOWER_CADENCE
        || valid_lower(confirmed_c)? < FULL_LOWER_C
    {
        return None;
    }
    Some(((at, value?), i + 1))
}

fn confirmed_lower(
    episode: CompressorEpisode,
    lower: &[Lower],
    end: DateTime<Utc>,
) -> Option<(DateTime<Utc>, f64)> {
    let (anchor, i) = hot_crossing(episode, lower)?;
    let mut previous = lower[i].0;
    for &(time, temp) in &lower[i + 1..] {
        if valid_lower(temp).is_none() {
            continue;
        }
        if time <= previous || time - previous > LOWER_GAP {
            return None;
        }
        previous = time;
    }
    (end - previous <= LOWER_GAP).then_some(anchor)
}

fn meter_at_reference(meter: &[MeterSample], at: DateTime<Utc>) -> Option<usize> {
    let i = meter
        .partition_point(|sample| sample.time <= at)
        .checked_sub(1)?;
    let start = meter[i];
    let (volume, t1, flow) = start.inputs()?;
    if at - start.time > METER_CADENCE
        || t1 < HOT_OUTLET_C
        || flow != 0.
        || i.checked_sub(1)
            .is_some_and(|i| meter[i].time == start.time)
    {
        return None;
    }
    if start.time < at {
        let (v, t, f) = meter.get(i + 1)?.inputs()?;
        if v != volume || t < HOT_OUTLET_C || f != 0. {
            return None;
        }
    }
    Some(i)
}

// The full amount belongs at the crossing. Move that same register to the
// first proved non-DHW sample only if no draw or meter gap intervened.
fn archived_full_anchor(
    crossing: DateTime<Utc>,
    through: DateTime<Utc>,
    lower: &[Lower],
    meter: &[MeterSample],
    capacity: f64,
) -> Option<GapAnchor> {
    let i = meter_at_reference(meter, crossing)?;
    let origin = meter[i].inputs()?.0;
    let mut previous = None;
    let mut rows = meter[i..].iter().peekable();
    while let Some(&sample) = rows.next() {
        let (register, outlet, flow) = sample.inputs()?;
        if register != origin
            || outlet < HOT_OUTLET_C
            || flow != 0.
            || previous.is_some_and(|p: MeterSample| sample.time <= p.time || !sample.follows(p))
            || rows.peek().is_some_and(|p| p.time == sample.time)
        {
            return None;
        }
        if sample.time >= through {
            let &(at, temp) = lower.iter().rev().find(|(at, _)| *at <= sample.time)?;
            let temp = valid_lower(temp)?;
            return (sample.time - at <= LOWER_CADENCE && temp >= FULL_LOWER_C)
                .then(|| GapAnchor::new(sample, capacity, temp))
                .flatten();
        }
        previous = Some(sample);
    }
    None
}

fn replay(
    (at, lower_c): (DateTime<Utc>, f64),
    lower: &[Lower],
    meter: &[MeterSample],
    checkpoints: &[(DateTime<Utc>, f64, i32)],
    end: MeterSample,
    cfg: &DhwConfig,
    capacity: f64,
) -> Option<(Reference, Balance)> {
    end.inputs()?;
    let last = meter.last()?;
    if last.time != end.time || last.inputs()? != end.inputs()? {
        return None;
    }
    let i = meter_at_reference(meter, at)?;
    let start = meter[i];
    let (volume, t1, _) = start.inputs()?;
    let reference = Reference {
        at,
        volume,
        t1,
        lower: lower_c,
    };
    let mut balance = Balance::new(start, capacity)?;
    let mut lower_idx = lower.partition_point(|(time, _)| *time <= start.time);
    let mut saved = checkpoints.iter().peekable();
    for pair in meter[i..].windows(2) {
        let [prev, sample] = [pair[0], pair[1]];
        while let Some(&(_, litres, version)) = saved.next_if(|(time, _, _)| *time < sample.time) {
            apply_checkpoint(
                &mut balance,
                litres,
                version,
                cfg.vol_above_hwc,
                capacity - (prev.inputs()?.0 - volume),
            );
        }
        if sample.time <= prev.time {
            return None;
        }
        while lower
            .get(lower_idx)
            .is_some_and(|(time, _)| *time <= sample.time)
        {
            lower_idx += 1;
        }
        let dated_lower = lower_idx.checked_sub(1).and_then(|i| {
            let (time, temp) = lower[i];
            (sample.time - time <= LOWER_CADENCE)
                .then(|| valid_lower(temp))
                .flatten()
        });
        if !balance.advance(sample, dated_lower, cfg) {
            return None;
        }
    }
    for &(_, litres, version) in saved {
        apply_checkpoint(
            &mut balance,
            litres,
            version,
            cfg.vol_above_hwc,
            capacity - (end.inputs()?.0 - volume),
        );
    }
    Some((reference, balance))
}

fn apply_checkpoint(
    balance: &mut Balance,
    saved: f64,
    version: i32,
    lower_cap: f64,
    by_register: f64,
) {
    if saved.is_finite()
        && saved >= 0.
        && (version == 4
            || saved == 0.
            || saved == 20.
            || saved == lower_cap
            || balance.litres().min(by_register) - saved > LEGACY_REGISTER_STEP)
    {
        balance.cap(saved);
    }
}

pub(super) struct RecoveredCharge {
    pub full_at: DateTime<Utc>,
    pub point: Option<(Reference, Balance)>,
    pub register_anchor: Option<GapAnchor>,
}

pub(super) async fn recover(
    pg: &(impl GenericClient + Sync),
    end: MeterSample,
    cfg: &DhwConfig,
    capacity: f64,
) -> Result<Option<RecoveredCharge>, tokio_postgres::Error> {
    if end.inputs().is_none() {
        return Ok(None);
    }
    let since = end.time - LOOKBACK;
    let status = pg
        .query(
            "SELECT time, value FROM ebusd_poll_text
             WHERE field='Statuscode' AND time BETWEEN $1 AND $2 ORDER BY time",
            &[&since, &end.time],
        )
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<Vec<Status>, tokio_postgres::Error>>()?;
    let Some((episode, idle_at)) = charge_episode(&status, end.time, false) else {
        return Ok(None);
    };
    let lower_since = (episode.first - LOWER_CADENCE).max(since);
    let lower = pg
        .query(
            "SELECT time, value::float8 FROM ebusd_poll
             WHERE field='HwcStorageTemp' AND time BETWEEN $1 AND $2 ORDER BY time",
            &[&lower_since, &end.time],
        )
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<Vec<Lower>, tokio_postgres::Error>>()?;
    let Some((crossing, confirmed)) = hot_crossing(episode, &lower) else {
        return Ok(None);
    };
    let proved_at = idle_at.max(lower[confirmed].0);
    let from = (crossing.0 - METER_CADENCE).max(since);
    let dense = completed_charge(&status, end.time).is_some()
        && confirmed_lower(episode, &lower, end.time).is_some();
    let until = if dense {
        end.time
    } else {
        (proved_at + METER_CADENCE).min(end.time)
    };
    let meter = pg
        .query(
            "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8 FROM multical
             WHERE time BETWEEN $1 AND $2 ORDER BY time",
            &[&from, &until],
        )
        .await?
        .iter()
        .map(MeterSample::decode)
        .collect::<Result<Vec<_>, _>>()?;
    let register_anchor = archived_full_anchor(crossing.0, proved_at, &lower, &meter, capacity);
    let point = if dense {
        let checkpoints = pg
            .query(
                "SELECT time, remaining_litres, model_version FROM dhw
                 WHERE time > $1 AND time <= $2 AND model_version IN (2,3,4)
                 AND remaining_litres IS NOT NULL ORDER BY time",
                &[&crossing.0, &end.time],
            )
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
        replay(crossing, &lower, &meter, &checkpoints, end, cfg, capacity)
    } else {
        None
    };
    Ok(
        (point.is_some() || register_anchor.is_some()).then_some(RecoveredCharge {
            full_at: proved_at,
            point,
            register_anchor,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPACITY: f64 = 220.;

    fn t(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1795959800 + n, 0).unwrap()
    }

    fn episode(first: i64, last: i64) -> CompressorEpisode {
        CompressorEpisode {
            first: t(first),
            last: t(last),
        }
    }

    fn lower(rows: &[(i64, f64)]) -> Vec<Lower> {
        rows.iter().map(|&(n, c)| (t(n), Some(c))).collect()
    }

    fn statuses(rows: &[(i64, &str)]) -> Vec<Status> {
        rows.iter().map(|&(n, s)| (t(n), Some(s.into()))).collect()
    }

    fn meter(n: i64, volume: f64, t1: f64, flow: f64) -> MeterSample {
        MeterSample {
            time: t(n),
            volume: Some(volume),
            t1: Some(t1),
            flow: Some(flow),
        }
    }

    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 0.01, "{actual} != {expected}");
    }

    #[test]
    fn replay_debits_before_confirmation_and_during_lower_gap_without_a_new_reference() {
        let history = lower(&[(10, 44.5), (40, 45.), (70, 45.5), (100, 44.5), (180, 41.)]);
        let anchor = confirmed_lower(episode(0, 0), &history, t(190)).unwrap();
        let meters: Vec<_> = (4..=19)
            .map(|n| {
                let flow = if n == 5 || n == 19 { 360. } else { 0. };
                meter(n * 10, 120., 46., flow)
            })
            .collect();
        let end = *meters.last().unwrap();
        let (reference, balance) = replay(
            anchor,
            &history,
            &meters,
            &[],
            end,
            &crate::HubConfig::default().dhw,
            CAPACITY,
        )
        .unwrap();
        assert_eq!(reference.at, t(40));
        close(balance.litres(), CAPACITY - 2.);
    }

    #[test]
    fn no_minted_reference_from_delayed_heat_spikes_undated_gaps_or_an_old_hot_plateau() {
        for rows in [
            &[(10, 44.5), (40, 45.), (70, 44.5), (100, 45.5), (130, 45.5)][..],
            &[(40, 44.5), (70, 45.), (100, 45.5)],
            &[(10, 44.5), (40, 45.), (105, 45.5)],
            &[(-30, 43.), (-10, 45.), (20, 45.5), (50, 45.)],
            &[(10, 44.5), (40, 45.), (70, 45.5), (221, 43.)],
        ] {
            assert!(
                confirmed_lower(episode(0, 0), &lower(rows), t(170)).is_none(),
                "{rows:?}"
            );
        }
        let mut history = lower(&[(10, 44.5), (40, 45.), (70, 45.5), (100, 44.)]);
        history[2].1 = None;
        assert!(confirmed_lower(episode(0, 0), &history, t(110)).is_none());
        history[2].1 = Some(45.5);
        assert!(confirmed_lower(episode(0, 0), &history, t(251)).is_none());
    }

    #[test]
    fn status_allows_brief_holes_but_rejects_long_gaps_and_unfinished_charges() {
        let idle = "Heating_Compressor_active";
        let short = statuses(&[(0, COMPRESSOR), (30, idle), (154, idle), (184, idle)]);
        assert_eq!(completed_charge(&short, t(200)), Some(episode(0, 0)));
        assert!(completed_charge(&short, t(335)).is_none());
        let long = statuses(&[(0, COMPRESSOR), (30, idle), (185, idle)]);
        assert!(completed_charge(&long, t(200)).is_none());
        let later = statuses(&[(0, COMPRESSOR), (30, idle), (60, COMPRESSOR)]);
        assert!(completed_charge(&later, t(70)).is_none());
        let later = statuses(&[(0, COMPRESSOR), (30, idle), (60, COMPRESSOR), (90, idle)]);
        assert_eq!(completed_charge(&later, t(95)), Some(episode(60, 60)));
        for new_phase in ["Warm_Water_Prerun", OVERRUN] {
            let later = statuses(&[(0, COMPRESSOR), (30, idle), (60, new_phase), (90, idle)]);
            assert!(completed_charge(&later, t(95)).is_none());
        }
    }

    #[test]
    fn a_hot_crossing_during_the_latest_episode_is_recovered_only_after_it_ends() {
        let active = statuses(&[
            (-60, COMPRESSOR),
            (-30, "Standby"),
            (0, COMPRESSOR),
            (30, COMPRESSOR),
            (60, COMPRESSOR),
        ]);
        assert!(completed_charge(&active, t(85)).is_none());
        let mut ended = active;
        ended.extend(statuses(&[(90, "Warm_Water_Overrun"), (120, "Standby")]));
        let charge = completed_charge(&ended, t(130)).unwrap();
        assert_eq!(charge, episode(0, 60));
        let lower = lower(&[(5, 44.), (35, 45.), (65, 45.), (95, 45.), (125, 44.)]);
        assert_eq!(confirmed_lower(charge, &lower, t(130)), Some((t(35), 45.)));
    }

    #[test]
    fn meter_must_continuously_bracket_the_anchor_and_match_the_endpoint() {
        let lower = lower(&[(15, 45.), (45, 45.)]);
        let cfg = crate::HubConfig::default().dhw;
        let end = meter(50, 120., 44.2, 0.);
        let base = [
            meter(10, 120., 44.2, 0.),
            meter(20, 120., 44.2, 0.),
            meter(30, 120., 44.2, 0.),
            meter(40, 120., 44.2, 0.),
            end,
        ];
        let run = |m: &[MeterSample]| replay((t(15), 45.), &lower, m, &[], end, &cfg, CAPACITY);
        assert!(run(&base).is_some());
        for (i, bad) in [
            (0, meter(10, 120., 43.9, 0.)),
            (0, meter(10, 120., 44.2, 50.)),
            (1, meter(20, 120., 43.9, 0.)),
            (1, meter(20, 120., 44.2, 50.)),
            (1, meter(20, 130., 44.2, 0.)),
            (3, meter(40, 110., 44.2, 0.)),
            (3, meter(30, 120., 44.2, 0.)),
            (4, meter(50, 120., 44.3, 0.)),
        ] {
            let mut meters = base;
            meters[i] = bad;
            assert!(run(&meters).is_none(), "{bad:?}");
        }
        assert!(run(&[base[0], base[1], base[4]]).is_none());
        assert!(run(&base[..4]).is_none());
    }

    #[test]
    fn dated_temperature_caps_survive_a_rebound_and_debit_subsequent_draws() {
        let lower = lower(&[(10, 45.), (30, 45.), (40, 37.)]);
        let cfg = crate::HubConfig::default().dhw;
        let meters = [
            meter(10, 120., 45., 0.),
            meter(20, 120., 45., 0.),
            meter(30, 120., 45., 360.),
            meter(40, 120., 45., 360.),
            meter(50, 120., 45., 0.),
            meter(60, 120., 45., 360.),
        ];
        let run = |meters: &[MeterSample]| {
            replay(
                (t(10), 45.),
                &lower,
                meters,
                &[],
                *meters.last().unwrap(),
                &cfg,
                CAPACITY,
            )
        };
        close(run(&meters).unwrap().1.litres(), cfg.vol_above_hwc - 1.);
        let mut cold = meters;
        cold[3].t1 = Some(39.5);
        close(run(&cold).unwrap().1.litres(), 0.);
        close(run(&cold[..4]).unwrap().1.litres(), 0.);
    }

    #[test]
    fn checkpoint_quantization_is_not_a_cap_but_an_independent_discrepancy_can_be() {
        let lower = lower(&[(10, 45.), (30, 45.)]);
        let cfg = crate::HubConfig::default().dhw;
        let meters = [
            meter(10, 120., 45., 0.),
            meter(20, 120., 45., 720.),
            meter(30, 130., 45., 0.),
            meter(40, 130., 45., 360.),
        ];
        let run = |saved, version| {
            replay(
                (t(10), 45.),
                &lower,
                &meters,
                &[(t(35), saved, version)],
                meters[3],
                &cfg,
                CAPACITY,
            )
            .unwrap()
            .1
            .litres()
        };
        close(run(210., 3), 217.);
        close(run(200., 3), 217.);
        close(run(20., 3), 19.);
        close(run(0., 3), 0.);
        close(run(211., 4), 210.);
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL on 127.0.0.1 via Z2M_TEST_PG_URL"]
    async fn pg_november_29_wash_up_replays_from_the_first_hot_read() {
        let config: tokio_postgres::Config =
            std::env::var("Z2M_TEST_PG_URL").unwrap().parse().unwrap();
        assert!(
            matches!(config.get_hosts(), [tokio_postgres::config::Host::Tcp(host)] if host == "127.0.0.1")
                && config.get_hostaddrs().is_empty()
        );
        let (mut client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(connection);
        let pg = client.transaction().await.unwrap();
        pg.batch_execute(
            "CREATE TEMP TABLE multical(time timestamptz, dhw_volume_v1 float8, dhw_t1 float8, dhw_flow float8);
             CREATE TEMP TABLE ebusd_poll_text(time timestamptz, field text, value text);
             CREATE TEMP TABLE ebusd_poll(time timestamptz, field text, value float8);
             CREATE TEMP TABLE dhw(time timestamptz, remaining_litres float8, model_version int);
             INSERT INTO ebusd_poll_text VALUES ('2026-11-29 13:43:48+00','Statuscode','Warm_Water_Compressor_active');
             INSERT INTO ebusd_poll_text
             SELECT s,'Statuscode','Heating_Compressor_active'
             FROM generate_series('2026-11-29 13:44:19+00'::timestamptz,'2026-11-29 20:30:29+00','31 s') s
             WHERE s NOT BETWEEN '2026-11-29 17:10:00+00' AND '2026-11-29 17:11:40+00';
             INSERT INTO ebusd_poll VALUES
                 ('2026-11-29 13:43:18+00','HwcStorageTemp',44.5),
                 ('2026-11-29 13:43:50+00','HwcStorageTemp',44.5),
                 ('2026-11-29 13:44:29+00','HwcStorageTemp',45),
                 ('2026-11-29 13:45:00+00','HwcStorageTemp',45);
             INSERT INTO ebusd_poll
             SELECT s,'HwcStorageTemp',45.5 - LEAST(10,floor(i/80.0))*0.5
             FROM generate_series('2026-11-29 13:45:31+00'::timestamptz,'2026-11-29 20:30:29+00','31 s') WITH ORDINALITY h(s,i)
             WHERE i <> 210;
             UPDATE ebusd_poll SET time=time+interval '12 s'
                 WHERE time='2026-11-29 15:34:01+00';
             INSERT INTO multical
             SELECT s, CASE WHEN s < '2026-11-29 13:52:30+00' THEN 140050.0030517578
                            WHEN s < '2026-11-29 19:15:50+00' THEN 140059.99755859375
                            ELSE 140070.00732421875 END,
                 CASE WHEN s < '2026-11-29 13:44:40+00' THEN 46.32
                      ELSE 46.50 - i*0.00058 END,
                 CASE
                     WHEN s='2026-11-29 13:44:50+00' THEN 174
                     WHEN s='2026-11-29 13:45:00+00' THEN 27
                     WHEN s BETWEEN '2026-11-29 13:52:00+00' AND '2026-11-29 13:52:30+00' THEN 380
                     WHEN s='2026-11-29 13:52:40+00' THEN 11
                     WHEN s BETWEEN '2026-11-29 14:05:00+00' AND '2026-11-29 14:05:10+00' THEN 184
                     WHEN s BETWEEN '2026-11-29 15:05:00+00' AND '2026-11-29 15:05:20+00' THEN 107
                     WHEN s='2026-11-29 16:05:00+00' THEN 54
                     WHEN s='2026-11-29 16:05:10+00' THEN 55
                     WHEN s='2026-11-29 16:35:00+00' THEN 154
                     WHEN s='2026-11-29 16:35:10+00' THEN 103
                     WHEN s BETWEEN '2026-11-29 19:14:40+00' AND '2026-11-29 19:15:50+00' THEN 433
                     WHEN s='2026-11-29 19:16:00+00' THEN 42
                     WHEN s='2026-11-29 19:32:00+00' THEN 116
                     ELSE 0 END
             FROM generate_series('2026-11-29 13:44:10+00'::timestamptz,'2026-11-29 20:30:30+00','10 s') WITH ORDINALITY m(s,i);
             INSERT INTO dhw VALUES ('2026-11-29 16:13:28+00',210.0054931640625,3),
                                    ('2026-11-29 19:33:00+00',200,2),
                                    ('2026-11-29 20:30:00+00',NULL,2);",
        ).await.unwrap();

        let cfg = crate::HubConfig::default().dhw;
        let end = crate::dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
        let (r, balance) = recover(&pg, end, &cfg, CAPACITY)
            .await
            .unwrap()
            .unwrap()
            .point
            .unwrap();
        assert_eq!(r.at.to_rfc3339(), "2026-11-29T13:44:29+00:00");
        close(r.volume, 140050.0030517578);
        close(r.t1, 46.32);
        close(r.lower, 45.);
        close(balance.litres(), CAPACITY - 17.80277777777778);

        pg.batch_execute("INSERT INTO dhw VALUES ('2026-11-29 19:00:00+00',20,3);")
            .await
            .unwrap();
        let (same, capped) = recover(&pg, end, &cfg, CAPACITY)
            .await
            .unwrap()
            .unwrap()
            .point
            .unwrap();
        assert_eq!(same.at, r.at);
        close(capped.litres(), 20. - (3506. + 116.) / 360.);
        pg.batch_execute(
            "INSERT INTO ebusd_poll_text VALUES ('2026-11-29 20:20:01+00','Statuscode','Warm_Water_Compressor_active');",
        ).await.unwrap();
        assert!(recover(&pg, end, &cfg, CAPACITY).await.unwrap().is_none());
        pg.rollback().await.unwrap();
    }
}
