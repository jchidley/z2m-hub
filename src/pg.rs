use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio_postgres::GenericClient;
use tracing::error;

use crate::config::DatabaseConfig;
use crate::dhw::DhwState;
use crate::dhw_types::{MeterSample, IO_TIMEOUT, LIVE_METER_GAP};
use crate::ebus::WaterTemp;

pub(crate) const PHONE_CHECKPOINT_QUERY: &str = "SELECT remaining_litres::float8, time FROM dhw
    WHERE time <= now() AND model_version IN (2,3,4) AND remaining_litres >= 0
    AND remaining_litres < 'Infinity'::float8 ORDER BY time DESC LIMIT 1";

pub(crate) const TANK_TOP_QUERY: &str = "SELECT dhw_t1::float8, time FROM multical
    WHERE time BETWEEN now() - interval '1 hour' AND now()
      AND dhw_t1::float8 >= 1.1754943508222875e-38::float8 AND dhw_t1 < 100
    ORDER BY time DESC LIMIT 1";

pub(crate) const TANK_BOTTOM_QUERY: &str = "SELECT value::float8, time FROM ebusd_poll
    WHERE field = 'HwcStorageTemp' AND time BETWEEN now() - interval '1 hour' AND now()
      AND value::float8 >= 1.1754943508222875e-38::float8 AND value < 100
    ORDER BY time DESC LIMIT 1";

pub(crate) const CURRENT_T1_QUERY: &str = "SELECT t1, time FROM ( \
    SELECT dhw_t1::float8 AS t1, time FROM multical \
    WHERE time BETWEEN now() - interval '25 seconds' AND now() \
    ORDER BY time DESC LIMIT 1 \
    ) AS latest WHERE t1 IS NOT NULL";

#[async_trait]
pub(crate) trait PgAccess: Send + Sync {
    async fn query_f64(&self, query: &str) -> (f64, String);
    async fn write_dhw(&self, s: &DhwState) -> bool;
}

#[derive(Debug)]
pub(crate) struct ReconnectingPg {
    config: DatabaseConfig,
}

impl ReconnectingPg {
    pub(crate) fn new(config: DatabaseConfig) -> Self {
        Self { config }
    }

    // One session per operation. Poll the driver in the caller's scope:
    // cancellation, shutdown and timeout drop the socket even on a stalled query.
    pub(crate) async fn with_timeout<T, F, Fut>(
        &self,
        f: F,
    ) -> Result<Result<T, tokio_postgres::Error>, tokio::time::error::Elapsed>
    where
        F: FnOnce(tokio_postgres::Client) -> Fut,
        Fut: std::future::Future<Output = Result<T, tokio_postgres::Error>>,
    {
        tokio::time::timeout(IO_TIMEOUT, async {
            let (client, connection) =
                tokio_postgres::connect(&self.config.to_connection_string(), tokio_postgres::NoTls)
                    .await?;
            let operation = f(client);
            tokio::pin!(operation);
            tokio::select! {
                result = &mut operation => result,
                closed = connection => {
                    closed?;
                    operation.await
                }
            }
        })
        .await
    }
}

#[async_trait]
impl PgAccess for ReconnectingPg {
    async fn query_f64(&self, query: &str) -> (f64, String) {
        match self
            .with_timeout(|client| async move { Ok(query_pg_f64(&client, query, &[]).await) })
            .await
        {
            Ok(Ok(value)) => value,
            Ok(Err(e)) => {
                error!(
                    "PostgreSQL read failed at {}:{}: {e}",
                    self.config.host, self.config.port
                );
                Default::default()
            }
            Err(_) => {
                error!("PostgreSQL read timed out");
                Default::default()
            }
        }
    }

    async fn write_dhw(&self, s: &DhwState) -> bool {
        match self
            .with_timeout(|client| async move { Ok(write_dhw_to_pg(&client, s).await) })
            .await
        {
            Ok(Ok(written)) => written,
            Ok(Err(e)) => {
                error!(
                    "PostgreSQL write failed at {}:{}: {e}",
                    self.config.host, self.config.port
                );
                false
            }
            Err(_) => {
                error!("PostgreSQL write timed out");
                false
            }
        }
    }
}

