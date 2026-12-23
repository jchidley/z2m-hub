use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tokio::sync::{broadcast, Mutex};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::dhw::{DhwState, DisplayEstimate};
use crate::dhw_history;
use crate::dhw_types::IO_TIMEOUT;
use crate::ebus::{
    ebusd_command, get_hwc_storage_temp, read_dhw_circuit, read_target_temp, DhwCircuitStatus,
    WaterTemp,
};
use crate::lighting::{AutomationState, Power};
use crate::pg::{
    latest_hot_outlet, latest_hot_outlet_at, latest_tank_temperature, PgAccess, ReconnectingPg,
    TankProbe, TankTemperature, PHONE_CHECKPOINT_QUERY,
};
use crate::z2m::{send_light, Z2mMessage, LIGHTS};

pub(crate) const HTTP_PORT: u16 = 3030;
const HOME_PAGE: &str = include_str!("dashboard.html");

#[derive(Clone)]
pub(crate) struct AppState {
    pub ebusd_addr: String,
    pub heating_url: String,
    pub http_client: reqwest::Client,
    pub pg: Arc<dyn PgAccess>,
    pub cmd_tx: broadcast::Sender<Z2mMessage>,
    pub automation: Arc<Mutex<AutomationState>>,
    pub z2m_state: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    pub dhw_state: Arc<Mutex<DhwState>>,
}

pub(crate) fn router(app_state: AppState, pg: Arc<ReconnectingPg>) -> Router {
    Router::new()
        .route("/", get(page_home))
        .route("/api/hot-water", get(api_hot_water))
        .route(
            "/api/dhw/draws",
            get({
                let pg = pg.clone();
                move || async move { api_dhw_draws(&pg).await }
            }),
        )
        .route("/api/lights/{name}/on", post(api_light_on))
        .route("/api/lights/{name}/off", post(api_light_off))
        .route("/api/lights/{name}/toggle", post(api_light_toggle))
        .route("/api/lights", get(api_lights_state))
        .route("/api/dhw/boost", post(api_dhw_boost))
        .route("/api/dhw/status", get(api_dhw_status))
        .route("/api/dhw/circuit", get(api_dhw_circuit))
        .route("/api/dhw/tank/{probe}", get(api_dhw_tank_temperature))
        .route("/api/heating/status", get(api_heating_status))
        .route("/api/heating/feedback", post(api_heating_feedback))
        .route("/api/heating/action/{action}", post(api_heating_action))
        .with_state(app_state)
}

async fn page_home() -> Html<&'static str> {
    Html(HOME_PAGE)
}

pub(crate) async fn api_hot_water(State(state): State<AppState>) -> Json<serde_json::Value> {
    hot_water_snapshot(state, Utc::now()).await
}

pub(crate) async fn hot_water_snapshot(
    state: AppState,
    now: DateTime<Utc>,
) -> Json<serde_json::Value> {
    let dhw = state.dhw_state.lock().await.view(now);
    let multical_stale = dhw.multical_stale;
    let inputs_unavailable =
        multical_stale || dhw.current_hwc.is_none() || dhw.charge_status_unavailable;
    let estimate_unknown = dhw.litres.is_none();
    let range = dhw.range;
    let previous = dhw
        .last_known
        .filter(|(at, _)| *at <= now && estimate_unknown && range.is_none())
        .map(|(at, estimate)| match estimate {
            DisplayEstimate::Point(litres) => {
                serde_json::json!({"litres":litres,"sample_at":at.to_rfc3339()})
            }
            DisplayEstimate::Range(bounds) => {
                serde_json::json!({"range":bounds,"sample_at":at.to_rfc3339()})
            }
        });
    let need_checkpoint = estimate_unknown && range.is_none() && previous.is_none();
    let mut view = serde_json::json!({
        "last_known_estimate":previous,
        "remaining_litres": dhw.litres,
        "remaining_litres_range": range.map(|(_, bounds)| bounds),
        "full_litres": dhw.full_litres,
        "last_dhw_heating_at": dhw.last_dhw_heating_at.map(|at| at.to_rfc3339()),
        "last_verified_full_at": dhw.last_verified_full_at.map(|at| at.to_rfc3339()),
        "hot_reference_at": dhw.hot_reference_at.filter(|_| !estimate_unknown).map(|at|at.to_rfc3339()),
        "effective_t1": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.effective_t1) },
        "charge_state": if estimate_unknown || inputs_unavailable { "unknown".to_string() } else { dhw.charge_state.to_string() },
        "crossover_achieved": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.crossover_achieved) },
        "t1": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.current_t1.map(WaterTemp::celsius)) },
        "charge_status_unavailable": dhw.charge_status_unavailable,
        "storage_unavailable": dhw.current_hwc.is_none(),
        "hwc_storage": dhw.current_hwc.map(WaterTemp::celsius),
        "multical_stale": multical_stale,
        "timestamp": range.map(|(at, _)| at.to_rfc3339()).or(dhw.multical_timestamp),
        "ok": true
    });
    if need_checkpoint {
        if let Ok((litres, at)) =
            tokio::time::timeout(IO_TIMEOUT, state.pg.query_f64(PHONE_CHECKPOINT_QUERY)).await
        {
            if !at.is_empty() && litres.is_finite() && litres >= 0.0 {
                view["last_recorded_estimate"] =
                    serde_json::json!({"litres":litres,"recorded_at":at});
            }
        }
    }
    Json(view)
}

