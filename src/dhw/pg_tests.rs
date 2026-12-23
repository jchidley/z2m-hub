use async_trait::async_trait;
use axum::{extract::State, Json};
use chrono::{DateTime, TimeDelta, Utc};

use crate::config::HubConfig;
use crate::dhw::{
    advance_intermediate_rows, apply_dhw_sample, break_dhw_continuity, persist_dhw_tick,
    remember_gap_anchor, remember_phone_estimate,
    tests::{sample, test_cfg, test_state},
    ChargePhase, DhwState, Quantity,
};
use crate::dhw_gap;
use crate::dhw_history;
use crate::dhw_hot;
use crate::dhw_types::{LitresRange, MeterSample};
use crate::ebus::{ChargeStatus, WaterTemp};
use crate::http::{api_hot_water, hot_water_snapshot, test_app_state};
use crate::pg::{
    get_current_t1, last_observed_dhw_heating, latest_tank_temperature, query_pg_f64,
    tests::dead_test_pg, write_dhw_to_pg, PgAccess, TankProbe,
};

fn wt(c: f64) -> WaterTemp {
    WaterTemp::new(c).unwrap()
}

async fn real_pg_client() -> tokio_postgres::Client {
    let config: tokio_postgres::Config = std::env::var("Z2M_TEST_PG_URL")
        .expect("set Z2M_TEST_PG_URL for a seeded disposable TimescaleDB on 127.0.0.1")
        .parse()
        .expect("invalid disposable database URL");
    assert!(
        matches!(config.get_hosts(), [tokio_postgres::config::Host::Tcp(host)] if host == "127.0.0.1")
            && config.get_hostaddrs().is_empty(),
        "integration tests require a single loopback host"
    );
    let (client, connection) = config
        .connect(tokio_postgres::NoTls)
        .await
        .expect("connect to disposable database");
    tokio::spawn(connection);
    client
}

#[async_trait]
impl PgAccess for tokio_postgres::Transaction<'_> {
    async fn query_f64(&self, query: &str) -> (f64, String) {
        query_pg_f64(self, query, &[]).await
    }
    async fn write_dhw(&self, s: &DhwState) -> bool {
        write_dhw_to_pg(self, s).await
    }
}

