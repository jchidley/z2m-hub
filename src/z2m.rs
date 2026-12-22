use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::lighting::{AutomationState, Power, MOTION_LIGHTS};

pub(crate) const Z2M_WS_URL: &str = "ws://emonpi:8080/api";
pub(crate) const LIGHTS: &[&str] = &[MOTION_LIGHTS[0], MOTION_LIGHTS[1], "top_landing"];
const Z2M_IDLE: Duration = Duration::from_secs(300);
const Z2M_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Z2mMessage {
    pub topic: String,
    pub payload: serde_json::Value,
}

pub(crate) fn send_light(cmd_tx: &broadcast::Sender<Z2mMessage>, name: &str, power: Power) -> bool {
    cmd_tx
        .send(Z2mMessage {
            topic: format!("{name}/set"),
            payload: serde_json::json!({"state": power.name()}),
        })
        .is_ok()
}

pub(crate) async fn timer_loop(
    state: Arc<Mutex<AutomationState>>,
    cmd_tx: broadcast::Sender<Z2mMessage>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        interval.tick().await;
        state
            .lock()
            .await
            .tick(Instant::now(), &mut |light, power| {
                send_light(&cmd_tx, light, power)
            });
    }
}

pub(crate) async fn z2m_connection_loop(
    url: &str,
    state: Arc<Mutex<AutomationState>>,
    cmd_tx: broadcast::Sender<Z2mMessage>,
    z2m_state: Arc<Mutex<HashMap<String, serde_json::Value>>>,
) {
    loop {
        info!("Connecting to Z2M at {url}");
        match tokio::time::timeout(Z2M_REPLY_TIMEOUT, tokio_tungstenite::connect_async(url)).await {
            Ok(Ok((mut ws, _))) => {
                use tokio_tungstenite::tungstenite::Message;
                info!("Connected to Z2M");
                let mut commands = {
                    let mut automation = state.lock().await;
                    automation.begin_connection();
                    cmd_tx.subscribe()
                };
                let mut deadline = Instant::now() + Z2M_IDLE;
                let mut probing = false;
                loop {
                    let outgoing = tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => {
                            if probing {
                                warn!("No fresh Z2M event after health check; dropping stale session");
                                break;
                            }
                            info!("Z2M stream quiet; requesting bridge health check");
                            probing = true;
                            deadline = Instant::now() + Z2M_REPLY_TIMEOUT;
                            Z2mMessage {
                                topic: "bridge/request/health_check".into(),
                                payload: serde_json::json!({}),
                            }
                        }
                        frame = ws.next() => {
                            match frame {
                                Some(Ok(Message::Text(text))) => {
                                    if handle_z2m_message(&text, &state, &cmd_tx, &z2m_state).await {
                                        if probing {
                                            info!("Fresh event received after Z2M health check");
                                        }
                                        probing = false;
                                        deadline = Instant::now() + Z2M_IDLE;
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None => break,
                                Some(Err(e)) => { warn!("WS read error: {e}"); break; }
                                _ => {}
                            }
                            continue;
                        }
                        cmd = commands.recv() => match cmd {
                            Ok(msg) => msg,
                            Err(broadcast::error::RecvError::Lagged(n)) => {
                                warn!("Missed {n} Z2M commands");
                                continue;
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        },
                    };
                    let text = serde_json::to_string(&outgoing).unwrap();
                    info!("Sending to Z2M: {text}");
                    match tokio::time::timeout(
                        Z2M_REPLY_TIMEOUT,
                        ws.send(Message::Text(text.into())),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            warn!("WS write error: {e}");
                            break;
                        }
                        Err(_) => {
                            warn!("WS write timed out");
                            break;
                        }
                    }
                }
            }
            Ok(Err(e)) => error!("Failed to connect to Z2M: {e}"),
            Err(_) => warn!("Z2M connection timed out"),
        }

        warn!("Reconnecting in {RECONNECT_DELAY:?}...");
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

async fn handle_z2m_message(
    text: &str,
    state: &Arc<Mutex<AutomationState>>,
    cmd_tx: &broadcast::Sender<Z2mMessage>,
    z2m_state: &Arc<Mutex<HashMap<String, serde_json::Value>>>,
) -> bool {
    let msg: Z2mMessage = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            warn!("Failed to parse Z2M message: {e}");
            return false;
        }
    };

    match msg.topic.as_str() {
        "bridge/state" => info!("Z2M bridge state: {}", msg.payload),
        "bridge/info" => {
            if let Some(version) = msg.payload.get("version") {
                info!("Z2M version: {version}");
            }
        }
        topic if !topic.is_empty() && !topic.contains('/') => {
            let mut automation = state.lock().await;
            let mut emit = |light: &str, power| send_light(cmd_tx, light, power);
            let now = Instant::now();
            let mut payload = msg.payload;
            let power = Power::from_payload(&payload);
            if let (Some(i), Some(power)) = (
                MOTION_LIGHTS.iter().position(|&light| light == topic),
                power,
            ) {
                if !automation.relay_report(i, power, now, &mut emit) {
                    return true;
                }
            }
            automation.motion_report(topic, &payload, now, &mut emit);

            let mut zs = z2m_state.lock().await;
            if LIGHTS.contains(&topic) && power.is_none() {
                if let Some(prior) = zs.get(topic).and_then(Power::from_payload) {
                    if let Some(fields) = payload.as_object_mut() {
                        fields.insert("state".into(), prior.name().into());
                    } else {
                        return true;
                    }
                }
            }
            zs.insert(msg.topic.clone(), payload);
        }
        _ => {}
    }
    (!msg.topic.is_empty() && !msg.topic.contains('/'))
        || matches!(
            msg.topic.as_str(),
            "bridge/state" | "bridge/info" | "bridge/health" | "bridge/response/health_check"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{
        api_light_on, api_light_toggle, api_lights_state, test_app_state, test_automation_state,
        AppState,
    };
    use crate::lighting::{OFF_DELAY, REPORT_GRACE};
    use crate::pg::tests::dead_test_pg;
    use axum::{extract::Path, extract::State, Json};

    #[tokio::test]
    async fn quiet_z2m_session_probes_and_reconnects_only_without_fresh_events() {
        use tokio::net::{TcpListener, TcpStream};
        use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

        async fn elapse(duration: Duration) {
            tokio::time::pause();
            tokio::time::advance(duration).await;
            tokio::task::yield_now().await;
            tokio::time::resume();
        }
        async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
            let (peer, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(peer).await.unwrap()
        }
        async fn read_topic(peer: &mut WebSocketStream<TcpStream>) -> String {
            let frame = peer.next().await.unwrap().unwrap().into_text().unwrap();
            serde_json::from_str::<Z2mMessage>(&frame).unwrap().topic
        }
        async fn sync_peer(peer: &mut WebSocketStream<TcpStream>) {
            peer.send(Message::Ping(vec![1].into())).await.unwrap();
            assert!(matches!(peer.next().await, Some(Ok(Message::Pong(_)))));
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api", listener.local_addr().unwrap());
        let (tx, _) = broadcast::channel(8);
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let controller = tokio::spawn(async move {
            z2m_connection_loop(&url, test_automation_state(), tx, cache).await;
        });

        let bound = Duration::from_secs(2);
        let mut peer = tokio::time::timeout(bound, accept(&listener))
            .await
            .unwrap();
        tokio::time::timeout(bound, sync_peer(&mut peer))
            .await
            .unwrap();
        elapse(Z2M_IDLE - Duration::from_secs(10)).await;
        peer.send(Message::text(
            r#"{"topic":"thermometer","payload":{"temperature":18}}"#,
        ))
        .await
        .unwrap();
        tokio::time::timeout(bound, sync_peer(&mut peer))
            .await
            .unwrap();
        elapse(Duration::from_secs(15)).await;
        tokio::time::timeout(bound, sync_peer(&mut peer))
            .await
            .unwrap();

        elapse(Z2M_IDLE).await;
        assert_eq!(
            tokio::time::timeout(bound, read_topic(&mut peer))
                .await
                .unwrap(),
            "bridge/request/health_check"
        );
        peer.send(Message::text(r#"{"topic":"bridge/response/health_check","payload":{"status":"ok","data":{"healthy":true}}}"#)).await.unwrap();
        tokio::time::timeout(bound, sync_peer(&mut peer))
            .await
            .unwrap();
        elapse(Z2M_REPLY_TIMEOUT + RECONNECT_DELAY).await;
        tokio::time::timeout(bound, sync_peer(&mut peer))
            .await
            .unwrap();

        elapse(Z2M_IDLE).await;
        assert_eq!(
            tokio::time::timeout(bound, read_topic(&mut peer))
                .await
                .unwrap(),
            "bridge/request/health_check"
        );
        peer.send(Message::text("malformed")).await.unwrap();
        peer.send(Message::text(
            r#"{"topic":"bridge/request/health_check","payload":{}}"#,
        ))
        .await
        .unwrap();
        tokio::time::timeout(bound, sync_peer(&mut peer))
            .await
            .unwrap();
        elapse(Z2M_REPLY_TIMEOUT).await;
        let closed = tokio::time::timeout(bound, peer.next()).await.unwrap();
        assert!(matches!(
            closed,
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));

        elapse(RECONNECT_DELAY).await;
        let mut fresh = tokio::time::timeout(bound, accept(&listener))
            .await
            .unwrap();
        fresh
            .send(Message::text(
                r#"{"topic":"hall_motion","payload":{"illuminance":10,"occupancy":true}}"#,
            ))
            .await
            .unwrap();
        for light in MOTION_LIGHTS {
            assert_eq!(
                tokio::time::timeout(bound, read_topic(&mut fresh))
                    .await
                    .unwrap(),
                format!("{light}/set")
            );
        }
        controller.abort();
    }

    #[tokio::test]
    async fn slashless_non_bridge_topics_are_cached_for_dashboard_decisions() {
        let state = test_automation_state();
        let (cmd_tx, _cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"top_landing","payload":{"state":"ON","brightness":180}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("top_landing"),
            Some(&serde_json::json!({"state": "ON", "brightness": 180}))
        );
    }

    #[tokio::test]
    async fn bridge_and_nested_topics_are_not_cached_as_device_state() {
        let state = test_automation_state();
        let (cmd_tx, _cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"bridge/state","payload":{"state":"online"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;
        handle_z2m_message(
            r#"{"topic":"hall/set","payload":{"state":"ON"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        let zs = z2m_state.lock().await;
        assert!(zs.get("bridge/state").is_none());
        assert!(zs.get("hall/set").is_none());
        assert!(zs.is_empty());
    }

    #[tokio::test]
    async fn slashless_non_bridge_topics_overwrite_older_cached_state() {
        let state = test_automation_state();
        let (cmd_tx, _cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"top_landing","payload":{"state":"OFF","brightness":20}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;
        handle_z2m_message(
            r#"{"topic":"top_landing","payload":{"state":"ON","brightness":180}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("top_landing"),
            Some(&serde_json::json!({"state": "ON", "brightness": 180}))
        );
    }

    #[tokio::test]
    async fn malformed_zigbee_json_leaves_cached_state_unchanged() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(HashMap::from([(
            "top_landing".to_string(),
            serde_json::json!({"state": "ON", "brightness": 180}),
        )])));

        handle_z2m_message("not-json", &state, &cmd_tx, &z2m_state).await;

        assert!(cmd_rx.try_recv().is_err());
        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("top_landing"),
            Some(&serde_json::json!({"state": "ON", "brightness": 180}))
        );
    }

    struct LightingFixture {
        app: AppState,
        rx: broadcast::Receiver<Z2mMessage>,
    }

    impl LightingFixture {
        fn new() -> Self {
            let app = test_app_state(dead_test_pg());
            let rx = app.cmd_tx.subscribe();
            Self { app, rx }
        }

        async fn report(&self, topic: &str, payload: serde_json::Value) {
            let report = serde_json::json!({"topic": topic, "payload": payload});
            assert!(
                handle_z2m_message(
                    &report.to_string(),
                    &self.app.automation,
                    &self.app.cmd_tx,
                    &self.app.z2m_state,
                )
                .await
            );
        }

        async fn relay(&self, light: &str, power: &str) {
            self.report(light, serde_json::json!({"state": power}))
                .await;
        }

        async fn motion(&self, sensor: &str, lux: f64) {
            self.report(
                sensor,
                serde_json::json!({"occupancy": true, "illuminance": lux}),
            )
            .await;
        }

        async fn motion_pair(&mut self) {
            self.relay("landing", "OFF").await;
            self.relay("hall", "OFF").await;
            self.motion("hall_motion", 10.0).await;
            self.expect(&[("landing", "ON"), ("hall", "ON")]);
            self.relay("landing", "ON").await;
            self.relay("hall", "ON").await;
        }

        async fn tick(&self) {
            self.app
                .automation
                .lock()
                .await
                .tick(Instant::now(), &mut |name, power| {
                    send_light(&self.app.cmd_tx, name, power)
                });
        }

        fn expect(&mut self, commands: &[(&str, &str)]) {
            for &(light, power) in commands {
                let command = self.rx.try_recv().expect("missing lighting command");
                assert_eq!(command.topic, format!("{light}/set"));
                assert_eq!(command.payload, serde_json::json!({"state": power}));
            }
            assert!(matches!(
                self.rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn either_dark_sensor_turns_on_both_lights_including_at_threshold() {
        for sensor in ["hall_motion", "landing_motion"] {
            let mut fixtures = LightingFixture::new();
            fixtures.motion(sensor, 35.0).await;
            fixtures.expect(&[("landing", "ON"), ("hall", "ON")]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_motion_needs_boolean_occupancy_and_a_dark_reading_from_that_sensor() {
        let mut f = LightingFixture::new();
        f.report("hall_motion", serde_json::json!({"occupancy": true}))
            .await;
        f.motion("hall_motion", 35.1).await;
        f.motion("landing_motion", -1.0).await;
        f.report(
            "hall_motion",
            serde_json::json!({"occupancy": false, "illuminance": 6.0}),
        )
        .await;
        f.report(
            "hall_motion",
            serde_json::json!({"occupancy": "true", "illuminance": 7.0}),
        )
        .await;
        f.report("hall_motion", serde_json::json!({"illuminance": 8.0}))
            .await;
        f.report("landing_motion", serde_json::json!({"occupancy": true}))
            .await;
        f.expect(&[]);
        f.report("hall_motion", serde_json::json!({"occupancy": true}))
            .await;
        f.expect(&[("landing", "ON"), ("hall", "ON")]);
        assert_eq!(
            f.app.z2m_state.lock().await.get("hall_motion"),
            Some(&serde_json::json!({"occupancy": true}))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn previously_skipped_34_lux_motion_starts_both_lights() {
        let mut f = LightingFixture::new();
        f.relay("landing", "OFF").await;
        f.relay("hall", "OFF").await;
        f.motion("hall_motion", 34.0).await;
        f.expect(&[("landing", "ON"), ("hall", "ON")]);
    }

    #[tokio::test(start_paused = true)]
    async fn motion_from_the_other_sensor_extends_the_shared_timeout_without_flicker() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        tokio::time::advance(OFF_DELAY - Duration::from_secs(1)).await;
        f.motion("landing_motion", 100.0).await;
        f.expect(&[]);
        tokio::time::advance(Duration::from_secs(1)).await;
        f.tick().await;
        f.expect(&[]);
        tokio::time::advance(OFF_DELAY - Duration::from_secs(1)).await;
        f.tick().await;
        f.expect(&[("landing", "OFF"), ("hall", "OFF")]);
        f.tick().await;
        f.expect(&[]);
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_dark_motion_can_start_the_pair_with_one_lamp_already_on_at_boot() {
        let mut f = LightingFixture::new();
        f.relay("hall", "ON").await;
        f.relay("landing", "OFF").await;
        f.motion("landing_motion", 45.0).await;
        f.expect(&[]);
        f.motion("landing_motion", 34.0).await;
        f.expect(&[("landing", "ON"), ("hall", "ON")]);
    }

    #[tokio::test(start_paused = true)]
    async fn manual_lamp_light_does_not_replace_the_dark_ambient_sample() {
        let mut f = LightingFixture::new();
        f.relay("hall", "OFF").await;
        f.report("hall_motion", serde_json::json!({"illuminance": 6.0}))
            .await;
        f.relay("hall", "ON").await;
        f.motion("hall_motion", 100.0).await;
        f.expect(&[("landing", "ON")]);
    }

    #[tokio::test(start_paused = true)]
    async fn wall_off_does_not_strand_the_other_light_or_restart_without_motion() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        f.relay("hall", "OFF").await;
        f.expect(&[]);
        tokio::time::advance(OFF_DELAY - Duration::from_secs(30)).await;
        f.tick().await;
        f.expect(&[("landing", "OFF")]);
        f.relay("landing", "OFF").await;
        tokio::time::advance(Duration::from_secs(30)).await;
        f.tick().await;
        f.expect(&[]);
        f.motion("landing_motion", 10.0).await;
        f.expect(&[("landing", "ON"), ("hall", "ON")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_manual_off_rejoins_only_if_the_shared_motion_window_is_still_active() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        f.relay("hall", "OFF").await;
        tokio::time::advance(OFF_DELAY - Duration::from_secs(31)).await;
        f.relay("hall", "OFF").await;
        f.motion("landing_motion", 100.0).await;
        f.expect(&[]);
        tokio::time::advance(Duration::from_secs(30)).await;
        f.tick().await;
        f.expect(&[]);
        tokio::time::advance(Duration::from_secs(1)).await;
        f.tick().await;
        f.expect(&[("hall", "ON")]);
        f.relay("hall", "ON").await;
        tokio::time::advance(OFF_DELAY - Duration::from_secs(31)).await;
        f.tick().await;
        f.expect(&[("landing", "OFF"), ("hall", "OFF")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_on_times_out_and_duplicate_reports_do_not_extend_it() {
        let mut f = LightingFixture::new();
        f.relay("landing", "OFF").await;
        f.relay("landing", "ON").await;
        f.expect(&[]);
        tokio::time::advance(OFF_DELAY - Duration::from_secs(1)).await;
        f.relay("landing", "ON").await;
        f.tick().await;
        f.expect(&[]);
        tokio::time::advance(Duration::from_secs(1)).await;
        f.tick().await;
        f.expect(&[("landing", "OFF")]);
        f.relay("landing", "OFF").await;
        f.motion("hall_motion", 10.0).await;
        f.expect(&[("landing", "ON"), ("hall", "ON")]);
    }

    #[tokio::test(start_paused = true)]
    async fn dashboard_on_gets_its_own_timeout_even_if_automation_already_turned_it_on() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        let Json(result) = api_light_on(State(f.app.clone()), Path("hall".into())).await;
        assert_eq!(result["state"], "ON");
        f.expect(&[("hall", "ON")]);
        f.relay("hall", "ON").await;
        tokio::time::advance(OFF_DELAY - Duration::from_secs(60)).await;
        f.tick().await;
        f.expect(&[("landing", "OFF")]);
        tokio::time::advance(Duration::from_secs(60)).await;
        f.tick().await;
        f.expect(&[("hall", "OFF")]);
    }

    #[tokio::test(start_paused = true)]
    async fn dashboard_off_takes_precedence_during_the_automatic_on_guard() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        let Json(result) = api_light_toggle(State(f.app.clone()), Path("hall".into())).await;
        assert_eq!(result["state"], "OFF");
        f.expect(&[("hall", "OFF")]);
        f.relay("hall", "OFF").await;
        f.relay("hall", "ON").await;
        f.motion("landing_motion", 100.0).await;
        f.expect(&[]);
        let Json(result) = api_lights_state(State(f.app.clone())).await;
        assert_eq!(result["lights"]["hall"]["on"], false);
        assert_eq!(result["lights"]["landing"]["on"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn early_off_is_retried_once_and_does_not_replace_a_confirmed_on() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        f.relay("landing", "OFF").await;
        f.relay("landing", "OFF").await;
        f.expect(&[("landing", "ON")]);
        let Json(result) = api_lights_state(State(f.app.clone())).await;
        assert_eq!(result["lights"]["landing"]["on"], true);
        tokio::time::advance(REPORT_GRACE).await;
        f.relay("landing", "OFF").await;
        f.expect(&[]);
        tokio::time::advance(OFF_DELAY - REPORT_GRACE).await;
        f.tick().await;
        f.expect(&[("hall", "OFF")]);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_snapshots_do_not_invent_manual_actions_and_motion_repairs_a_missed_on() {
        let mut f = LightingFixture::new();
        f.motion_pair().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        f.app.automation.lock().await.begin_connection();
        f.relay("hall", "OFF").await;
        f.relay("landing", "ON").await;
        f.expect(&[]);
        f.motion("landing_motion", 100.0).await;
        f.expect(&[("hall", "ON")]);
        f.relay("hall", "ON").await;
        tokio::time::advance(OFF_DELAY).await;
        f.tick().await;
        f.expect(&[("landing", "OFF"), ("hall", "OFF")]);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_and_partial_light_reports_do_not_create_manual_actions_or_lose_state() {
        let mut f = LightingFixture::new();
        f.relay("hall", "ON").await;
        f.report(
            "hall",
            serde_json::json!({"state": "unknown", "linkquality": 100}),
        )
        .await;
        f.relay("top_landing", "ON").await;
        f.relay("top_landing", "OFF").await;
        tokio::time::advance(OFF_DELAY).await;
        f.tick().await;
        f.expect(&[]);
        let Json(result) = api_lights_state(State(f.app.clone())).await;
        assert_eq!(result["lights"]["hall"]["on"], true);
        assert_eq!(result["lights"]["top_landing"]["on"], false);
    }

    #[tokio::test(start_paused = true)]
    async fn actual_timer_loop_sends_both_offs_once_at_the_exact_deadline() {
        let mut f = LightingFixture::new();
        let timer = tokio::spawn(timer_loop(f.app.automation.clone(), f.app.cmd_tx.clone()));
        tokio::task::yield_now().await;
        f.expect(&[]);
        f.motion_pair().await;
        tokio::time::advance(OFF_DELAY).await;
        tokio::task::yield_now().await;
        f.expect(&[("landing", "OFF"), ("hall", "OFF")]);
        f.relay("landing", "OFF").await;
        f.relay("hall", "OFF").await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        f.expect(&[]);
        f.motion("hall_motion", 10.0).await;
        f.expect(&[("landing", "ON"), ("hall", "ON")]);
        timer.abort();
    }
}