pub(crate) async fn api_light_on(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    request_light(&state, name, Some(Power::On)).await
}

async fn api_light_off(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    request_light(&state, name, Some(Power::Off)).await
}

pub(crate) async fn api_light_toggle(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    request_light(&state, name, None).await
}

async fn request_light(
    state: &AppState,
    name: String,
    requested: Option<Power>,
) -> Json<serde_json::Value> {
    if !LIGHTS.contains(&name.as_str()) {
        return Json(serde_json::json!({"ok": false, "error": "unknown light"}));
    }
    let mut automation = state.automation.lock().await;
    let power = match requested {
        Some(power) => power,
        None => {
            let zs = state.z2m_state.lock().await;
            match zs.get(&name).and_then(Power::from_payload) {
                Some(Power::On) => Power::Off,
                _ => Power::On,
            }
        }
    };
    automation.dashboard(&name, power, Instant::now(), &mut |light, power| {
        send_light(&state.cmd_tx, light, power)
    });
    Json(serde_json::json!({"ok": true, "light": name, "state": power.name()}))
}

pub(crate) async fn api_lights_state(State(state): State<AppState>) -> Json<serde_json::Value> {
    let zs = state.z2m_state.lock().await;
    let mut lights = serde_json::Map::new();
    for &name in LIGHTS {
        let on = zs.get(name).and_then(Power::from_payload) == Some(Power::On);
        lights.insert(name.to_string(), serde_json::json!({"on": on}));
    }
    Json(serde_json::json!({"ok": true, "lights": lights}))
}

async fn api_dhw_boost(State(state): State<AppState>) -> Json<serde_json::Value> {
    match tokio::time::timeout(
        IO_TIMEOUT,
        ebusd_command(&state.ebusd_addr, "write -c 700 HwcSFMode load"),
    )
    .await
    {
        Ok(Ok(resp)) if resp == "done" => {
            info!("HTTP: DHW boost (HwcSFMode=load) requested");
            Json(serde_json::json!({"ok": true}))
        }
        Ok(Ok(resp)) => {
            error!("DHW boost unexpected response: {resp}");
            Json(serde_json::json!({"ok": false, "error": resp}))
        }
        Ok(Err(e)) => {
            error!("DHW boost failed: {e}");
            Json(serde_json::json!({"ok": false, "error": e.to_string()}))
        }
        Err(_) => {
            error!("DHW boost timed out");
            Json(serde_json::json!({"ok": false, "error": "timed out"}))
        }
    }
}

async fn api_dhw_circuit(State(state): State<AppState>) -> Json<DhwCircuitStatus> {
    Json(read_dhw_circuit(&state.ebusd_addr).await)
}

async fn api_dhw_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    dhw_status_snapshot(state, None).await
}

pub(crate) async fn dhw_status_snapshot(
    state: AppState,
    now: Option<DateTime<Utc>>,
) -> Json<serde_json::Value> {
    let circuit = read_dhw_circuit(&state.ebusd_addr).await;
    let target_temp = read_target_temp(&state.ebusd_addr)
        .await
        .map(WaterTemp::celsius)
        .unwrap_or(0.0);
    let t1_hot = match now {
        Some(now) => latest_hot_outlet_at(state.pg.as_ref(), now).await,
        None => latest_hot_outlet(state.pg.as_ref()).await,
    }
    .map(|reading| reading.celsius);
    let cylinder_temp = tokio::time::timeout(IO_TIMEOUT, get_hwc_storage_temp(&state.ebusd_addr))
        .await
        .ok()
        .flatten();

    Json(serde_json::json!({
        "ok": true,
        "charging": circuit.charging,
        "sfmode": circuit.sfmode,
        "t1_hot": t1_hot,
        "cylinder_temp": cylinder_temp,
        "dhw_circuit_active": circuit.dhw_circuit_active,
        "flow_temp": circuit.flow_temp,
        "return_temp": circuit.return_temp,
        "target_temp": target_temp
    }))
}

async fn api_dhw_draws(pg: &ReconnectingPg) -> (StatusCode, Json<serde_json::Value>) {
    let result = pg
        .with_timeout(|client| async move { dhw_history::read(&client, Utc::now()).await })
        .await;
    match result {
        Ok(Ok(history)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "last_likely_shower": history.last_likely_shower,
                "draws": history.draws,
                "observed_litres": history.observed_litres,
                "history_incomplete": history.history_incomplete,
                "heat_at": history.heat_at.map(|t| t.to_rfc3339())
            })),
        ),
        Err(_) => {
            warn!("DHW draw history timed out");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"ok": false})),
            )
        }
        Ok(Err(err)) => {
            warn!("DHW draw history unavailable: {err}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"ok": false})),
            )
        }
    }
}

