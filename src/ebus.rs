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

fn plausible_status01_temp(c: f64) -> bool {
    c.is_finite()
        && (-50.0..100.0).contains(&c)
        && (c == 0.0 || c.abs() >= f64::from(f32::MIN_POSITIVE))
}

pub(crate) fn classify_charge_status(status: Option<&str>) -> ChargeStatus {
    let pump = status.and_then(|reply| {
        let mut fields = reply.split(';');
        for _ in 0..5 {
            let field = fields.next()?.trim();
            if field != "-" && !field.parse::<f64>().is_ok_and(plausible_status01_temp) {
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
        [flow, ret, extra @ .., "on" | "off" | "overrun" | "hwc"] if extra.len() == 3 => {
            let extra_valid = extra.iter().all(|field| {
                let field = field.trim();
                field == "-" || field.parse::<f64>().is_ok_and(plausible_status01_temp)
            });
            if extra_valid {
                (WaterTemp::parse(flow), WaterTemp::parse(ret))
            } else {
                (None, None)
            }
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
    let charge_status = classify_charge_status(Some(&status));
    let dhw_circuit_active = charge_status == ChargeStatus::Active;
    let (flow_temp, return_temp) = if charge_status == ChargeStatus::Unknown {
        (None, None)
    } else {
        circuit_temps(&status)
    };
    DhwCircuitStatus {
        ok: true,
        charging: sfmode == "load" || dhw_circuit_active,
        sfmode,
        dhw_circuit_active,
        flow_temp,
        return_temp,
    }
}

pub(crate) async fn read_target_temp(addr: &str) -> Option<WaterTemp> {
    let reply = tokio::time::timeout(
        IO_TIMEOUT,
        ebusd_command(addr, "read -f -c 700 HwcTempDesired"),
    )
    .await
    .ok()?
    .ok()?;
    WaterTemp::parse(&reply)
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

    #[tokio::test]
    async fn captured_corrupt_storage_and_status01_values_are_rejected_while_zero_outdoor_is_preserved(
    ) {
        let invalid = [
            "5.55452e-39",
            "9.01035e-43",
            "2.15352e-41",
            "-2039.94",
            "136.06",
            "131077",
            "0",
            "100",
            "NaN",
            "inf",
        ];
        for reply in invalid {
            assert_eq!(WaterTemp::parse(reply), None, "{reply}");

            let commands = Arc::new(StdMutex::new(Vec::new()));
            let responses = Arc::new(std::collections::HashMap::from([(
                "read -f -c 700 HwcStorageTemp".to_string(),
                reply.to_string(),
            )]));
            let (addr, server) = spawn_ebusd_test_server(responses, commands).await;
            assert_eq!(get_hwc_storage_temp(&addr).await, None, "storage {reply}");
            server.await.expect("ebusd storage server");

            let commands = Arc::new(StdMutex::new(Vec::new()));
            let responses = Arc::new(std::collections::HashMap::from([(
                "read -f -c 700 HwcTempDesired".to_string(),
                reply.to_string(),
            )]));
            let (addr, server) = spawn_ebusd_test_server(responses, commands).await;
            assert_eq!(read_target_temp(&addr).await, None, "target {reply}");
            server.await.expect("ebusd target server");
        }
        for valid in ["44.5", "44.0", "42.5"] {
            assert!(WaterTemp::parse(valid).is_some(), "{valid}");
        }

        for status in [
            "50.0;37.5;5.55452e-39;55.0;49.0;hwc",
            "50.0;37.5;2.15352e-41;55.0;49.0;off",
            "50.0;37.5;-2039.94;55.0;49.0;hwc",
            "50.0;37.5;136.06;55.0;49.0;off",
            "50.0;37.5;131077;55.0;49.0;hwc",
            "50.0;37.5;NaN;55.0;49.0;hwc",
            "50.0;37.5;inf;55.0;49.0;off",
        ] {
            assert_eq!(
                classify_charge_status(Some(status)),
                ChargeStatus::Unknown,
                "{status}"
            );
            assert_eq!(circuit_temps(status), (None, None), "{status}");
        }

        assert_eq!(
            classify_charge_status(Some("50.0;37.5;0.0;55.0;49.0;hwc")),
            ChargeStatus::Active
        );
        assert_eq!(
            classify_charge_status(Some("50.0;37.5;-5.0;55.0;49.0;off")),
            ChargeStatus::Idle
        );
        assert_eq!(
            circuit_temps("50.0;37.5;0.0;55.0;49.0;hwc"),
            (Some(WaterTemp(50.0)), Some(WaterTemp(37.5)))
        );

        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "auto".to_string()),
            (
                "read -f -c hmu Status01".to_string(),
                "50.0;37.5;2.15352e-41;55.0;49.0;hwc".to_string(),
            ),
        ]));
        let (addr, server) = spawn_ebusd_test_server(responses, commands).await;
        let circuit = read_dhw_circuit(&addr).await;
        server.await.expect("ebusd circuit server");
        assert!(!circuit.dhw_circuit_active);
        assert!(!circuit.charging);
        assert_eq!(circuit.flow_temp, None);
        assert_eq!(circuit.return_temp, None);
    }
}