#[tokio::test]
#[ignore]
async fn pg_draw_history_uses_source_times_and_keeps_preheat_shower() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE multical (time timestamptz, dhw_flow int, dhw_t2 real);
         CREATE TEMP TABLE ebusd_poll_text (time timestamptz, field text, value text);
         INSERT INTO multical VALUES
            ('2026-01-02 08:00:00Z', 0, 16.5),
            ('2026-01-02 08:03:00Z', 0, 22.5),
            ('2026-01-02 08:04:00Z', 0, 22.5),
            ('2026-01-02 08:04:10Z', 360, 20),
            ('2026-01-02 08:04:20Z', 0, 20);
         INSERT INTO multical
            SELECT '2026-01-02 08:00:00Z'::timestamptz + n * interval '10s',
                   390, CASE WHEN n < 9 THEN 16.5 ELSE 22.5 END
            FROM generate_series(1, 17) AS n;
         INSERT INTO ebusd_poll_text VALUES
            ('2026-01-02 08:03:30Z', 'Statuscode', 'Warm_Water_Compressor_active'),
            ('2026-01-02 08:04:00Z', 'Statuscode', 'Heating_Compressor_active');",
    )
    .await
    .unwrap();
    let now = DateTime::parse_from_rfc3339("2026-01-02T08:04:20Z")
        .unwrap()
        .to_utc();
    let history = dhw_history::read(&pg, now).await.unwrap();
    let json = serde_json::to_value(history).unwrap();
    assert_eq!(json["heat_at"], "2026-01-02T08:04:00+00:00");
    assert_eq!(json["draws"].as_array().unwrap().len(), 1);
    assert_eq!(json["draws"][0]["started_at"], "2026-01-02T08:04:10+00:00");
    assert_eq!(json["observed_litres"], 1.0);
    assert_eq!(
        json["last_likely_shower"]["started_at"],
        "2026-01-02T08:00:10+00:00"
    );
    assert_eq!(json["history_incomplete"], false);
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_invalidation_marker_is_authoritative_on_hypertable() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "INSERT INTO dhw (time, remaining_litres, charge_state)
         VALUES (now() - interval '1 second', 157, 'standby')",
    )
    .await
    .unwrap();
    let mut s = test_state();
    s.quantity = Quantity::Unknown;
    assert!(write_dhw_to_pg(&pg, &s).await);
    let row = pg
        .query_one(
            "SELECT remaining_litres, charge_state FROM dhw
         ORDER BY time DESC, (remaining_litres IS NULL) DESC LIMIT 1",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, Option<f64>>(0), None);
    assert_eq!(row.get::<_, String>(1), "unknown");
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_meter_null_zero_and_conversion_failure() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE multical (time timestamptz, dhw_volume_v1 text, dhw_t1 float8, dhw_flow float8);
         INSERT INTO multical VALUES (now() - interval '10 seconds', '100', 44.85, 0),
                                     (now(), NULL, 44.85, 0)",
    )
    .await
    .unwrap();
    let missing = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
    assert_eq!(missing.volume, None);
    assert_eq!(missing.inputs(), None);
    pg.batch_execute("UPDATE pg_temp.multical SET dhw_volume_v1 = '0' WHERE time = now()")
        .await
        .unwrap();
    let zero = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
    assert_eq!(zero.inputs(), Some((0.0, 44.85, 0.0)));
    pg.batch_execute("UPDATE pg_temp.multical SET dhw_volume_v1 = 'invalid' WHERE time = now()")
        .await
        .unwrap();
    assert!(dhw_gap::latest_meter(&pg).await.is_err());
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_november_restart_supports_a_range_but_never_a_point() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE dhw (LIKE dhw);
         CREATE TEMP TABLE multical (LIKE multical);
         CREATE TEMP TABLE ebusd_poll_text (time timestamptz, field text, value text);
         CREATE TEMP TABLE ebusd_poll (time timestamptz, field text, value float8);
         INSERT INTO dhw (time, remaining_litres, t1, hwc_storage, charge_state)
             VALUES ('2026-11-28 18:23:45+00', 157, 44.85, 41.5, 'standby');
         INSERT INTO multical (time, dhw_volume_v1, dhw_t1, dhw_flow)
             SELECT t, 139840, 44.85, 0 FROM generate_series(
                 '2026-11-28 18:23:00+00'::timestamptz,
                 '2026-11-28 18:24:10+00'::timestamptz, '10 seconds') AS t;
         INSERT INTO ebusd_poll_text VALUES
             ('2026-11-28 18:22:45+00', 'Statuscode', 'Heating_Compressor_active'),
             ('2026-11-28 18:23:15+00', 'Statuscode', 'Heating_Compressor_active'),
             ('2026-11-28 18:23:46+00', 'Statuscode', 'Heating_Compressor_active');
         INSERT INTO ebusd_poll VALUES
             ('2026-11-28 18:22:45+00', 'HwcStorageTemp', 41.5),
             ('2026-11-28 18:23:16+00', 'HwcStorageTemp', 41.5),
             ('2026-11-28 18:23:48+00', 'HwcStorageTemp', 41.5);",
    )
    .await
    .unwrap();
    let meter = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
    let prove_range =
        |storage, capacity| dhw_gap::restart_range(&pg, meter, meter.time, wt(storage), capacity);
    let range = prove_range(41.5, 220.0).await.unwrap().unwrap();
    assert_eq!(
        range.litres,
        LitresRange {
            min: 147.0,
            max: 157.0
        }
    );
    assert_eq!(
        prove_range(41.5, 155.0).await.unwrap().unwrap().litres.max,
        155.0
    );
    assert!(prove_range(40.5, 220.0).await.unwrap().is_none());
    assert!(!range.still_supported(139850.0, wt(44.85), wt(41.5)));
    assert!(!range.still_supported(139840.0, wt(39.95), wt(41.5)));

    let state = test_app_state(dead_test_pg());
    {
        let mut s = state.dhw_state.lock().await;
        s.cursor = None;
        s.quantity = Quantity::Range(range);
        assert!(!apply_dhw_sample(
            &mut s,
            &test_cfg(),
            Some(meter),
            meter.time,
            ChargeStatus::Idle,
            Some(wt(41.5))
        ));
        s.cursor = Some(
            MeterSample {
                time: Utc::now(),
                ..meter
            }
            .validated()
            .unwrap(),
        );
    }
    let Json(view) = api_hot_water(State(state)).await;
    assert_eq!(view["remaining_litres"], serde_json::Value::Null);
    assert_eq!(
        view["remaining_litres_range"],
        serde_json::json!({"min": 147.0, "max": 157.0})
    );

    let cold_state = test_app_state(dead_test_pg());
    {
        let mut s = cold_state.dhw_state.lock().await;
        s.quantity = Quantity::Range(range);
        s.cursor = Some(meter.validated().unwrap());
        let cold = sample(meter.time + TimeDelta::seconds(10), 139840., 38.);
        let rebound = sample(meter.time + TimeDelta::seconds(20), 139840., 44.85);
        advance_intermediate_rows(&mut s, &test_cfg(), &[cold, rebound]);
        apply_dhw_sample(
            &mut s,
            &test_cfg(),
            Some(rebound),
            rebound.time,
            ChargeStatus::Idle,
            Some(wt(41.5)),
        );
    }
    let Json(view) = api_hot_water(State(cold_state)).await;
    assert!(view["remaining_litres"].is_null() && view["remaining_litres_range"].is_null());

    for bad_sample_sql in [
        "DELETE FROM multical WHERE time = '2026-11-28 18:23:50+00'",
        "UPDATE multical SET dhw_volume_v1 = 0 WHERE time = '2026-11-28 18:23:50+00'",
        "UPDATE multical SET dhw_volume_v1 = 139830 WHERE time < '2026-11-28 18:23:46+00'",
        "UPDATE multical SET dhw_volume_v1 = NULL WHERE time = '2026-11-28 18:23:50+00'",
        "UPDATE ebusd_poll_text SET value = 'Warm_Water_Compressor_active' WHERE time = '2026-11-28 18:23:15+00'",
        "UPDATE ebusd_poll SET value = 39 WHERE time = '2026-11-28 18:23:16+00'",
        "DELETE FROM ebusd_poll_text WHERE time = '2026-11-28 18:23:15+00'",
    ] {
        pg.batch_execute("SAVEPOINT fixture").await.unwrap();
        pg.batch_execute(bad_sample_sql).await.unwrap();
        assert!(prove_range(41.5, 220.0).await.unwrap().is_none(), "{bad_sample_sql}");
        pg.batch_execute("ROLLBACK TO fixture; RELEASE fixture")
            .await
            .unwrap();
    }

    pg.batch_execute(
        "INSERT INTO dhw (time, charge_state) VALUES ('2026-11-28 18:23:55+00', 'unknown')",
    )
    .await
    .unwrap();
    assert!(prove_range(41.5, 220.0).await.unwrap().is_none());
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_restart_rebuilds_range_from_full_charge_and_cumulative_meter() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE dhw (LIKE dhw);
         CREATE TEMP TABLE multical (LIKE multical);
         CREATE TEMP TABLE ebusd_poll_text (time timestamptz, field text, value text);
         CREATE TEMP TABLE ebusd_poll (time timestamptz, field text, value float8);
         INSERT INTO dhw (time, remaining_litres, charge_state) VALUES
             ('2026-11-29 23:43:01+00', 220, 'full'),
             ('2026-11-30 00:28:35+00', NULL, 'unknown');
         INSERT INTO multical (time, dhw_volume_v1, dhw_t1, dhw_flow)
             SELECT t, 140140, 47.84, 0 FROM generate_series(
             '2026-11-29 23:38:30+00'::timestamptz,
             '2026-11-29 23:42:50+00', '10 s') AS t;
         INSERT INTO multical (time, dhw_volume_v1, dhw_t1, dhw_flow) VALUES
             ('2026-11-30 07:55:30+00', 140190, 45.7, NULL),
             ('2026-11-30 07:55:40+00', 140200, 45.65, 360),
             ('2026-11-30 07:55:50+00', 140200, 45.65, 0);
         INSERT INTO ebusd_poll_text VALUES
             ('2026-11-29 23:38:25+00', 'Statuscode', 'Warm_Water_Compressor_active'),
             ('2026-11-29 23:40:15+00', 'Statuscode', 'Warm_Water_Compressor_active'),
             ('2026-11-29 23:42:06+00', 'Statuscode', 'Warm_Water_Compressor_active');
         INSERT INTO ebusd_poll_text
             SELECT t, 'Statuscode', 'Heating_Compressor_active' FROM generate_series(
             '2026-11-29 23:42:39+00'::timestamptz, '2026-11-30 07:55:50+00', '5 min') AS t;
         INSERT INTO ebusd_poll_text VALUES
             ('2026-11-30 07:55:19+00','Statuscode','Heating_Compressor_active');
         INSERT INTO ebusd_poll VALUES
             ('2026-11-30 07:55:20+00','HwcStorageTemp',45.5);
         INSERT INTO ebusd_poll VALUES
             ('2026-11-29 23:38:24+00','HwcStorageTemp',44.5),
             ('2026-11-29 23:38:55+00','HwcStorageTemp',45),
             ('2026-11-29 23:39:25+00','HwcStorageTemp',45),
             ('2026-11-30 07:50:29+00','YieldHwc',9561);
         INSERT INTO ebusd_poll
             SELECT t, 'HwcStorageTemp', 45.5 FROM generate_series(
             '2026-11-29 23:40:08+00'::timestamptz, '2026-11-30 07:55:50+00', '120 s') AS t;
         INSERT INTO ebusd_poll
             SELECT t, 'YieldHwc', 9561 FROM generate_series(
             '2026-11-29 23:39:27+00'::timestamptz, '2026-11-30 07:55:50+00', '58 min') AS t;",
    )
    .await
    .unwrap();
    let cfg = test_cfg();
    let endpoint = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
    let archive = || dhw_hot::recover(&pg, endpoint, &cfg, 220.);
    let found = archive().await.unwrap().unwrap();
    let full = "2026-11-29T23:42:39Z".parse::<DateTime<Utc>>().unwrap();
    assert_eq!(found.full_at, full);
    assert!(found.point.is_none());
    let anchor = found.register_anchor.unwrap();
    let bound = || {
        dhw_gap::recover_register_gap(
            &pg,
            anchor,
            endpoint,
            endpoint.time,
            (ChargeStatus::Idle, Some(wt(45.5))),
            &[],
            &cfg,
        )
    };
    let range = bound().await.unwrap().unwrap();
    let archive_only = |status| {
        dhw_gap::recover_register_gap(
            &pg,
            anchor,
            endpoint,
            endpoint.time + TimeDelta::seconds(40),
            (status, None),
            &[],
            &cfg,
        )
    };
    let fallback = archive_only(ChargeStatus::Unknown).await.unwrap().unwrap();
    assert_eq!(fallback.litres(), range.litres());
    assert!(archive_only(ChargeStatus::Active).await.unwrap().is_none());
    let state = test_app_state(dead_test_pg());
    {
        let mut s = state.dhw_state.lock().await;
        s.cursor = Some(endpoint.validated().unwrap());
        s.last_verified_full_at = Some(full);
        s.quantity = Quantity::Gap(fallback);
        remember_phone_estimate(&mut s, endpoint.time + TimeDelta::seconds(40));
    }
    let Json(view) =
        hot_water_snapshot(state.clone(), endpoint.time + TimeDelta::seconds(40)).await;
    assert_eq!(view["multical_stale"], false);
    assert!(view["remaining_litres"].is_null());
    assert_eq!(view["last_verified_full_at"], full.to_rfc3339());
    assert_eq!(
        view["remaining_litres_range"],
        serde_json::json!({"min":150.,"max":170.})
    );

    let next = sample(endpoint.time + TimeDelta::seconds(50), 140210., 45.6);
    {
        let mut s = state.dhw_state.lock().await;
        assert!(!apply_dhw_sample(
            &mut s,
            &cfg,
            Some(next),
            next.time,
            ChargeStatus::Unknown,
            None
        ));
        remember_phone_estimate(&mut s, next.time);
    }
    let Json(view) = hot_water_snapshot(state.clone(), next.time).await;
    assert_eq!(
        view["remaining_litres_range"],
        serde_json::json!({"min":140.,"max":160.})
    );
    let Json(stale) = hot_water_snapshot(state, next.time + TimeDelta::seconds(61)).await;
    assert!(stale["remaining_litres_range"].is_null());
    assert_eq!(
        stale["last_known_estimate"],
        serde_json::json!({
            "sample_at": next.time.to_rfc3339(),
            "range": {"min":140.,"max":160.}
        })
    );

    for broken in [
        "UPDATE multical SET dhw_flow = 140 WHERE time='2026-11-29 23:41:10+00'",
        "UPDATE multical SET dhw_volume_v1 = 140150 WHERE time >= '2026-11-29 23:41:10+00' AND time <= '2026-11-29 23:42:50+00'",
        "DELETE FROM multical WHERE time BETWEEN '2026-11-29 23:38:50+00' AND '2026-11-29 23:39:10+00'",
        "INSERT INTO ebusd_poll_text VALUES ('2026-11-30 07:55:20+00','Statuscode','Warm_Water_Compressor_active')",
    ] {
        pg.batch_execute("SAVEPOINT proof").await.unwrap();
        pg.batch_execute(broken).await.unwrap();
        assert!(archive().await.unwrap().is_none(), "{broken}");
        pg.batch_execute("ROLLBACK TO proof; RELEASE proof").await.unwrap();
    }
    pg.batch_execute(
        "SAVEPOINT archive_tail; DELETE FROM ebusd_poll_text WHERE time='2026-11-30 07:55:19+00'",
    )
    .await
    .unwrap();
    assert!(archive_only(ChargeStatus::Unknown).await.unwrap().is_none());
    assert!(bound().await.unwrap().is_some());
    pg.batch_execute("ROLLBACK TO archive_tail; RELEASE archive_tail")
        .await
        .unwrap();
    pg.batch_execute("SAVEPOINT archive_tail; DELETE FROM ebusd_poll WHERE field='HwcStorageTemp' AND time >= '2026-11-30 07:53:20+00'").await.unwrap();
    assert!(archive_only(ChargeStatus::Unknown).await.unwrap().is_none());
    pg.batch_execute("ROLLBACK TO archive_tail; RELEASE archive_tail")
        .await
        .unwrap();

    for broken in [
        "UPDATE ebusd_poll SET value=9562 WHERE field='YieldHwc' AND time='2026-11-30 07:50:29+00'",
        "UPDATE multical SET dhw_volume_v1=30 WHERE time='2026-11-30 07:55:30+00'",
    ] {
        pg.batch_execute("SAVEPOINT continuity").await.unwrap();
        pg.batch_execute(broken).await.unwrap();
        assert!(bound().await.unwrap().is_none(), "{broken}");
        pg.batch_execute("ROLLBACK TO continuity; RELEASE continuity")
            .await
            .unwrap();
    }
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_gap_reconciles_an_overnight_shower_without_a_live_point() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE multical (LIKE multical);
         CREATE TEMP TABLE ebusd_poll_text (time timestamptz, field text, value text);
         CREATE TEMP TABLE ebusd_poll (time timestamptz, field text, value float8);
         INSERT INTO multical (time, dhw_volume_v1, dhw_t1, dhw_flow) VALUES
           ('2026-11-30 00:27:40+00', 140140, 47.65, 0),
           ('2026-11-30 07:55:30+00', 140190, 45.7, 360),
           ('2026-11-30 07:55:40+00', 140200, 45.65, 360),
           ('2026-11-30 07:55:50+00', 140200, 45.65, 0);
         INSERT INTO ebusd_poll_text VALUES
           ('2026-11-29 23:42:06+00', 'Statuscode', 'Warm_Water_Compressor_active');
         INSERT INTO ebusd_poll_text
           SELECT t, 'Statuscode', 'Heating_Compressor_active' FROM generate_series(
           '2026-11-30 00:27:40+00'::timestamptz, '2026-11-30 07:55:50+00', '5 min') AS t;
         INSERT INTO ebusd_poll
           SELECT t, 'YieldHwc', 9561 FROM generate_series(
           '2026-11-30 00:16:50+00'::timestamptz, '2026-11-30 07:55:50+00', '58 min') AS t;
         INSERT INTO ebusd_poll
           SELECT t, 'HwcStorageTemp', 45.5 FROM generate_series(
           '2026-11-30 00:27:30+00'::timestamptz, '2026-11-30 07:55:50+00', '120 sec') AS t;
         INSERT INTO ebusd_poll VALUES
           ('2026-11-30 07:50:29+00', 'YieldHwc', 9561),
           ('2026-11-30 07:55:00+00', 'HwcStorageTemp', 3.2342e-42);",
    )
    .await
    .unwrap();
    let (from, end, heat, full) = (
        "2026-11-30T00:27:40Z".parse::<DateTime<Utc>>().unwrap(),
        "2026-11-30T07:55:50Z".parse::<DateTime<Utc>>().unwrap(),
        "2026-11-29T23:42:06Z".parse::<DateTime<Utc>>().unwrap(),
        "2026-11-29T23:38:55Z".parse::<DateTime<Utc>>().unwrap(),
    );
    let state = test_app_state(dead_test_pg());
    let anchor = {
        let mut s = state.dhw_state.lock().await;
        s.set_point(sample(from, 140140., 47.65), 219.6);
        s.last_verified_full_at = Some(full);
        remember_gap_anchor(&mut s, from, ChargeStatus::Idle, Some(wt(45.5)));
        break_dhw_continuity(&mut s);
        s.gap_anchor.unwrap()
    };
    let latest = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
    let cfg = HubConfig::default().dhw;
    let recover = || {
        dhw_gap::recover_register_gap(
            &pg,
            anchor,
            latest,
            end,
            (ChargeStatus::Idle, Some(wt(45.5))),
            &[],
            &cfg,
        )
    };
    // The last archived 45.5°C reading follows a live-only minimum.
    // Without a current probe, the archive must still respect that minimum.
    for (minimum, supported) in [(44.5, true), (44.49, false)] {
        let refreshed = dhw_gap::recover_register_gap(
            &pg,
            anchor,
            latest,
            end,
            (ChargeStatus::Idle, None),
            &[(end - TimeDelta::seconds(30), wt(minimum))],
            &cfg,
        )
        .await
        .unwrap();
        assert_eq!(refreshed.is_some(), supported);
    }
    let estimate = recover().await.unwrap().unwrap();
    {
        let mut s = state.dhw_state.lock().await;
        s.cursor = Some(latest.validated().unwrap());
        s.last_dhw_heating_at = last_observed_dhw_heating(&pg, end).await.unwrap();
        s.quantity = Quantity::Gap(estimate);
    }
    let Json(view) = hot_water_snapshot(state.clone(), end).await;
    assert!(view["remaining_litres"].is_null());
    assert_eq!(
        view["remaining_litres_range"],
        serde_json::json!({"min": 149.6, "max": 169.6})
    );
    assert_eq!(view["last_dhw_heating_at"], heat.to_rfc3339());
    assert_eq!(view["last_verified_full_at"], full.to_rfc3339());
    let Json(stale) = hot_water_snapshot(state.clone(), end + TimeDelta::seconds(61)).await;
    assert!(stale["remaining_litres_range"].is_null());

    pg.batch_execute(
        "UPDATE ebusd_poll SET value = 9562 WHERE field='YieldHwc' AND time='2026-11-30 07:50:29+00'",
    )
    .await
    .unwrap();
    assert!(recover().await.unwrap().is_none());
    {
        let mut s = state.dhw_state.lock().await;
        apply_dhw_sample(
            &mut s,
            &cfg,
            Some(latest),
            end,
            ChargeStatus::Active,
            Some(wt(45.5)),
        );
        assert!(s.gap_anchor.is_none() && matches!(s.quantity, Quantity::Unknown));
    }
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_june_restart_stays_unknown_until_a_new_verified_full_charge() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE dhw (LIKE dhw);
         CREATE TEMP TABLE multical (LIKE multical);
         CREATE TEMP TABLE ebusd_poll_text (time timestamptz, field text, value text);
         CREATE TEMP TABLE ebusd_poll (time timestamptz, field text, value float8);
         INSERT INTO dhw (time, remaining_litres, t1, hwc_storage, charge_state)
             VALUES ('2026-06-19 01:27:10+00', 157, 45.10, 43, 'standby');
         INSERT INTO multical (time, dhw_volume_v1, dhw_t1, dhw_flow) VALUES
             ('2026-06-19 01:27:10+00', 115720, 45.10, 0),
             ('2026-06-19 19:37:30+00', 115820, 44.68, 0);
         INSERT INTO ebusd_poll_text VALUES
             ('2026-06-19 01:26:41+00', 'Statuscode', 'Standby'),
             ('2026-06-19 01:27:11+00', 'Statuscode', 'Standby'),
             ('2026-06-19 19:37:41+00', 'Statuscode', 'Standby');
         INSERT INTO ebusd_poll VALUES
             ('2026-06-19 01:26:41+00', 'HwcStorageTemp', 43),
             ('2026-06-19 19:37:10+00', 'HwcStorageTemp', 43.5);",
    )
    .await
    .unwrap();
    let meter = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
    let now = meter.time + TimeDelta::seconds(12);
    assert!(dhw_gap::restart_range(&pg, meter, now, wt(43.5), 220.0)
        .await
        .unwrap()
        .is_none());

    let mut s = test_state();
    let cfg = test_cfg();
    s.full_litres = 220.0;
    s.quantity = Quantity::Unknown;
    s.pending_write = true;
    s.charge_phase = ChargePhase::Untracked;
    let should_write = apply_dhw_sample(
        &mut s,
        &cfg,
        Some(meter),
        now,
        ChargeStatus::Idle,
        Some(wt(43.5)),
    );
    persist_dhw_tick(&mut s, should_write, &pg).await;
    let marker = pg
        .query_one(
            "SELECT remaining_litres, t1, charge_state FROM dhw ORDER BY time DESC LIMIT 1",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(marker.get::<_, Option<f64>>(0), None);
    assert_eq!(marker.get::<_, Option<f64>>(1), None);
    assert_eq!(marker.get::<_, String>(2), "unknown");
    assert!(!s.pending_write);

    for (seconds, charge, lower) in [
        (20, ChargeStatus::Active, 43.5),
        (30, ChargeStatus::Active, 45.0),
        (40, ChargeStatus::Idle, 45.0),
    ] {
        let time = meter.time + TimeDelta::seconds(seconds);
        let meter = MeterSample { time, ..meter };
        let should_write =
            apply_dhw_sample(&mut s, &cfg, Some(meter), time, charge, Some(wt(lower)));
        assert_eq!(should_write, seconds == 40);
        persist_dhw_tick(&mut s, should_write, &pg).await;
    }
    assert!(matches!(s.quantity, Quantity::Known(_)));
    assert_eq!(s.quantity.litres(), Some(220.0));
    let row = pg
        .query_one(
            "SELECT remaining_litres FROM dhw WHERE charge_state = 'full'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, f64>(0), 220.0);
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_tank_probes_return_latest_usable_source_timestamps_independently() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE multical (time timestamptz, dhw_t1 real);
         CREATE TEMP TABLE ebusd_poll (time timestamptz, field text, value real);
         INSERT INTO multical VALUES
           (now() - interval '30 seconds', 45.25),
           (now() - interval '10 seconds', NULL),
           (now() - interval '5 seconds', 'NaN'),
           (now() + interval '1 minute', 60);
         INSERT INTO ebusd_poll VALUES
           (now() - interval '2 hours', 'HwcStorageTemp', 38),
           (now() - interval '40 seconds', 'HwcStorageTemp', 34.5),
           (now() - interval '20 seconds', 'HwcStorageTemp', 3.2342e-42),
           (now() - interval '10 seconds', 'HwcStorageTemp', 131077),
           (now(), 'FlowTemp', 59);",
    )
    .await
    .unwrap();
    let now: DateTime<Utc> = pg.query_one("SELECT now()", &[]).await.unwrap().get(0);
    for (probe, celsius, age) in [(TankProbe::Top, 45.25, 30), (TankProbe::Bottom, 34.5, 40)] {
        let sample = latest_tank_temperature(&pg, probe).await.unwrap();
        assert_eq!(sample.celsius, celsius);
        assert_eq!(
            sample.sample_at,
            (now - TimeDelta::seconds(age)).to_rfc3339()
        );
    }
    pg.execute(
        "DELETE FROM ebusd_poll WHERE field='HwcStorageTemp' AND value=34.5",
        &[],
    )
    .await
    .unwrap();
    assert!(latest_tank_temperature(&pg, TankProbe::Bottom)
        .await
        .is_none());
    assert!(latest_tank_temperature(&pg, TankProbe::Top).await.is_some());
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_latest_hot_outlet_temperature_must_be_usable() {
    let mut client = real_pg_client().await;
    let pg = client.transaction().await.unwrap();
    pg.batch_execute(
        "CREATE TEMP TABLE multical (time timestamptz, dhw_t1 real);
         INSERT INTO multical VALUES (now() - interval '1 minute', 48), (now(), NULL)",
    )
    .await
    .unwrap();
    assert_eq!(get_current_t1(&pg).await, (0.0, String::new()));
    for value in [
        0.0_f32,
        -0.5,
        100.0,
        f32::NAN,
        f32::INFINITY,
        f32::from_bits(1),
        12.75,
    ] {
        pg.execute(
            "UPDATE pg_temp.multical SET dhw_t1 = $1 WHERE time = now()",
            &[&value],
        )
        .await
        .unwrap();
        let (t1, ts) = get_current_t1(&pg).await;
        if value == 12.75 {
            assert_eq!(t1, 12.75);
            assert!(!ts.is_empty());
        } else {
            assert_eq!((t1, ts), (0.0, String::new()));
        }
    }
    pg.execute("DELETE FROM pg_temp.multical WHERE time = now()", &[])
        .await
        .unwrap();
    assert_eq!(get_current_t1(&pg).await, (0.0, String::new()));
    pg.execute(
        "INSERT INTO pg_temp.multical VALUES (now() + interval '10 seconds', 48)",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(get_current_t1(&pg).await, (0.0, String::new()));
    pg.rollback().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn pg_row_decoding_returns_f64_and_timestamp() {
    let pg = real_pg_client().await;
    let (value, ts) = query_pg_f64(
        &pg,
        "SELECT dhw_t1, time FROM multical \
         WHERE time >= now() - interval '1 hour' \
         ORDER BY time DESC LIMIT 1",
        &[],
    )
    .await;
    assert!(
        value >= 0.0,
        "temperature must be non-negative, got {value}"
    );
    if value > 0.0 {
        assert!(!ts.is_empty(), "non-zero value must have a timestamp");
        assert!(value < 100.0, "temperature must be plausible, got {value}");
    }
}

#[tokio::test]
#[ignore]
async fn pg_insert_includes_explicit_time_column() {
    let mut pg = real_pg_client().await;
    let tx = pg.transaction().await.expect("start transaction");

    let mut s = test_state();
    s.test_litres(111.111);
    write_dhw_to_pg(&tx, &s).await;

    let row = tx
        .query_one(
            "SELECT time FROM dhw \
             WHERE remaining_litres = 111.111 \
             ORDER BY time DESC LIMIT 1",
            &[],
        )
        .await
        .expect("read back inserted row");

    let time: DateTime<Utc> = row.get(0);
    let age = Utc::now() - time;
    assert!(
        age.num_seconds() < 10,
        "inserted row must have a recent timestamp, age={age}"
    );

    tx.rollback().await.expect("rollback transaction");
}

#[tokio::test]
#[ignore]
async fn pg_insert_column_types_match_schema() {
    let mut pg = real_pg_client().await;
    let tx = pg.transaction().await.expect("start transaction");

    let mut s = test_state();
    s.test_litres(122.222);
    write_dhw_to_pg(&tx, &s).await;

    let row = tx
        .query_one(
            "SELECT time, remaining_litres, model_version, t1, hwc_storage, \
             effective_t1, charge_state, crossover, bottom_zone_hot \
             FROM dhw WHERE remaining_litres = 122.222 \
             ORDER BY time DESC LIMIT 1",
            &[],
        )
        .await
        .expect("read back all columns");

    let _time: DateTime<Utc> = row.get(0);
    let remaining: f64 = row.get(1);
    let model_version: i32 = row.get(2);
    let t1: f64 = row.get(3);
    let hwc_storage: f64 = row.get(4);
    let effective_t1: f64 = row.get(5);
    let charge_state: String = row.get(6);
    let crossover: bool = row.get(7);
    let bottom_zone_hot: bool = row.get(8);

    assert!((remaining - 122.222).abs() < f64::EPSILON);
    assert_eq!(model_version, 4);
    assert!((t1 - s.last_sample().unwrap().t1().celsius()).abs() < f64::EPSILON);
    assert!((hwc_storage - s.current_hwc.unwrap().celsius()).abs() < f64::EPSILON);
    assert!((effective_t1 - s.effective_t1).abs() < f64::EPSILON);
    assert_eq!(charge_state, s.charge_state().to_string());
    assert_eq!(crossover, s.crossover_achieved());
    assert_eq!(bottom_zone_hot, s.current_hwc.unwrap().celsius() > 30.0);

    tx.rollback().await.expect("rollback transaction");
}

#[tokio::test]
#[ignore]
async fn pg_consecutive_writes_produce_distinct_rows() {
    let mut pg = real_pg_client().await;
    let tx = pg.transaction().await.expect("start transaction");

    let mut s1 = test_state();
    s1.test_litres(133.331);
    write_dhw_to_pg(&tx, &s1).await;

    let mut s2 = test_state();
    s2.test_litres(133.332);
    write_dhw_to_pg(&tx, &s2).await;

    let rows = tx
        .query(
            "SELECT time, remaining_litres FROM dhw \
             WHERE remaining_litres IN (133.331, 133.332) \
             ORDER BY time ASC",
            &[],
        )
        .await
        .expect("read back test rows");

    assert!(
        rows.len() >= 2,
        "two consecutive writes must produce at least 2 rows, got {}",
        rows.len()
    );

    let t1: DateTime<Utc> = rows[0].get(0);
    let t2: DateTime<Utc> = rows[rows.len() - 1].get(0);
    assert!(t2 >= t1, "second write must have equal or later timestamp");

    tx.rollback().await.expect("rollback transaction");
}

#[tokio::test]
#[ignore]
async fn pg_end_to_end_seeded_integration() {
    let mut pg = real_pg_client().await;
    let tx = pg.transaction().await.expect("start transaction");

    let multical = query_pg_f64(
        &tx,
        "SELECT dhw_volume_v1, time FROM multical \
         WHERE time >= now() - interval '1 hour' \
         ORDER BY time DESC LIMIT 1",
        &[],
    )
    .await;
    assert!(multical.0 >= 0.0, "volume must be non-negative");

    let dhw = query_pg_f64(
        &tx,
        "SELECT remaining_litres, time FROM dhw \
         WHERE time >= now() - interval '24 hours' \
         ORDER BY time DESC LIMIT 1",
        &[],
    )
    .await;
    assert!(dhw.0 >= 0.0, "remaining_litres must be non-negative");

    let capacity = query_pg_f64(
        &tx,
        "SELECT recommended_full_litres, time FROM dhw_capacity \
         WHERE time >= now() - interval '90 days' \
         ORDER BY time DESC LIMIT 1",
        &[],
    )
    .await;
    assert!(
        capacity.0 >= 0.0,
        "recommended_full_litres must be non-negative"
    );

    let mut s = test_state();
    s.test_litres(123.456);
    write_dhw_to_pg(&tx, &s).await;

    let (readback, ts) = query_pg_f64(
        &tx,
        "SELECT remaining_litres, time FROM dhw \
         WHERE time >= now() - interval '10 seconds' \
         ORDER BY time DESC LIMIT 1",
        &[],
    )
    .await;

    assert!(
        (readback - 123.456).abs() < f64::EPSILON,
        "round-trip remaining must match: got {readback}"
    );
    assert!(!ts.is_empty(), "round-trip must have a timestamp");

    tx.rollback().await.expect("rollback transaction");
}