async fn api_dhw_tank_temperature(
    State(state): State<AppState>,
    Path(probe): Path<TankProbe>,
) -> Json<Option<TankTemperature>> {
    Json(latest_tank_temperature(state.pg.as_ref(), probe).await)
}

fn heating_proxy_json(
    result: Result<serde_json::Value, String>,
    include_ok_false: bool,
) -> serde_json::Value {
    match result {
        Ok(value) => value,
        Err(error) => {
            if include_ok_false {
                serde_json::json!({"ok": false, "error": error})
            } else {
                serde_json::json!({"error": error})
            }
        }
    }
}

async fn api_heating_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    let result = match state
        .http_client
        .get(format!("{}/status", state.heating_url))
        .send()
        .await
    {
        Ok(resp) => resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    Json(heating_proxy_json(result, false))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum HeatingAction {
    Preview,
    StartTrial,
    Handback,
}

impl HeatingAction {
    fn upstream_path(self) -> &'static str {
        match self {
            Self::Preview => "/mode/heating_preview",
            Self::StartTrial => "/mode/heating_trial",
            Self::Handback => "/handback",
        }
    }
}

async fn api_heating_action(
    State(state): State<AppState>,
    Path(action): Path<HeatingAction>,
) -> Json<serde_json::Value> {
    let url = format!("{}{}", state.heating_url, action.upstream_path());
    relay_heating_request(
        state
            .http_client
            .post(url)
            .timeout(Duration::from_secs(150)),
    )
    .await
}

async fn api_heating_feedback(
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    relay_heating_request(
        state
            .http_client
            .post(format!("{}/trial/feedback", state.heating_url))
            .timeout(Duration::from_secs(20))
            .json(&body),
    )
    .await
}

async fn relay_heating_request(request: reqwest::RequestBuilder) -> Json<serde_json::Value> {
    let result = async {
        let response = request.send().await?;
        let status = response.status();
        let body: serde_json::Value = response.json().await?;
        Ok::<_, reqwest::Error>(if status.is_success() || body["ok"] == false {
            body
        } else {
            serde_json::json!({"ok": false, "error": format!("Controller returned {status}")})
        })
    }
    .await
    .map_err(|e| e.to_string());
    Json(heating_proxy_json(result, true))
}

#[cfg(test)]
pub(crate) fn test_automation_state() -> Arc<Mutex<AutomationState>> {
    Arc::new(Mutex::new(AutomationState::default()))
}

