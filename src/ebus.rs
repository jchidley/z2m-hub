use serde::Serialize;

use crate::dhw_types::IO_TIMEOUT;

pub(crate) fn plausible_water_temp(c: f64) -> bool {
    (f64::from(f32::MIN_POSITIVE)..100.0).contains(&c)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct WaterTemp(f64);

impl WaterTemp {
    pub(crate) fn new(c: f64) -> Option<Self> {
        plausible_water_temp(c).then_some(Self(c))
    }

    pub(crate) fn parse(reply: &str) -> Option<Self> {
        Self::new(reply.trim().parse::<f64>().ok()?)
    }

    pub(crate) fn celsius(self) -> f64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChargeStatus {
    Active,
    Idle,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservedCharge {
    Active,
    Idle,
}

impl ChargeStatus {
    pub(crate) fn observed(self) -> Option<ObservedCharge> {
        match self {
            Self::Active => Some(ObservedCharge::Active),
            Self::Idle => Some(ObservedCharge::Idle),
            Self::Unknown => None,
        }
    }
}

pub(crate) async fn ebusd_command(addr: &str, cmd: &str) -> std::io::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    stream.write_all(format!("{cmd}\n").as_bytes()).await?;
    stream.shutdown().await?;
    let mut buf = String::new();
    stream.read_to_string(&mut buf).await?;
    Ok(buf.trim().to_string())
}

pub(crate) fn classify_charge_status(status: Option<&str>) -> ChargeStatus {
    let pump = status.and_then(|reply| {
        let mut fields = reply.split(';');
        for _ in 0..5 {
            let field = fields.next()?.trim();
            if field != "-" && !field.parse::<f64>().is_ok_and(f64::is_finite) {
                return None;
            }
        }
        let pump = fields.next()?.trim();
        fields.next().is_none().then_some(pump)
    });
    match pump {
        Some("hwc") => ChargeStatus::Active,
        Some("off" | "on" | "overrun") => ChargeStatus::Idle,
        _ => ChargeStatus::Unknown,
    }
}

pub(crate) fn circuit_temps(status: &str) -> (Option<WaterTemp>, Option<WaterTemp>) {
    let fields: Vec<_> = status.trim().split(';').collect();
    match fields.as_slice() {
        [flow, ret, _, _, _, "on" | "off" | "overrun" | "hwc"] => {
            (WaterTemp::parse(flow), WaterTemp::parse(ret))
        }
        _ => (None, None),
    }
}

#[derive(Serialize)]
pub(crate) struct DhwCircuitStatus {
    pub ok: bool,
    pub charging: bool,
    pub sfmode: String,
    pub dhw_circuit_active: bool,
    pub flow_temp: Option<WaterTemp>,
    pub return_temp: Option<WaterTemp>,
}

pub(crate) async fn read_dhw_circuit(addr: &str) -> DhwCircuitStatus {
    let sfmode = tokio::time::timeout(IO_TIMEOUT, ebusd_command(addr, "read -f -c 700 HwcSFMode"))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let status = tokio::time::timeout(IO_TIMEOUT, ebusd_command(addr, "read -f -c hmu Status01"))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let dhw_circuit_active = classify_charge_status(Some(&status)) == ChargeStatus::Active;
    let (flow_temp, return_temp) = circuit_temps(&status);
    DhwCircuitStatus {
        ok: true,
        charging: sfmode == "load" || dhw_circuit_active,
        sfmode,
        dhw_circuit_active,
        flow_temp,
        return_temp,
    }
}

pub(crate) async fn read_target_temp(addr: &str) -> Option<f64> {
    ebusd_command(addr, "read -f -c 700 HwcTempDesired")
        .await
        .ok()?
        .parse::<f64>()
        .ok()
}

pub(crate) async fn get_hwc_storage_temp(ebusd_addr: &str) -> Option<WaterTemp> {
    WaterTemp::parse(
        &ebusd_command(ebusd_addr, "read -f -c 700 HwcStorageTemp")
            .await
            .ok()?,
    )
}

pub(crate) async fn read_charge_status(ebusd_addr: &str) -> ChargeStatus {
    let status = ebusd_command(ebusd_addr, "read -f -c hmu Status01")
        .await
        .ok();
    classify_charge_status(status.as_deref())
}

#[cfg(test)]
pub(crate) async fn spawn_ebusd_test_server(
    responses: std::sync::Arc<
        std::collections::HashMap<String, impl AsRef<[u8]> + Send + Sync + 'static>,
    >,
    commands: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ebusd test server");
    let addr = listener.local_addr().unwrap().to_string();
    let expected_connections = responses.len();

    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for _ in 0..expected_connections {
            let (mut stream, _) = listener.accept().await.expect("accept ebusd client");
            let mut cmd = String::new();
            stream
                .read_to_string(&mut cmd)
                .await
                .expect("read ebusd command");
            let cmd = cmd.trim().to_string();
            commands
                .lock()
                .expect("recorded commands mutex")
                .push(cmd.clone());
            let response = responses.get(&cmd).map(AsRef::as_ref).unwrap_or_default();
            stream
                .write_all(response)
                .await
                .expect("write ebusd response");
        }
    });
    (addr, server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    async fn spawn_ebusd_observing_server(
        response: &'static str,
    ) -> (
        tokio::task::JoinHandle<Vec<u8>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind observing ebusd test server");
        let addr = listener.local_addr().unwrap().to_string();

        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut stream, _) = listener
                .accept()
                .await
                .expect("accept observing ebusd client");
            let mut raw = Vec::new();
            stream
                .read_to_end(&mut raw)
                .await
                .expect("read observing ebusd command to eof");
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write observing ebusd response");
            raw
        });

        let client = tokio::spawn(async move {
            let reply = ebusd_command(&addr, "read -f -c 700 HwcStorageTemp")
                .await
                .expect("ebusd_command reply");
            assert_eq!(reply, "done");
        });

        (server, client)
    }

    #[test]
    fn status01_hwc_suffix_marks_charging() {
        let status = "50.0;37.5;8.0;55.0;49.0;hwc";
        assert_eq!(classify_charge_status(Some(status)), ChargeStatus::Active);
        assert_eq!(
            circuit_temps(status),
            (Some(WaterTemp(50.0)), Some(WaterTemp(37.5)))
        );
    }

    #[test]
    fn pump_off_does_not_indicate_a_charge() {
        let status = "50.0;36.0;8.0;55.0;49.0;off";
        assert_eq!(classify_charge_status(Some(status)), ChargeStatus::Idle);
        assert_eq!(
            circuit_temps(status),
            (Some(WaterTemp(50.0)), Some(WaterTemp(36.0)))
        );
    }

    #[test]
    fn unavailable_circuit_temperatures_are_not_zero() {
        assert_eq!(circuit_temps("garbage"), (None, None));
        assert_eq!(
            circuit_temps("-;44.5;-;-;-;hwc"),
            (None, Some(WaterTemp(44.5)))
        );
        assert_eq!(
            circuit_temps("46;NaN;-;-;-;hwc"),
            (Some(WaterTemp(46.)), None)
        );
    }

    #[tokio::test]
    async fn ebusd_command_sends_one_newline_terminated_request_and_trims_the_reply() {
        let (server, client) = spawn_ebusd_observing_server("  done\n").await;

        client.await.expect("ebusd observing client task");
        let raw = server.await.expect("ebusd observing server task");

        assert_eq!(raw, b"read -f -c 700 HwcStorageTemp\n");
    }

    #[tokio::test]
    async fn ebusd_command_closes_the_write_side_before_waiting_for_the_reply() {
        let (server, client) = spawn_ebusd_observing_server("done").await;

        tokio::time::timeout(std::time::Duration::from_secs(1), client)
            .await
            .expect("ebusd client should finish once server sees eof")
            .expect("ebusd observing client task");
        let raw = tokio::time::timeout(std::time::Duration::from_secs(1), server)
            .await
            .expect("ebusd server should finish once client half-closes")
            .expect("ebusd observing server task");

        assert_eq!(raw, b"read -f -c 700 HwcStorageTemp\n");
    }

    #[tokio::test]
    async fn storage_helper_rejects_unusable_readings() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c 700 HwcStorageTemp".to_string(),
            "47.25".to_string(),
        )]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;

        let temp = get_hwc_storage_temp(&ebusd_addr).await;

        ebusd.await.expect("ebusd task");
        assert_eq!(temp, Some(WaterTemp(47.25)));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c 700 HwcStorageTemp".to_string()]
        );

        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c 700 HwcStorageTemp".to_string(),
            "not-a-number".to_string(),
        )]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;

        let temp = get_hwc_storage_temp(&ebusd_addr).await;

        ebusd.await.expect("ebusd task");
        assert_eq!(temp, None);
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c 700 HwcStorageTemp".to_string()]
        );
    }

    #[tokio::test]
    async fn charging_helper_reads_physical_pump_mode() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c hmu Status01".to_string(),
            "50.0;37.5;8.0;55.0;49.0;hwc".to_string(),
        )]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;

        assert_eq!(read_charge_status(&ebusd_addr).await, ChargeStatus::Active);

        ebusd.await.expect("ebusd task");
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c hmu Status01".to_string(),]
        );

        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c hmu Status01".to_string(),
            "50.0;37.5;8.0;55.0;49.0;off".to_string(),
        )]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;

        assert_eq!(read_charge_status(&ebusd_addr).await, ChargeStatus::Idle);

        ebusd.await.expect("ebusd task");
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c hmu Status01".to_string(),]
        );
    }
}