pub(crate) async fn query_pg_f64<C>(
    pg: &C,
    query: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> (f64, String)
where
    C: GenericClient + Sync,
{
    match pg.query_opt(query, params).await {
        Ok(Some(row)) => {
            let value: f64 = row.try_get(0).unwrap_or(0.0);
            let timestamp: String = row
                .try_get::<_, DateTime<Utc>>(1)
                .map(|t| t.to_rfc3339())
                .unwrap_or_default();
            (value, timestamp)
        }
        Ok(None) => (0.0, String::new()),
        Err(e) => {
            error!("PostgreSQL query error: {e}");
            (0.0, String::new())
        }
    }
}

pub(crate) async fn query_meter_window(
    pg: &(impl GenericClient + Sync),
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<MeterSample>, tokio_postgres::Error> {
    pg.query(
        "SELECT time, dhw_volume_v1::float8, dhw_t1::float8, dhw_flow::float8
         FROM multical WHERE time BETWEEN $1 AND $2 ORDER BY time",
        &[&since, &until],
    )
    .await?
    .iter()
    .map(MeterSample::decode)
    .collect()
}

pub(crate) async fn query_status_history(
    pg: &(impl GenericClient + Sync),
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<(DateTime<Utc>, Option<String>)>, tokio_postgres::Error> {
    pg.query(
        "SELECT time, value FROM ebusd_poll_text
         WHERE field = 'Statuscode' AND time BETWEEN $1 AND $2 ORDER BY time",
        &[&since, &until],
    )
    .await?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

pub(crate) async fn query_storage_history(
    pg: &(impl GenericClient + Sync),
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<(DateTime<Utc>, Option<f64>)>, tokio_postgres::Error> {
    pg.query(
        "SELECT time, value::float8 FROM ebusd_poll
         WHERE field = 'HwcStorageTemp' AND time BETWEEN $1 AND $2 ORDER BY time",
        &[&since, &until],
    )
    .await?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TankProbe {
    Top,
    Bottom,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct TankTemperature {
    pub celsius: f64,
    pub sample_at: String,
}

pub(crate) async fn latest_tank_temperature(
    pg: &dyn PgAccess,
    probe: TankProbe,
) -> Option<TankTemperature> {
    let query = match probe {
        TankProbe::Top => TANK_TOP_QUERY,
        TankProbe::Bottom => TANK_BOTTOM_QUERY,
    };
    let (celsius, sample_at) = tokio::time::timeout(IO_TIMEOUT, pg.query_f64(query))
        .await
        .ok()?;
    (WaterTemp::new(celsius).is_some() && DateTime::parse_from_rfc3339(&sample_at).is_ok())
        .then_some(TankTemperature { celsius, sample_at })
}

fn parse_hot_outlet(
    celsius: f64,
    sample_at: String,
    now: DateTime<Utc>,
) -> Option<TankTemperature> {
    let at = DateTime::parse_from_rfc3339(&sample_at)
        .ok()?
        .with_timezone(&Utc);
    (WaterTemp::new(celsius).is_some()
        && (TimeDelta::zero()..=LIVE_METER_GAP).contains(&(now - at)))
    .then_some(TankTemperature { celsius, sample_at })
}

pub(crate) async fn latest_hot_outlet_at(
    pg: &dyn PgAccess,
    now: DateTime<Utc>,
) -> Option<TankTemperature> {
    let (celsius, sample_at) = pg.query_f64(CURRENT_T1_QUERY).await;
    parse_hot_outlet(celsius, sample_at, now)
}

pub(crate) async fn latest_hot_outlet(pg: &dyn PgAccess) -> Option<TankTemperature> {
    let (celsius, sample_at) = pg.query_f64(CURRENT_T1_QUERY).await;
    parse_hot_outlet(celsius, sample_at, Utc::now())
}

#[cfg(test)]
pub(crate) async fn get_current_t1(pg: &dyn PgAccess) -> (f64, String) {
    match latest_hot_outlet(pg).await {
        Some(reading) => (reading.celsius, reading.sample_at),
        None => (0.0, String::new()),
    }
}

pub(crate) async fn last_observed_dhw_heating(
    pg: &(impl GenericClient + Sync),
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, tokio_postgres::Error> {
    pg.query_opt(
        "SELECT time FROM ebusd_poll_text WHERE field='Statuscode'
         AND value='Warm_Water_Compressor_active'
         AND time BETWEEN $1::timestamptz - interval '7 days' AND $1
         ORDER BY time DESC LIMIT 1",
        &[&now],
    )
    .await?
    .map(|row| row.try_get(0))
    .transpose()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DhwWriteRow {
    pub remaining_litres: f64,
    pub model_version: i32,
    pub t1: f64,
    pub hwc_storage: Option<f64>,
    pub effective_t1: f64,
    pub charge_state: String,
    pub crossover: bool,
    pub bottom_zone_hot: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DhwCheckpoint {
    Known(DhwWriteRow),
    Unknown,
}

pub(crate) fn dhw_write_row(s: &DhwState) -> DhwCheckpoint {
    s.checkpoint()
}

pub(crate) async fn write_dhw_to_pg<C>(pg: &C, s: &DhwState) -> bool
where
    C: GenericClient + Sync,
{
    let row = match dhw_write_row(s) {
        DhwCheckpoint::Known(row) => row,
        DhwCheckpoint::Unknown => {
            return match pg
                .execute(
                    "INSERT INTO dhw (time, remaining_litres, model_version, charge_state)
                 VALUES (now(), NULL, 4, 'unknown')",
                    &[],
                )
                .await
            {
                Ok(_) => true,
                Err(e) => {
                    error!("PostgreSQL DHW invalidation write error: {e}");
                    false
                }
            };
        }
    };
    let result = pg
        .execute(
            "INSERT INTO dhw (time, remaining_litres, model_version, t1, hwc_storage, \
             effective_t1, charge_state, crossover, bottom_zone_hot) \
             VALUES (now(), $1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                &row.remaining_litres,
                &row.model_version,
                &row.t1,
                &row.hwc_storage,
                &row.effective_t1,
                &row.charge_state,
                &row.crossover,
                &row.bottom_zone_hot,
            ],
        )
        .await;
    match result {
        Ok(_) => true,
        Err(e) => {
            error!("PostgreSQL write error: {e}");
            false
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::dhw::{tests::sample, DhwChargeState};
    use std::{
        sync::{Arc, Mutex as StdMutex},
        time::Duration,
    };

    #[derive(Default)]
    pub(crate) struct FakePg {
        query_results: StdMutex<std::collections::HashMap<String, (f64, String)>>,
    }

    impl FakePg {
        pub(crate) fn with_query_result(self, query: &str, value: f64, timestamp: &str) -> Self {
            self.query_results
                .lock()
                .expect("fake pg query results mutex")
                .insert(query.to_string(), (value, timestamp.to_string()));
            self
        }
    }

    #[async_trait]
    impl PgAccess for FakePg {
        async fn query_f64(&self, query: &str) -> (f64, String) {
            self.query_results
                .lock()
                .expect("fake pg query results mutex")
                .get(query)
                .cloned()
                .unwrap_or((0.0, String::new()))
        }

        async fn write_dhw(&self, _s: &DhwState) -> bool {
            true
        }
    }

    pub(crate) fn dead_test_pg() -> Arc<dyn PgAccess> {
        Arc::new(FakePg::default())
    }

    pub(crate) fn unreachable_pg_config() -> DatabaseConfig {
        let addr = std::net::TcpListener::bind(("127.0.0.1", 0))
            .expect("bind ephemeral port for unreachable pg config")
            .local_addr()
            .expect("read unreachable pg config addr");
        DatabaseConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            dbname: "test".to_string(),
            user: "test".to_string(),
        }
    }

    async fn dead_pg_client() -> Arc<tokio_postgres::Client> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port for PG mock");
        let addr = listener.local_addr().expect("get local addr");
        let accept_handle = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await.expect("accept PG connection");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let auth_ok: &[u8] = &[b'R', 0, 0, 0, 8, 0, 0, 0, 0];
            let ready: &[u8] = &[b'Z', 0, 0, 0, 5, b'I'];
            stream.write_all(auth_ok).await.expect("send auth ok");
            stream.write_all(ready).await.expect("send ready");
            drop(stream);
        });
        let (client, connection) = tokio_postgres::connect(
            &format!("host=127.0.0.1 port={} user=test dbname=test", addr.port()),
            tokio_postgres::NoTls,
        )
        .await
        .expect("connect to mock PG");
        tokio::spawn(connection);
        let _ = accept_handle.await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        Arc::new(client)
    }

    fn expect_row(s: &DhwState) -> DhwWriteRow {
        match dhw_write_row(s) {
            DhwCheckpoint::Known(row) => row,
            DhwCheckpoint::Unknown => panic!("expected known checkpoint row"),
        }
    }

    #[test]
    fn dhw_write_row_maps_all_dhw_columns_from_state() {
        let mut s = crate::dhw::tests::test_state();
        s.set_point(sample(Utc::now(), 1000., 51.23), 134.5);
        s.test_temperatures(47.89, 49.67);
        s.test_phase(DhwChargeState::Full, true);

        let row = expect_row(&s);

        assert_eq!(
            row,
            DhwWriteRow {
                remaining_litres: 134.5,
                model_version: 4,
                t1: 51.23,
                hwc_storage: Some(47.89),
                effective_t1: 49.67,
                charge_state: "full".to_string(),
                crossover: true,
                bottom_zone_hot: Some(true),
            }
        );
    }

    #[test]
    fn bottom_zone_hot_threshold_at_thirty_degrees() {
        let mut s = crate::dhw::tests::test_state();

        s.test_temperatures(30.1, 50.);
        assert_eq!(expect_row(&s).bottom_zone_hot, Some(true));

        s.test_temperatures(30.0, 50.);
        assert_eq!(expect_row(&s).bottom_zone_hot, Some(false));

        s.test_temperatures(20.0, 50.);
        assert_eq!(expect_row(&s).bottom_zone_hot, Some(false));
    }

    #[test]
    fn dhw_write_row_encodes_all_charge_states_correctly() {
        let mut s = crate::dhw::tests::test_state();
        for (state, expected) in [
            (DhwChargeState::Full, "full"),
            (DhwChargeState::Partial, "partial"),
            (DhwChargeState::Standby, "standby"),
            (DhwChargeState::ChargingBelow, "charging_below"),
            (DhwChargeState::ChargingUniform, "charging_uniform"),
        ] {
            s.test_phase(state, false);
            let row = expect_row(&s);
            assert_eq!(row.charge_state, expected, "wrong string for {state:?}");
        }
    }

    #[tokio::test]
    async fn query_fallback_returns_zero_defaults_on_transport_failure() {
        let pg = dead_pg_client().await;

        let (value, timestamp) = query_pg_f64(
            pg.as_ref(),
            "SELECT dhw_t1, time FROM multical ORDER BY time DESC LIMIT 1",
            &[],
        )
        .await;

        assert_eq!(value, 0.0);
        assert_eq!(timestamp, "");
    }

    #[tokio::test]
    async fn cancelled_query_closes_socket_and_next_operation_reconnects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pg = ReconnectingPg::new(DatabaseConfig {
            port: listener.local_addr().unwrap().port(),
            ..DatabaseConfig::default()
        });
        let (sent, stalled) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            // First connection dies at startup; second stalls with a query in flight.
            drop(listener.accept().await.unwrap());
            let mut signal = Some(sent);
            for stall in [true, false] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let len = socket.read_u32().await.unwrap();
                assert!((8..4096).contains(&len));
                socket
                    .read_exact(&mut vec![0; len as usize - 4])
                    .await
                    .unwrap();
                socket
                    .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                    .await
                    .unwrap();
                let mut query = [0; 6];
                socket.read_exact(&mut query).await.unwrap();
                assert_eq!(&query, b"Q\0\0\0\x05\0");
                if stall {
                    signal.take().unwrap().send(()).unwrap();
                } else {
                    socket.write_all(b"I\0\0\0\x04Z\0\0\0\x05I").await.unwrap();
                }
                assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
            }
        });
        let probe = || pg.with_timeout(|client| async move { client.simple_query("").await });
        assert!(probe().await.unwrap().is_err());
        tokio::select! {
            result = probe() => panic!("stalled query returned: {result:?}"),
            _ = stalled => {}
        }
        probe().await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn reconnecting_reader_returns_zero_defaults_when_connect_fails() {
        let pg = ReconnectingPg::new(unreachable_pg_config());

        let (value, timestamp) = pg
            .query_f64("SELECT dhw_t1, time FROM multical ORDER BY time DESC LIMIT 1")
            .await;

        assert_eq!(value, 0.0);
        assert_eq!(timestamp, "");
    }

    #[tokio::test]
    async fn reconnecting_writer_ignores_connect_failures_before_a_session_exists() {
        let pg = ReconnectingPg::new(unreachable_pg_config());
        let s = crate::dhw::tests::test_state();

        pg.write_dhw(&s).await;
    }

    #[tokio::test]
    async fn write_failure_does_not_stop_the_caller() {
        let pg = dead_pg_client().await;
        let s = crate::dhw::tests::test_state();

        write_dhw_to_pg(pg.as_ref(), &s).await;
    }

    #[tokio::test]
    async fn write_to_unreachable_server_does_not_stop_the_caller() {
        let pg = dead_pg_client().await;
        let s = crate::dhw::tests::test_state();

        write_dhw_to_pg(pg.as_ref(), &s).await;
    }
}