#[cfg(test)]
pub(crate) fn test_app_state(pg: Arc<dyn PgAccess>) -> AppState {
    let (cmd_tx, _) = broadcast::channel(8);
    AppState {
        ebusd_addr: "127.0.0.1:0".into(),
        heating_url: "http://127.0.0.1:0".into(),
        http_client: reqwest::Client::builder().no_proxy().build().unwrap(),
        pg,
        cmd_tx,
        automation: test_automation_state(),
        z2m_state: Arc::new(Mutex::new(HashMap::new())),
        dhw_state: Arc::new(Mutex::new(crate::dhw::tests::test_state())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dhw::{
        break_dhw_continuity, remember_phone_estimate, tests::sample, DhwChargeState,
    };
    use crate::ebus::spawn_ebusd_test_server;
    use crate::pg::{
        tests::{dead_test_pg, FakePg},
        CURRENT_T1_QUERY, TANK_BOTTOM_QUERY, TANK_TOP_QUERY,
    };
    use axum::body::Body;
    use axum::http::Response;
    use axum::response::IntoResponse;
    use std::sync::Mutex as StdMutex;

    type RecordedRequests = Arc<StdMutex<Vec<(String, Option<serde_json::Value>)>>>;

    fn refusing_socket() -> tokio::net::TcpSocket {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        socket
    }

    async fn serve_heating_fixture(app: Router) -> (AppState, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = AppState {
            heating_url: format!("http://{}", listener.local_addr().unwrap()),
            ..test_app_state(dead_test_pg())
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (state, server)
    }

    async fn spawn_heating_test_server(
        requests: RecordedRequests,
    ) -> (AppState, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/status",
                get({
                    let requests = requests.clone();
                    move || {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("GET /status".to_string(), None));
                            Json(serde_json::json!({"ok": true, "status": "idle"}))
                        }
                    }
                }),
            )
            .route(
                "/mode/{mode}",
                post({
                    let requests = requests.clone();
                    move |Path(mode): Path<String>| {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push((format!("POST /mode/{mode}"), None));
                            Json(serde_json::json!({"ok": true, "mode": mode}))
                        }
                    }
                }),
            )
            .route(
                "/trial/feedback",
                post({
                    let requests = requests.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("POST /trial/feedback".into(), Some(body.clone())));
                            let mut receipt = body;
                            receipt["ok"] = true.into();
                            Json(receipt)
                        }
                    }
                }),
            )
            .route(
                "/handback",
                post({
                    let requests = requests.clone();
                    move || {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("POST /handback".to_string(), None));
                            Json(serde_json::json!({"ok": true, "verified": true}))
                        }
                    }
                }),
            );
        serve_heating_fixture(app).await
    }

    async fn spawn_heating_invalid_json_server(
        requests: RecordedRequests,
    ) -> (AppState, tokio::task::JoinHandle<()>) {
        let invalid_json_response = || {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from("not-json"))
                .expect("build invalid json response")
                .into_response()
        };

        let app = Router::new()
            .route(
                "/status",
                get({
                    let requests = requests.clone();
                    move || {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("GET /status".to_string(), None));
                            invalid_json_response()
                        }
                    }
                }),
            )
            .route(
                "/mode/{mode}",
                post({
                    let requests = requests.clone();
                    move |Path(mode): Path<String>| {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push((format!("POST /mode/{mode}"), None));
                            invalid_json_response()
                        }
                    }
                }),
            )
            .route(
                "/handback",
                post({
                    let requests = requests.clone();
                    move || {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("POST /handback".to_string(), None));
                            invalid_json_response()
                        }
                    }
                }),
            );
        serve_heating_fixture(app).await
    }

    #[test]
    fn heating_proxy_passes_success_json_through_unchanged() {
        let payload = serde_json::json!({"ok": true, "mode": "away"});
        let relayed = heating_proxy_json(Ok(payload.clone()), true);

        assert_eq!(relayed, payload);
    }

    #[test]
    fn heating_proxy_mode_errors_include_ok_false() {
        let relayed = heating_proxy_json(Err("transport failed".to_string()), true);

        assert_eq!(
            relayed,
            serde_json::json!({"ok": false, "error": "transport failed"})
        );
    }

    #[test]
    fn heating_proxy_status_errors_omit_ok_false() {
        let relayed = heating_proxy_json(Err("bad json".to_string()), false);

        assert_eq!(relayed, serde_json::json!({"error": "bad json"}));
    }

    #[tokio::test]
    async fn heating_status_calls_upstream_status_with_get() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let (state, server) = spawn_heating_test_server(requests.clone()).await;

        let Json(resp) = api_heating_status(State(state)).await;

        assert_eq!(resp, serde_json::json!({"ok": true, "status": "idle"}));
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("GET /status".to_string(), None)]
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn heating_status_invalid_json_keeps_status_error_shape() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let (state, server) = spawn_heating_invalid_json_server(requests.clone()).await;

        let Json(resp) = api_heating_status(State(state)).await;

        assert!(
            resp.get("ok").is_none(),
            "status errors must omit ok: {resp}"
        );
        assert!(
            resp["error"].as_str().is_some(),
            "status error text missing: {resp}"
        );
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("GET /status".to_string(), None)]
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn heating_status_transport_failures_omit_ok_false() {
        let socket = refusing_socket();
        let state = AppState {
            heating_url: format!("http://{}", socket.local_addr().unwrap()),
            ..test_app_state(dead_test_pg())
        };

        let Json(resp) = api_heating_status(State(state)).await;

        assert!(
            resp.get("ok").is_none(),
            "status should not include ok: {resp}"
        );
        assert!(
            resp["error"].as_str().is_some(),
            "status transport error missing: {resp}"
        );
    }

    #[tokio::test]
    async fn heating_actions_call_only_trial_endpoints() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let (state, server) = spawn_heating_test_server(requests.clone()).await;

        for (action, expected) in [
            (
                HeatingAction::Preview,
                serde_json::json!({"ok":true, "mode":"heating_preview"}),
            ),
            (
                HeatingAction::StartTrial,
                serde_json::json!({"ok":true, "mode":"heating_trial"}),
            ),
            (
                HeatingAction::Handback,
                serde_json::json!({"ok":true, "verified":true}),
            ),
        ] {
            let Json(reply) = api_heating_action(State(state.clone()), Path(action)).await;
            assert_eq!(reply, expected);
        }
        assert_eq!(
            *requests.lock().unwrap(),
            vec![
                ("POST /mode/heating_preview".into(), None),
                ("POST /mode/heating_trial".into(), None),
                ("POST /handback".into(), None),
            ]
        );
        for legacy in ["occupied", "away", "kill", "disabled", "short-absence"] {
            assert!(serde_json::from_value::<HeatingAction>(serde_json::json!(legacy)).is_err());
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn comfort_feedback_only_forwards_the_timestamped_observation() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let (state, server) = spawn_heating_test_server(requests.clone()).await;
        let body = serde_json::json!({"observation_id":"comfort-1","observed_at":"2026-11-29T08:00:00Z",
                "person":"Carol","room":"kitchen","sensation":"too_hot"});
        let Json(reply) = api_heating_feedback(State(state), Json(body.clone())).await;
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["observation_id"], body["observation_id"]);
        assert_eq!(reply["room"], body["room"]);
        assert_eq!(
            *requests.lock().unwrap(),
            vec![("POST /trial/feedback".into(), Some(body))]
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn heating_handback_invalid_json_is_not_success() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let (state, server) = spawn_heating_invalid_json_server(requests.clone()).await;
        let Json(reply) = api_heating_action(State(state), Path(HeatingAction::Handback)).await;
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].is_string());
        assert_eq!(
            *requests.lock().unwrap(),
            vec![("POST /handback".into(), None)]
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn light_toggle_uses_cached_on_state_to_send_off() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();
        {
            let mut zs = state.z2m_state.lock().await;
            zs.insert("hall".to_string(), serde_json::json!({"state": "ON"}));
        }

        let Json(resp) = api_light_toggle(State(state.clone()), Path("hall".to_string())).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["light"], serde_json::json!("hall"));
        assert_eq!(resp["state"], serde_json::json!("OFF"));

        let msg = cmd_rx.try_recv().expect("toggle should publish a command");
        assert_eq!(msg.topic, "hall/set");
        assert_eq!(msg.payload, serde_json::json!({"state": "OFF"}));
    }

    #[tokio::test]
    async fn light_toggle_assumes_off_when_cache_is_missing() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();

        let Json(resp) = api_light_toggle(State(state.clone()), Path("landing".to_string())).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["light"], serde_json::json!("landing"));
        assert_eq!(resp["state"], serde_json::json!("ON"));

        let msg = cmd_rx.try_recv().expect("toggle should publish a command");
        assert_eq!(msg.topic, "landing/set");
        assert_eq!(msg.payload, serde_json::json!({"state": "ON"}));
    }

    #[tokio::test]
    async fn light_toggle_treats_malformed_cached_state_as_off() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();
        {
            let mut zs = state.z2m_state.lock().await;
            zs.insert("landing".to_string(), serde_json::json!({"state": true}));
        }

        let Json(resp) = api_light_toggle(State(state.clone()), Path("landing".to_string())).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["light"], serde_json::json!("landing"));
        assert_eq!(resp["state"], serde_json::json!("ON"));

        let msg = cmd_rx.try_recv().expect("toggle should publish a command");
        assert_eq!(msg.topic, "landing/set");
        assert_eq!(msg.payload, serde_json::json!({"state": "ON"}));
    }

    #[tokio::test]
    async fn unknown_light_commands_fail_without_publishing() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();

        let Json(on_resp) = api_light_on(State(state.clone()), Path("kitchen".to_string())).await;
        assert_eq!(
            on_resp,
            serde_json::json!({"ok": false, "error": "unknown light"})
        );

        let Json(off_resp) = api_light_off(State(state.clone()), Path("kitchen".to_string())).await;
        assert_eq!(
            off_resp,
            serde_json::json!({"ok": false, "error": "unknown light"})
        );

        let Json(toggle_resp) =
            api_light_toggle(State(state.clone()), Path("kitchen".to_string())).await;
        assert_eq!(
            toggle_resp,
            serde_json::json!({"ok": false, "error": "unknown light"})
        );

        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn light_on_and_off_publish_requested_state_for_known_lights() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();

        let Json(on_resp) = api_light_on(State(state.clone()), Path("hall".to_string())).await;
        assert_eq!(
            on_resp,
            serde_json::json!({"ok": true, "light": "hall", "state": "ON"})
        );
        let on_msg = cmd_rx
            .try_recv()
            .expect("light on should publish a command");
        assert_eq!(on_msg.topic, "hall/set");
        assert_eq!(on_msg.payload, serde_json::json!({"state": "ON"}));

        let Json(off_resp) =
            api_light_off(State(state.clone()), Path("top_landing".to_string())).await;
        assert_eq!(
            off_resp,
            serde_json::json!({"ok": true, "light": "top_landing", "state": "OFF"})
        );
        let off_msg = cmd_rx
            .try_recv()
            .expect("light off should publish a command");
        assert_eq!(off_msg.topic, "top_landing/set");
        assert_eq!(off_msg.payload, serde_json::json!({"state": "OFF"}));

        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn lights_state_reports_missing_cache_entries_as_off() {
        let state = test_app_state(dead_test_pg());
        {
            let mut zs = state.z2m_state.lock().await;
            zs.insert("hall".to_string(), serde_json::json!({"state": "ON"}));
        }

        let Json(resp) = api_lights_state(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["lights"]["hall"]["on"], serde_json::json!(true));
        assert_eq!(resp["lights"]["landing"]["on"], serde_json::json!(false));
        assert_eq!(
            resp["lights"]["top_landing"]["on"],
            serde_json::json!(false)
        );
    }

    #[tokio::test]
    async fn lights_state_treats_malformed_cached_state_as_off() {
        let state = test_app_state(dead_test_pg());
        {
            let mut zs = state.z2m_state.lock().await;
            zs.insert("hall".to_string(), serde_json::json!({"state": true}));
            zs.insert(
                "landing".to_string(),
                serde_json::json!({"brightness": 128}),
            );
        }

        let Json(resp) = api_lights_state(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["lights"]["hall"]["on"], serde_json::json!(false));
        assert_eq!(resp["lights"]["landing"]["on"], serde_json::json!(false));
        assert_eq!(
            resp["lights"]["top_landing"]["on"],
            serde_json::json!(false)
        );
    }

    #[tokio::test]
    async fn hot_water_endpoint_returns_the_current_dhw_snapshot() {
        let state = test_app_state(dead_test_pg());
        {
            let mut dhw = state.dhw_state.lock().await;
            let at = "2026-04-23T08:30:00Z".parse().unwrap();
            dhw.set_point(sample(at, 1000., 48.), 91.5);
            dhw.test_temperatures(43.5, 47.25);
            dhw.test_phase(DhwChargeState::Partial, false);
        }

        let Json(resp) = hot_water_snapshot(state, "2026-04-23T08:30:00Z".parse().unwrap()).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["remaining_litres"], serde_json::json!(91.5));
        assert_eq!(resp["full_litres"], serde_json::json!(177.0));
        assert_eq!(resp["effective_t1"], serde_json::json!(47.25));
        assert_eq!(resp["charge_state"], serde_json::json!("partial"));
        assert_eq!(resp["crossover_achieved"], serde_json::json!(false));
        assert_eq!(resp["t1"], serde_json::json!(48.0));
        assert_eq!(resp["hwc_storage"], serde_json::json!(43.5));
        assert_eq!(resp["multical_stale"], serde_json::json!(false));
        assert_eq!(
            resp["timestamp"],
            serde_json::json!("2026-04-23T08:30:00+00:00")
        );
    }

    #[tokio::test]
    async fn hot_water_endpoint_marks_multical_values_unknown_when_telemetry_is_stale() {
        let state = test_app_state(dead_test_pg());
        {
            let mut dhw = state.dhw_state.lock().await;
            let at = "2026-04-16T10:08:50Z".parse().unwrap();
            dhw.set_point(sample(at, 1000., 48.), 91.5);
            dhw.test_temperatures(25.5, 47.25);
            dhw.test_phase(DhwChargeState::Partial, true);
        }

        let Json(resp) = hot_water_snapshot(state, "2026-04-23T08:30:00Z".parse().unwrap()).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["remaining_litres"], serde_json::Value::Null);
        assert_eq!(resp["effective_t1"], serde_json::Value::Null);
        assert_eq!(resp["t1"], serde_json::Value::Null);
        assert_eq!(resp["crossover_achieved"], serde_json::Value::Null);
        assert_eq!(resp["charge_state"], serde_json::json!("unknown"));
        assert_eq!(resp["hwc_storage"], serde_json::json!(25.5));
        assert_eq!(resp["multical_stale"], serde_json::json!(true));
        assert_eq!(
            resp["timestamp"],
            serde_json::json!("2026-04-16T10:08:50+00:00")
        );
    }

    #[tokio::test]
    async fn unknown_shows_dated_phone_history_but_never_as_live_litres() {
        let state = test_app_state(dead_test_pg());
        let now = Utc::now();
        {
            let mut s = state.dhw_state.lock().await;
            s.set_point(sample(now, 1000., 46.), 210.);
            remember_phone_estimate(&mut s, now);
            s.lose_heat_after_point(sample(now + chrono::TimeDelta::seconds(10), 1010., 46.));
        }
        let Json(view) = api_hot_water(State(state.clone())).await;
        assert!(view["remaining_litres"].is_null());
        assert_eq!(view["last_known_estimate"]["litres"], 210.);
        assert_eq!(view["last_known_estimate"]["sample_at"], now.to_rfc3339());
        let earlier = now - chrono::TimeDelta::minutes(31);
        {
            let mut s = state.dhw_state.lock().await;
            *s = DhwState::new(177.);
            s.set_point(sample(earlier, 1000., 46.), 210.);
            remember_phone_estimate(&mut s, earlier);
            break_dhw_continuity(&mut s);
        }
        let Json(view) = api_hot_water(State(state)).await;
        assert_eq!(
            view["last_known_estimate"]["sample_at"],
            earlier.to_rfc3339()
        );
        assert_eq!(view["last_known_estimate"]["litres"], 210.);
        assert!(view["remaining_litres"].is_null());
    }

    #[tokio::test]
    async fn fresh_phone_after_restart_sees_dated_checkpoint_not_live_litres() {
        let at = "2026-11-29T16:13:28Z";
        let state = test_app_state(Arc::new(FakePg::default().with_query_result(
            PHONE_CHECKPOINT_QUERY,
            210.,
            at,
        )));
        *state.dhw_state.lock().await = DhwState::new(177.);
        let Json(view) = api_hot_water(State(state)).await;
        assert!(view["remaining_litres"].is_null());
        assert!(view["last_known_estimate"].is_null());
        assert_eq!(
            view["last_recorded_estimate"],
            serde_json::json!({"litres":210., "recorded_at":at})
        );
    }

    #[tokio::test]
    async fn dhw_boost_returns_ok_true_only_for_done() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(HashMap::from([(
            "write -c 700 HwcSFMode load".to_string(),
            "done".to_string(),
        )]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;
        let state = AppState {
            ebusd_addr,
            ..test_app_state(dead_test_pg())
        };

        let Json(resp) = api_dhw_boost(State(state)).await;

        assert_eq!(resp, serde_json::json!({"ok": true}));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["write -c 700 HwcSFMode load".to_string()]
        );

        ebusd.await.unwrap();
    }

    #[tokio::test]
    async fn dhw_boost_unexpected_replies_include_ok_false_and_reply_text() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(HashMap::from([(
            "write -c 700 HwcSFMode load".to_string(),
            "busy".to_string(),
        )]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;
        let state = AppState {
            ebusd_addr,
            ..test_app_state(dead_test_pg())
        };

        let Json(resp) = api_dhw_boost(State(state)).await;

        assert_eq!(resp, serde_json::json!({"ok": false, "error": "busy"}));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["write -c 700 HwcSFMode load".to_string()]
        );

        ebusd.await.unwrap();
    }

    #[tokio::test]
    async fn dhw_boost_transport_failures_include_ok_false_and_error_text() {
        let socket = refusing_socket();
        let state = AppState {
            ebusd_addr: socket.local_addr().unwrap().to_string(),
            ..test_app_state(dead_test_pg())
        };

        let Json(resp) = api_dhw_boost(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(resp["error"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn tank_temperature_http_reads_each_probe_without_ebus() {
        let ebus = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let top_at = "2026-11-30T09:11:40Z";
        let bottom_at = "2026-11-30T09:11:36Z";
        let state = AppState {
            ebusd_addr: ebus.local_addr().unwrap().to_string(),
            ..test_app_state(Arc::new(
                FakePg::default()
                    .with_query_result(TANK_TOP_QUERY, 45.34, top_at)
                    .with_query_result(TANK_BOTTOM_QUERY, 34.5, bottom_at),
            ))
        };
        let app = Router::new()
            .route("/api/dhw/tank/{probe}", get(api_dhw_tank_temperature))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        for (probe, celsius, sample_at) in [("top", 45.34, top_at), ("bottom", 34.5, bottom_at)] {
            let reply = client
                .get(format!("http://{addr}/api/dhw/tank/{probe}"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(
                reply.json::<serde_json::Value>().await.unwrap(),
                serde_json::json!({"celsius": celsius, "sample_at": sample_at})
            );
        }
        assert_eq!(
            client
                .get(format!("http://{addr}/api/dhw/tank/flow"))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), ebus.accept())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn dhw_circuit_reads_only_charge_mode_and_circuit_status() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let replies = Arc::new(HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "auto"),
            (
                "read -f -c hmu Status01".to_string(),
                "52.0;43.5;10.0;60.0;48.2;hwc",
            ),
        ]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(replies, commands.clone()).await;
        let state = AppState {
            ebusd_addr,
            ..test_app_state(dead_test_pg())
        };
        let Json(status) = api_dhw_circuit(State(state)).await;
        assert!(status.charging && status.dhw_circuit_active);
        assert_eq!(status.flow_temp, WaterTemp::new(52.0));
        assert_eq!(status.return_temp, WaterTemp::new(43.5));
        assert_eq!(
            commands.lock().unwrap().as_slice(),
            &["read -f -c 700 HwcSFMode", "read -f -c hmu Status01"]
        );
        ebusd.await.unwrap();
    }

    #[tokio::test]
    async fn dhw_status_combines_ebusd_and_db_readings_into_one_snapshot() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "load".to_string()),
            (
                "read -f -c hmu Status01".to_string(),
                "55.0;38.5;10.0;60.0;48.2;hwc".to_string(),
            ),
            (
                "read -f -c 700 HwcTempDesired".to_string(),
                "52.0".to_string(),
            ),
            (
                "read -f -c 700 HwcStorageTemp".to_string(),
                "47.25".to_string(),
            ),
        ]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;
        let pg = Arc::new(FakePg::default().with_query_result(
            CURRENT_T1_QUERY,
            12.75,
            "2026-04-11T11:15:00Z",
        ));
        let state = AppState {
            ebusd_addr,
            ..test_app_state(pg)
        };

        let Json(resp) =
            dhw_status_snapshot(state, Some("2026-04-11T11:15:10Z".parse().unwrap())).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["charging"], serde_json::json!(true));
        assert_eq!(resp["sfmode"], serde_json::json!("load"));
        assert_eq!(resp["t1_hot"], serde_json::json!(12.75));
        assert_eq!(resp["cylinder_temp"], serde_json::json!(47.25));
        assert_eq!(resp["flow_temp"], serde_json::json!(55.0));
        assert_eq!(resp["dhw_circuit_active"], true);
        assert_eq!(resp["return_temp"], serde_json::json!(38.5));
        assert_eq!(resp["target_temp"], serde_json::json!(52.0));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &[
                "read -f -c 700 HwcSFMode".to_string(),
                "read -f -c hmu Status01".to_string(),
                "read -f -c 700 HwcTempDesired".to_string(),
                "read -f -c 700 HwcStorageTemp".to_string(),
            ]
        );

        ebusd.await.unwrap();
    }

    #[tokio::test]
    async fn dhw_status_falls_back_to_safe_defaults_when_upstream_reads_fail() {
        let socket = refusing_socket();
        let state = AppState {
            ebusd_addr: socket.local_addr().unwrap().to_string(),
            ..test_app_state(dead_test_pg())
        };

        let Json(resp) = api_dhw_status(State(state)).await;

        assert_eq!(
            resp,
            serde_json::json!({
                "ok": true,
                "charging": false,
                "sfmode": "",
                "t1_hot": null,
                "cylinder_temp": null,
                "dhw_circuit_active": false,
                "flow_temp": null,
                "return_temp": null,
                "target_temp": 0.0,
            })
        );
    }

    #[tokio::test]
    async fn dhw_status_malformed_numeric_replies_default_only_the_affected_fields() {
        let commands = Arc::new(StdMutex::new(Vec::new()));
        let responses = Arc::new(HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "auto".to_string()),
            (
                "read -f -c hmu Status01".to_string(),
                "55.0;38.5;10.0;60.0;48.2;off".to_string(),
            ),
            (
                "read -f -c 700 HwcTempDesired".to_string(),
                "not-a-number".to_string(),
            ),
            (
                "read -f -c 700 HwcStorageTemp".to_string(),
                "bad-temp".to_string(),
            ),
        ]));
        let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands.clone()).await;
        let pg = Arc::new(FakePg::default().with_query_result(
            CURRENT_T1_QUERY,
            12.75,
            "2026-04-11T11:15:00Z",
        ));
        let state = AppState {
            ebusd_addr,
            ..test_app_state(pg)
        };

        let Json(resp) =
            dhw_status_snapshot(state, Some("2026-04-11T11:15:10Z".parse().unwrap())).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["charging"], serde_json::json!(false));
        assert_eq!(resp["sfmode"], serde_json::json!("auto"));
        assert_eq!(resp["t1_hot"], serde_json::json!(12.75));
        assert_eq!(resp["flow_temp"], serde_json::json!(55.0));
        assert_eq!(resp["dhw_circuit_active"], false);
        assert_eq!(resp["return_temp"], serde_json::json!(38.5));
        assert_eq!(resp["target_temp"], serde_json::json!(0.0));
        assert!(resp["cylinder_temp"].is_null());
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &[
                "read -f -c 700 HwcSFMode".to_string(),
                "read -f -c hmu Status01".to_string(),
                "read -f -c 700 HwcTempDesired".to_string(),
                "read -f -c 700 HwcStorageTemp".to_string(),
            ]
        );

        ebusd.await.unwrap();
    }

    #[tokio::test]
    async fn dhw_status_rejects_stale_or_future_outlet_and_corrupt_target() {
        let now: DateTime<Utc> = "2026-12-23T12:00:00Z".parse().unwrap();
        for (ts, expected_t1) in [
            ("2026-12-23T11:59:35Z", Some(45.2)),
            ("2026-12-23T11:59:34Z", None),
            ("2026-12-23T11:00:00Z", None),
            ("2026-12-23T12:00:05Z", None),
            ("not-a-timestamp", None),
        ] {
            let pg = Arc::new(FakePg::default().with_query_result(CURRENT_T1_QUERY, 45.2, ts));
            let socket = refusing_socket();
            let state = AppState {
                ebusd_addr: socket.local_addr().unwrap().to_string(),
                ..test_app_state(pg)
            };
            let Json(resp) = dhw_status_snapshot(state, Some(now)).await;
            assert_eq!(
                resp["t1_hot"].as_f64(),
                expected_t1,
                "unexpected t1_hot for {ts}: {resp}"
            );
        }

        for target in ["NaN", "inf", "5.55452e-39", "-2039.94", "131077"] {
            let commands = Arc::new(StdMutex::new(Vec::new()));
            let responses = Arc::new(HashMap::from([
                ("read -f -c 700 HwcSFMode".to_string(), "auto".to_string()),
                (
                    "read -f -c hmu Status01".to_string(),
                    "55.0;38.5;2.15352e-41;60.0;48.2;hwc".to_string(),
                ),
                (
                    "read -f -c 700 HwcTempDesired".to_string(),
                    target.to_string(),
                ),
                (
                    "read -f -c 700 HwcStorageTemp".to_string(),
                    "44.5".to_string(),
                ),
            ]));
            let (ebusd_addr, ebusd) = spawn_ebusd_test_server(responses, commands).await;
            let state = AppState {
                ebusd_addr,
                ..test_app_state(dead_test_pg())
            };
            let Json(resp) = dhw_status_snapshot(state, Some(now)).await;
            ebusd.await.unwrap();
            assert_eq!(resp["target_temp"], serde_json::json!(0.0), "{target}");
            assert_eq!(resp["dhw_circuit_active"], serde_json::json!(false));
            assert_eq!(resp["charging"], serde_json::json!(false));
            assert!(resp["flow_temp"].is_null());
            assert!(resp["return_temp"].is_null());
            assert_eq!(resp["cylinder_temp"], serde_json::json!(44.5));
        }
    }
}
