use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use axum::Json;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex};
use tokio::time::Instant;
use tracing::{error, info, warn};

/// DHW configuration loaded from z2m-hub.toml
#[derive(Debug, Clone, Deserialize)]
struct DhwConfig {
    /// Usable litres from a full charge at 45°C
    full_litres: f64,
    /// T1 decay rate in standby (°C/h)
    t1_decay_rate: f64,
    /// Below this T1, capacity starts scaling down
    reduced_t1: f64,
    /// HwcStorage crash threshold during draw (°C drop)
    hwc_crash_threshold: f64,
    /// Volume above HwcStorage sensor (litres)
    vol_above_hwc: f64,
    /// Minimum draw flow rate (L/h)
    draw_flow_min: f64,
    /// Gap threshold for sharp thermocline (°C)
    gap_sharp: f64,
    /// Gap threshold for dissolved thermocline (°C)
    gap_dissolved: f64,
    /// Minimum sane full_litres from database autoload
    #[serde(default = "default_full_litres_min")]
    full_litres_min: f64,
    /// Maximum sane full_litres from database autoload
    #[serde(default = "default_full_litres_max")]
    full_litres_max: f64,
}

fn default_full_litres_min() -> f64 {
    160.0
}
fn default_full_litres_max() -> f64 {
    220.0
}

fn default_db_host() -> String {
    "10.0.1.230".to_string()
}
fn default_db_port() -> u16 {
    5432
}
fn default_db_dbname() -> String {
    "energy".to_string()
}
fn default_db_user() -> String {
    "energy".to_string()
}

/// PostgreSQL/TimescaleDB connection configuration
#[derive(Debug, Clone, Deserialize)]
struct DatabaseConfig {
    #[serde(default = "default_db_host")]
    host: String,
    #[serde(default = "default_db_port")]
    port: u16,
    #[serde(default = "default_db_dbname")]
    dbname: String,
    #[serde(default = "default_db_user")]
    user: String,
}

/// Name of the systemd credential containing the PostgreSQL password.
/// Provisioned via `systemd-creds encrypt` and loaded by `LoadCredentialEncrypted=`
/// in the systemd unit file.
const PG_CREDENTIAL_NAME: &str = "pgpassword";

#[async_trait]
trait PgAccess: Send + Sync {
    async fn query_f64(&self, query: &str) -> (f64, String);
    /// True if the row was saved. A failed write is retried on a usable tick.
    async fn write_dhw(&self, s: &DhwState) -> bool;
}

#[derive(Debug)]
struct ReconnectingPg {
    config: DatabaseConfig,
}

impl ReconnectingPg {
    fn new(config: DatabaseConfig) -> Self {
        Self { config }
    }

    async fn connect(&self) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
        let conn_str = self.config.to_connection_string();
        let (client, connection) =
            tokio_postgres::connect(&conn_str, tokio_postgres::NoTls).await?;
        let host = self.config.host.clone();
        let port = self.config.port;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                error!("PostgreSQL connection error at {host}:{port}: {e}");
            }
        });
        Ok(client)
    }
}

#[async_trait]
impl PgAccess for ReconnectingPg {
    async fn query_f64(&self, query: &str) -> (f64, String) {
        match self.connect().await {
            Ok(client) => query_pg_f64(&client, query, &[]).await,
            Err(e) => {
                error!(
                    "PostgreSQL connect error at {}:{}: {e}",
                    self.config.host, self.config.port
                );
                (0.0, String::new())
            }
        }
    }

    async fn write_dhw(&self, s: &DhwState) -> bool {
        match self.connect().await {
            Ok(client) => write_dhw_to_pg(&client, s).await,
            Err(e) => {
                error!(
                    "PostgreSQL connect error at {}:{}: {e}",
                    self.config.host, self.config.port
                );
                false
            }
        }
    }
}

impl DatabaseConfig {
    /// Resolve the password in priority order:
    /// 1. systemd credential ($CREDENTIALS_DIRECTORY/pgpassword) — encrypted at rest
    /// 2. PGPASSWORD env var — for dev and CI
    ///
    /// No plaintext password fields exist in the config struct — secrets must
    /// not live in TOML files that could be committed or left world-readable.
    fn resolve_password(&self) -> Option<String> {
        // 1. systemd credential (encrypted at rest via systemd-creds)
        if let Ok(creds_dir) = std::env::var("CREDENTIALS_DIRECTORY") {
            let path = format!("{creds_dir}/{PG_CREDENTIAL_NAME}");
            if let Ok(pw) = std::fs::read_to_string(&path) {
                let pw = pw.trim().to_string();
                if !pw.is_empty() {
                    return Some(pw);
                }
            }
        }
        // 2. PGPASSWORD env var
        std::env::var("PGPASSWORD").ok()
    }

    fn to_connection_string(&self) -> String {
        let mut s = format!(
            "host={} port={} dbname={} user={}",
            self.host, self.port, self.dbname, self.user
        );
        if let Some(pw) = self.resolve_password() {
            s.push_str(&format!(" password={pw}"));
        }
        s
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            host: default_db_host(),
            port: default_db_port(),
            dbname: default_db_dbname(),
            user: default_db_user(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct HubConfig {
    dhw: DhwConfig,
    #[serde(default)]
    database: DatabaseConfig,
}

impl HubConfig {
    fn parse(contents: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(contents)
    }

    fn load(path: &str) -> Self {
        match std::fs::read_to_string(path) {
            Ok(contents) => match Self::parse(&contents) {
                Ok(config) => {
                    info!("Loaded config from {path}");
                    config
                }
                Err(e) => {
                    error!("Failed to parse {path}: {e}, using defaults");
                    Self::default()
                }
            },
            Err(e) => {
                warn!("Config file {path} not found ({e}), using defaults");
                Self::default()
            }
        }
    }

    fn default() -> Self {
        Self {
            dhw: DhwConfig {
                full_litres: 220.0,
                t1_decay_rate: 0.25,
                reduced_t1: 42.0,
                hwc_crash_threshold: 5.0,
                vol_above_hwc: 148.0,
                draw_flow_min: 100.0,
                gap_sharp: 3.5,
                gap_dissolved: 1.5,
                full_litres_min: 160.0,
                full_litres_max: 220.0,
            },
            database: DatabaseConfig::default(),
        }
    }
}

const CONFIG_PATH: &str = "/etc/z2m-hub.toml";

/// Z2M WebSocket message format
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Z2mMessage {
    topic: String,
    payload: serde_json::Value,
}

/// Shared automation state
struct AutomationState {
    /// When the lights should turn off (None = not scheduled)
    lights_off_at: Option<Instant>,
    /// When manual override expires (None = automation active)
    suppressed_until: Option<Instant>,
    /// Last known illuminance per motion sensor
    illuminance: std::collections::HashMap<String, f64>,
    /// Per-light grace window after an automation ON where OFF reports are treated as stale/failed confirmations
    ignore_off_until: std::collections::HashMap<String, Instant>,
}

/// DHW charge/discharge state label
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DhwChargeState {
    /// Fully charged (crossover achieved, T1 ≥ 43°C)
    Full,
    /// Partially charged (no crossover or low T1)
    Partial,
    /// Standing idle, decaying
    Standby,
    /// Currently charging — below-T1 heating phase
    ChargingBelow,
    /// Currently charging — uniform heating phase (post-crossover)
    ChargingUniform,
}

impl std::fmt::Display for DhwChargeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "full"),
            Self::Partial => write!(f, "partial"),
            Self::Standby => write!(f, "standby"),
            Self::ChargingBelow => write!(f, "charging_below"),
            Self::ChargingUniform => write!(f, "charging_uniform"),
        }
    }
}

// Keep an observed end distinct from an active charge while waiting for usable inputs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ChargeObservation {
    /// First fresh volume since startup, even if storage is still missing.
    Startup(Option<f64>),
    Idle,
    Charging,
    /// First fresh volume at or after a confirmed end.
    EndPending(Option<f64>),
    UntrackedCharge,
}

/// DHW tracking state — physics-based model per dhw-cylinder-analysis.md
#[cfg_attr(test, derive(Clone))]
struct DhwState {
    /// Runtime full capacity (config value, possibly upgraded by database autoload)
    full_litres: f64,
    /// Current remaining usable litres
    remaining: f64,
    /// Volume register at last charge completion (for tracking usage)
    volume_at_reset: f64,
    /// Previous usable meter sample, not the baseline used to calculate litres.
    last_volume: f64,
    /// A deferred startup draw or failed event write still needs a checkpoint.
    pending_write: bool,
    /// Whether the Multical-backed inputs needed for litre reporting are stale
    multical_stale: bool,
    /// Latest observed Multical timestamp from the PostgreSQL polling helpers
    multical_timestamp: String,
    /// A fresh volume can anchor recovery even when T1 is unavailable.
    volume_available: bool,

    // ── Crossover tracking ──
    /// T1 when charge started (the threshold HwcStorage must reach)
    t1_at_charge_start: f64,
    /// Whether HwcStorage crossed T1_at_charge_start during this charge
    crossover_achieved: bool,

    // ── Post-charge state ──
    /// T1 at the moment charging ended
    t1_at_charge_end: f64,
    /// HwcStorageTemp at the moment charging ended
    hwc_at_charge_end: f64,
    /// When the last charge ended (for standby decay)
    charge_end_time: Option<std::time::Instant>,
    /// Temperature-decayed effective T1 (drops 0.25°C/h in standby)
    effective_t1: f64,

    // ── Draw tracking ──
    /// HwcStorageTemp at the start of the current draw sequence
    hwc_pre_draw: f64,
    /// Whether we've detected the HwcStorage crash (>5°C drop during draw)
    hwc_crash_detected: bool,
    /// T1 at the start of the current draw sequence
    t1_pre_draw: f64,
    /// Whether a draw is currently active
    drawing: bool,

    // ── Cached sensor readings ──
    current_t1: f64,
    current_hwc: f64,

    // ── Flags ──
    charge_observation: ChargeObservation,
    charge_status_unavailable: bool,
    storage_unavailable: bool,
    charge_state: DhwChargeState,
}

/// Shared app state for axum handlers
#[derive(Clone)]
struct AppState {
    http_client: reqwest::Client,
    pg: Arc<dyn PgAccess>,
    cmd_tx: broadcast::Sender<Z2mMessage>,
    z2m_state: Arc<Mutex<std::collections::HashMap<String, serde_json::Value>>>,
    dhw_state: Arc<Mutex<DhwState>>,
}

const Z2M_WS_URL: &str = "ws://emonpi:8080/api";
const LIGHTS: &[&str] = &["landing", "hall", "top_landing"];
const MOTION_LIGHTS: &[&str] = &["landing", "hall"];
const OFF_DELAY: Duration = Duration::from_secs(300);
const OFF_REPORT_GRACE: Duration = Duration::from_secs(2);
// Quiet devices need not publish: ask the bridge for an application event before reconnecting.
const Z2M_IDLE: Duration = Duration::from_secs(300);
const Z2M_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const HTTP_PORT: u16 = 3030;

/// Motion sensor config: (name, illuminance threshold)
const MOTION_SENSORS: &[(&str, f64)] = &[("landing_motion", 15.0), ("hall_motion", 15.0)];

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "z2m_hub=info".into()),
        )
        .init();

    info!("z2m-hub starting");

    let automation_state = Arc::new(Mutex::new(AutomationState {
        lights_off_at: None,
        suppressed_until: None,
        illuminance: std::collections::HashMap::new(),
        ignore_off_until: std::collections::HashMap::new(),
    }));

    // Channel for sending commands to Z2M
    let (cmd_tx, _) = broadcast::channel::<Z2mMessage>(64);

    let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::<
        String,
        serde_json::Value,
    >::new()));

    let config = Arc::new(HubConfig::load(CONFIG_PATH));
    info!("DHW config: full_litres={}", config.dhw.full_litres);

    let pg: Arc<dyn PgAccess> = Arc::new(ReconnectingPg::new(config.database.clone()));
    info!(
        "Configured PostgreSQL target at {}:{} (connect on demand)",
        config.database.host, config.database.port
    );

    let dhw_state = Arc::new(Mutex::new(DhwState {
        full_litres: config.dhw.full_litres,
        remaining: 0.0,
        volume_at_reset: 0.0,
        last_volume: 0.0,
        pending_write: false,
        multical_stale: true,
        multical_timestamp: String::new(),
        volume_available: false,
        t1_at_charge_start: 0.0,
        crossover_achieved: false,
        t1_at_charge_end: 0.0,
        hwc_at_charge_end: 0.0,
        charge_end_time: None,
        effective_t1: 0.0,
        hwc_pre_draw: 0.0,
        hwc_crash_detected: false,
        t1_pre_draw: 0.0,
        drawing: false,
        current_t1: 0.0,
        current_hwc: 0.0,
        charge_observation: ChargeObservation::Startup(None),
        charge_status_unavailable: true,
        storage_unavailable: true,
        charge_state: DhwChargeState::Standby,
    }));

    let app_state = AppState {
        http_client: reqwest::Client::new(),
        pg: pg.clone(),
        cmd_tx: cmd_tx.clone(),
        z2m_state: z2m_state.clone(),
        dhw_state: dhw_state.clone(),
    };

    let timer_state = automation_state.clone();
    let timer_cmd_tx = cmd_tx.clone();

    let dhw_pg = pg.clone();
    let dhw_state_loop = dhw_state.clone();

    // Build axum router
    let app = axum::Router::new()
        .route("/", get(page_home))
        .route("/api/hot-water", get(api_hot_water))
        .route("/api/lights/{name}/on", axum::routing::post(api_light_on))
        .route("/api/lights/{name}/off", axum::routing::post(api_light_off))
        .route(
            "/api/lights/{name}/toggle",
            axum::routing::post(api_light_toggle),
        )
        .route("/api/lights", get(api_lights_state))
        .route("/api/dhw/boost", axum::routing::post(api_dhw_boost))
        .route("/api/dhw/status", get(api_dhw_status))
        .route("/api/heating/status", get(api_heating_status))
        .route(
            "/api/heating/mode/{mode}",
            axum::routing::post(api_heating_mode),
        )
        .route("/api/heating/away", axum::routing::post(api_heating_away))
        .route("/api/heating/kill", axum::routing::post(api_heating_kill))
        .with_state(app_state);

    tokio::select! {
        _ = timer_loop(timer_state, timer_cmd_tx) => {
            error!("Timer loop exited unexpectedly");
        }
        _ = z2m_connection_loop(Z2M_WS_URL, automation_state, cmd_tx, z2m_state) => {
            error!("Z2M connection loop exited unexpectedly");
        }
        _ = dhw_tracking_loop(dhw_state_loop, dhw_pg, config.clone()) => {
            error!("DHW tracking loop exited unexpectedly");
        }
        result = async {
            let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{HTTP_PORT}")).await.unwrap();
            info!("HTTP server listening on port {HTTP_PORT}");
            axum::serve(listener, app).await
        } => {
            error!("HTTP server exited: {result:?}");
        }
    }
}

// ── HTTP handlers ───────────────────────────────────────────────────────────

async fn api_hot_water(State(state): State<AppState>) -> Json<serde_json::Value> {
    let dhw = state.dhw_state.lock().await;
    let estimate_unknown =
        dhw.multical_stale || dhw.storage_unavailable || dhw.charge_status_unavailable;
    Json(serde_json::json!({
        "remaining_litres": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.remaining) },
        "full_litres": dhw.full_litres,
        "effective_t1": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.effective_t1) },
        "charge_state": if estimate_unknown { "unknown".to_string() } else { dhw.charge_state.to_string() },
        "crossover_achieved": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.crossover_achieved) },
        "t1": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.current_t1) },
        "charge_status_unavailable": dhw.charge_status_unavailable,
        "storage_unavailable": dhw.storage_unavailable,
        "hwc_storage": (!dhw.storage_unavailable).then_some(dhw.current_hwc),
        "multical_stale": dhw.multical_stale,
        "timestamp": if dhw.multical_timestamp.is_empty() { serde_json::Value::Null } else { serde_json::json!(dhw.multical_timestamp) },
        "ok": true
    }))
}

/// Query PostgreSQL for a single f64 value. Returns `(0.0, "")` on any error
/// or empty result — preserving the safety-critical zero-default fallback
/// contract so the DHW model starts from zeros and recovers naturally.
async fn query_pg_f64<C>(
    pg: &C,
    query: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> (f64, String)
where
    C: tokio_postgres::GenericClient + Sync,
{
    match pg.query_opt(query, params).await {
        Ok(Some(row)) => {
            let value: f64 = row.try_get(0).unwrap_or(0.0);
            let timestamp: String = row
                .try_get::<_, chrono::DateTime<chrono::Utc>>(1)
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

async fn api_light_on(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    if !LIGHTS.contains(&name.as_str()) {
        return Json(serde_json::json!({"ok": false, "error": "unknown light"}));
    }
    let msg = Z2mMessage {
        topic: format!("{name}/set"),
        payload: serde_json::json!({"state": "ON"}),
    };
    let _ = state.cmd_tx.send(msg);
    info!("HTTP: turning ON {name}");
    Json(serde_json::json!({"ok": true, "light": name, "state": "ON"}))
}

async fn api_light_off(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    if !LIGHTS.contains(&name.as_str()) {
        return Json(serde_json::json!({"ok": false, "error": "unknown light"}));
    }
    let msg = Z2mMessage {
        topic: format!("{name}/set"),
        payload: serde_json::json!({"state": "OFF"}),
    };
    let _ = state.cmd_tx.send(msg);
    info!("HTTP: turning OFF {name}");
    Json(serde_json::json!({"ok": true, "light": name, "state": "OFF"}))
}

async fn api_light_toggle(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    if !LIGHTS.contains(&name.as_str()) {
        return Json(serde_json::json!({"ok": false, "error": "unknown light"}));
    }
    let current = {
        let zs = state.z2m_state.lock().await;
        zs.get(&name)
            .and_then(|v| v.get("state"))
            .and_then(|v| v.as_str())
            .unwrap_or("OFF")
            .to_string()
    };
    let new_state = if current == "ON" { "OFF" } else { "ON" };
    let msg = Z2mMessage {
        topic: format!("{name}/set"),
        payload: serde_json::json!({"state": new_state}),
    };
    let _ = state.cmd_tx.send(msg);
    info!("HTTP: toggling {name} {current} → {new_state}");
    Json(serde_json::json!({"ok": true, "light": name, "state": new_state}))
}

async fn api_lights_state(State(state): State<AppState>) -> Json<serde_json::Value> {
    let zs = state.z2m_state.lock().await;
    let mut lights = serde_json::Map::new();
    for &name in LIGHTS {
        let on = zs
            .get(name)
            .and_then(|v| v.get("state"))
            .and_then(|v| v.as_str())
            == Some("ON");
        lights.insert(name.to_string(), serde_json::json!({"on": on}));
    }
    Json(serde_json::json!({"ok": true, "lights": lights}))
}

const EBUSD_HOST: &str = "localhost";
const EBUSD_PORT: u16 = 8888;

async fn ebusd_command(cmd: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect((EBUSD_HOST, EBUSD_PORT)).await?;
    stream.write_all(format!("{cmd}\n").as_bytes()).await?;
    stream.shutdown().await?;
    let mut buf = String::new();
    stream.read_to_string(&mut buf).await?;
    Ok(buf.trim().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChargeStatus {
    Active,
    Idle,
    Unknown,
}

fn classify_charge_status(sfmode: Option<&str>, status: Option<&str>) -> ChargeStatus {
    // Status01: flow;return;outside;dhw;storage;pumpstate. ebusd uses '-'
    // for an unavailable temperature; it can still report the pump state.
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
    match (sfmode, pump) {
        (Some("load"), _) | (_, Some("hwc")) => ChargeStatus::Active,
        (Some("auto" | "idle" | "off"), Some("off" | "on" | "overrun")) => ChargeStatus::Idle,
        _ => ChargeStatus::Unknown,
    }
}

fn parse_status01(status: &str, sfmode: &str) -> (bool, f64) {
    // The live boost/status UI retains its boolean; tracking uses all three states.
    let charging = classify_charge_status(Some(sfmode), Some(status)) == ChargeStatus::Active;
    let return_temp = status
        .split(';')
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0.0);
    (charging, return_temp)
}

async fn api_dhw_boost(State(_state): State<AppState>) -> Json<serde_json::Value> {
    // HwcSFMode "load" = one-shot cylinder charge, reverts to auto when done
    match ebusd_command("write -c 700 HwcSFMode load").await {
        Ok(resp) if resp == "done" => {
            info!("HTTP: DHW boost (HwcSFMode=load) requested");
            Json(serde_json::json!({"ok": true}))
        }
        Ok(resp) => {
            error!("DHW boost unexpected response: {resp}");
            Json(serde_json::json!({"ok": false, "error": resp}))
        }
        Err(e) => {
            error!("DHW boost failed: {e}");
            Json(serde_json::json!({"ok": false, "error": e.to_string()}))
        }
    }
}

async fn api_dhw_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    let sfmode = ebusd_command("read -f -c 700 HwcSFMode")
        .await
        .unwrap_or_default();
    let status = ebusd_command("read -f -c hmu Status01")
        .await
        .unwrap_or_default();
    let (charging, return_temp) = parse_status01(&status, &sfmode);
    let target_temp: f64 = ebusd_command("read -f -c 700 HwcTempDesired")
        .await
        .unwrap_or_default()
        .parse()
        .unwrap_or(0.0);

    // T1 (hot out) from emondhw Multical via PostgreSQL
    let (t1, t1_ts) = get_current_t1(state.pg.as_ref()).await;

    // HwcStorageTemp — VR 10 NTC in cylinder dry pocket, above bottom coil
    let cylinder_temp = get_hwc_storage_temp().await;

    Json(serde_json::json!({
        "ok": true,
        "charging": charging,
        "sfmode": sfmode,
        "t1_hot": (!t1_ts.is_empty()).then_some(t1),
        "cylinder_temp": cylinder_temp,
        "return_temp": return_temp,
        "target_temp": target_temp
    }))
}

async fn page_home() -> Html<&'static str> {
    Html(HOME_PAGE)
}

const HOME_PAGE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Home</title>
<style>
  * { margin: 0; padding: 0; box-sizing: border-box; }
  body {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    background: #1a1a2e;
    color: #eee;
    display: flex;
    flex-direction: column;
    align-items: center;
    min-height: 100vh;
    padding: 12px;
  }
  .section {
    width: 100%;
    max-width: 400px;
    margin-bottom: 20px;
  }
  .section h2 {
    font-size: 13px;
    color: #666;
    text-transform: uppercase;
    letter-spacing: 1px;
    margin-bottom: 10px;
  }

  /* Hot water */
  .hw-row {
    display: flex;
    align-items: center;
    gap: 14px;
  }
  .tank {
    position: relative;
    width: 60px;
    height: 120px;
    border: 3px solid #555;
    border-radius: 10px;
    overflow: hidden;
    background: #222;
    flex-shrink: 0;
  }
  .water {
    position: absolute;
    bottom: 0;
    width: 100%;
    background: linear-gradient(to top, #cc2200, #ff4433);
    transition: height 1s ease, background 1s ease;
    border-radius: 0 0 7px 7px;
  }
  .water.cool {
    background: linear-gradient(to top, #2255aa, #4488cc);
  }
  .water.warm {
    background: linear-gradient(to top, #cc8800, #ffaa33);
  }
  .water.unknown {
    background:
      repeating-linear-gradient(
        -45deg,
        rgba(255, 210, 120, 0.95) 0px,
        rgba(255, 210, 120, 0.95) 10px,
        rgba(180, 90, 0, 0.95) 10px,
        rgba(180, 90, 0, 0.95) 20px
      );
  }
  .hw-info { display: flex; flex-direction: column; }
  .litres { font-size: 40px; font-weight: 700; }
  .hw-label { font-size: 14px; color: #999; }
  .hw-status { font-size: 14px; font-weight: 600; margin-top: 2px; }
  .hw-status.empty { color: #ff4444; }
  .hw-status.low { color: #ffaa00; }
  .hw-status.ok { color: #44cc44; }
  .hw-status.full { color: #ff4433; }
  .hw-status.unknown { color: #ffbf66; }
  .hw-updated { font-size: 11px; color: #666; margin-top: 2px; }

  /* Lights */
  .light-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    background: #222;
    border-radius: 12px;
    padding: 12px 14px;
    margin-bottom: 6px;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
    user-select: none;
    transition: background 0.2s;
  }
  .light-row:active { background: #333; }
  .light-name {
    font-size: 16px;
    font-weight: 600;
    text-transform: capitalize;
  }
  .toggle {
    width: 46px;
    height: 26px;
    border-radius: 13px;
    background: #444;
    position: relative;
    transition: background 0.3s;
    flex-shrink: 0;
  }
  .toggle.on { background: #f0c040; }
  .toggle::after {
    content: '';
    position: absolute;
    top: 3px;
    left: 3px;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: #fff;
    transition: transform 0.3s;
  }
  .toggle.on::after { transform: translateX(20px); }

  /* Boost button */
  .boost-btn {
    width: 100%;
    border: none;
    border-radius: 12px;
    padding: 12px;
    font-size: 16px;
    font-weight: 600;
    cursor: pointer;
    background: #222;
    color: #ff6633;
    transition: background 0.2s;
    -webkit-tap-highlight-color: transparent;
  }
  .boost-btn:active { background: #333; }
  .boost-btn.sent { color: #44cc44; }
  .boost-btn.charging {
    color: #ff6633;
    animation: pulse 2s ease-in-out infinite;
  }
  @keyframes pulse {
    0%, 100% { opacity: 1; }
    50% { opacity: 0.5; }
  }
  .dhw-info {
    font-size: 13px;
    color: #666;
    margin-top: 6px;
  }

  /* Heating */
  .heating-mode {
    font-size: 28px;
    font-weight: 700;
    text-transform: capitalize;
    margin-bottom: 10px;
  }
  .heating-mode.occupied { color: #44cc44; }
  .heating-mode.short_absence { color: #ffaa00; }
  .heating-mode.away_until { color: #ff6633; }
  .heating-mode.disabled { color: #666; }
  .heating-mode.monitor_only { color: #6699ff; }
  .heating-btns {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
  }
  .mode-btn {
    flex: 1;
    min-width: 80px;
    border: none;
    border-radius: 12px;
    padding: 10px 8px;
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
    background: #222;
    color: #999;
    transition: background 0.2s;
    -webkit-tap-highlight-color: transparent;
  }
  .mode-btn:active { background: #333; }
  .mode-btn.active { background: #2a4a2a; color: #44cc44; }
  .heating-away-info {
    font-size: 13px;
    color: #666;
    margin-top: 6px;
  }
</style>
</head>
<body>
  <div class="section">
    <h2>💧 Hot Water</h2>
    <div class="hw-row">
      <div class="tank"><div class="water" id="water"></div></div>
      <div class="hw-info">
        <div class="litres" id="litres">—</div>
        <div class="hw-label">litres remaining</div>
        <div class="hw-status" id="hw-status"></div>
        <div class="hw-updated" id="hw-updated"></div>
      </div>
    </div>
  </div>

  <div class="section">
    <h2>🔥 Hot Water Boost</h2>
    <button class="boost-btn" id="boost-btn" onclick="boostDhw()">Boost</button>
    <div class="dhw-info" id="dhw-info"></div>
  </div>

  <div class="section">
    <h2>🏠 Heating</h2>
    <div class="heating-mode" id="heating-mode">—</div>
    <div class="heating-btns">
      <button class="mode-btn" id="hm-occupied" onclick="setHeatingMode('occupied')">Occupied</button>
      <button class="mode-btn" id="hm-short-absence" onclick="setHeatingMode('short-absence')">Short Absence</button>
      <button class="mode-btn" id="hm-disabled" onclick="setHeatingMode('disabled')">Disabled</button>
    </div>
    <div class="heating-away-info" id="heating-away-info"></div>
    <button class="boost-btn" style="margin-top:8px;color:#ff4444" onclick="killHeating()">🛑 Kill / Restore Baseline</button>
  </div>

  <div class="section">
    <h2>💡 Lights</h2>
    <div id="lights"></div>
  </div>

<script>
const LIGHTS = ['landing', 'hall', 'top_landing'];

async function updateHotWater() {
  try {
    const r = await fetch('/api/hot-water');
    const d = await r.json();
    if (!d.ok) return;
    const litresEl = document.getElementById('litres');
    const updatedEl = document.getElementById('hw-updated');
    const waterEl = document.getElementById('water');
    const el = document.getElementById('hw-status');

    waterEl.classList.remove('cool', 'warm', 'unknown');

    if (d.multical_stale || d.storage_unavailable || d.charge_status_unavailable) {
      litresEl.textContent = '?';
      waterEl.style.height = '100%';
      waterEl.classList.add('unknown');
      el.textContent = 'Unknown';
      el.className = 'hw-status unknown';
      if (!d.multical_stale) {
        updatedEl.textContent = d.storage_unavailable
          ? 'Storage temperature unavailable'
          : 'Charge status unavailable';
      } else if (d.timestamp) {
        const t = new Date(d.timestamp);
        updatedEl.textContent = 'Multical stale since ' + t.toLocaleString();
      } else {
        updatedEl.textContent = 'Multical data unavailable';
      }
      return;
    }

    const litres = Math.round(d.remaining_litres);
    const pct = Math.min(100, Math.max(0, (litres / d.full_litres) * 100));
    litresEl.textContent = litres;
    waterEl.style.height = pct + '%';
    // Colour by effective temperature: hot (≥42) → warm (38–42) → cool (<38)
    const et = d.effective_t1 || 0;
    if (et > 0 && et < 38) waterEl.classList.add('cool');
    else if (et >= 38 && et < 42) waterEl.classList.add('warm');
    const cs = d.charge_state || '';
    if (cs === 'charging_below') { el.textContent = 'Heating below'; el.className = 'hw-status low'; }
    else if (cs === 'charging_uniform') { el.textContent = 'Heating uniformly'; el.className = 'hw-status ok'; }
    else if (litres <= 0) { el.textContent = 'Empty'; el.className = 'hw-status empty'; }
    else if (litres < 40 || (d.effective_t1 && d.effective_t1 < 42)) { el.textContent = 'Low'; el.className = 'hw-status low'; }
    else if (litres < 150) { el.textContent = 'OK'; el.className = 'hw-status ok'; }
    else if (cs === 'partial') { el.textContent = 'Partial'; el.className = 'hw-status ok'; }
    else { el.textContent = 'Full'; el.className = 'hw-status full'; }
    // Stale indicator: standby with ~ prefix
    if (cs === 'standby' && litres > 0) {
      litresEl.textContent = '~' + litres;
    }
    if (d.timestamp) {
      const t = new Date(d.timestamp);
      updatedEl.textContent = 'Updated ' + t.toLocaleTimeString();
    } else {
      updatedEl.textContent = '';
    }
  } catch(e) { console.error(e); }
}

function buildLights() {
  const container = document.getElementById('lights');
  LIGHTS.forEach(name => {
    const row = document.createElement('div');
    row.className = 'light-row';
    row.id = 'light-' + name;
    row.innerHTML = `
      <span class="light-name">${name}</span>
      <div class="toggle" id="toggle-${name}"></div>`;
    row.addEventListener('click', () => toggleLight(name));
    container.appendChild(row);
  });
}

async function toggleLight(name) {
  try {
    const r = await fetch('/api/lights/' + name + '/toggle', { method: 'POST' });
    const d = await r.json();
    if (d.ok) {
      const el = document.getElementById('toggle-' + name);
      el.className = d.state === 'ON' ? 'toggle on' : 'toggle';
    }
  } catch(e) { console.error(e); }
}

async function updateLights() {
  try {
    const r = await fetch('/api/lights');
    const d = await r.json();
    if (!d.ok) return;
    for (const [name, state] of Object.entries(d.lights)) {
      const el = document.getElementById('toggle-' + name);
      if (el) el.className = state.on ? 'toggle on' : 'toggle';
    }
  } catch(e) { console.error(e); }
}

async function boostDhw() {
  const btn = document.getElementById('boost-btn');
  try {
    const r = await fetch('/api/dhw/boost', { method: 'POST' });
    const d = await r.json();
    if (d.ok) {
      btn.textContent = 'Boost sent';
      btn.classList.add('sent');
      setTimeout(() => { updateDhwStatus(); }, 2000);
    }
  } catch(e) { console.error(e); }
}

async function updateDhwStatus() {
  try {
    const r = await fetch('/api/dhw/status');
    const d = await r.json();
    if (!d.ok) return;
    const btn = document.getElementById('boost-btn');
    const info = document.getElementById('dhw-info');
    if (d.charging) {
      btn.textContent = 'Boosting…';
      btn.className = 'boost-btn charging';
      let parts = [];
      if (d.cylinder_temp > 0) parts.push('Lower ' + d.cylinder_temp.toFixed(1) + '°C');
      if (d.t1_hot != null) parts.push('Top ' + d.t1_hot.toFixed(1) + '°C');
      info.textContent = parts.join(' · ') || d.return_temp + '°C';
    } else {
      btn.textContent = 'Boost';
      btn.className = 'boost-btn';
      let parts = [];
      if (d.t1_hot != null) parts.push('Top ' + d.t1_hot.toFixed(1) + '°C');
      if (d.cylinder_temp > 0) parts.push('Lower ' + d.cylinder_temp.toFixed(1) + '°C');
      info.textContent = parts.join(' · ');
    }
  } catch(e) { console.error(e); }
}

// ── Heating MVP ──
const HEATING_MODES = ['occupied', 'short-absence', 'disabled'];

async function updateHeating() {
  try {
    const r = await fetch('/api/heating/status');
    const d = await r.json();
    if (!d.mode) return;
    const el = document.getElementById('heating-mode');
    const awayEl = document.getElementById('heating-away-info');
    el.textContent = d.mode.replace('_', ' ');
    el.className = 'heating-mode ' + d.mode;
    if (d.away_until) {
      const t = new Date(d.away_until);
      awayEl.textContent = 'Return: ' + t.toLocaleString();
    } else {
      awayEl.textContent = d.last_reason || '';
    }
    HEATING_MODES.forEach(m => {
      const btn = document.getElementById('hm-' + m);
      if (btn) btn.className = (d.mode === m || d.mode === m.replace('-','_')) ? 'mode-btn active' : 'mode-btn';
    });
  } catch(e) { console.error(e); }
}

async function setHeatingMode(mode) {
  await fetch('/api/heating/mode/' + mode, { method: 'POST' });
  setTimeout(updateHeating, 500);
}

async function killHeating() {
  if (!confirm('Restore baseline and disable controller?')) return;
  await fetch('/api/heating/kill', { method: 'POST' });
  setTimeout(updateHeating, 500);
}

buildLights();
updateHotWater();
updateLights();
updateDhwStatus();
updateHeating();
setInterval(updateHotWater, 30000);
setInterval(updateLights, 5000);
setInterval(updateDhwStatus, 10000);
setInterval(updateHeating, 15000);
</script>
</body>
</html>"#;

// ── Heating MVP proxy ────────────────────────────────────────────────────────

const HEATING_MVP_URL: &str = "http://127.0.0.1:3031";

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
        .get(format!("{HEATING_MVP_URL}/status"))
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

async fn api_heating_mode(
    State(state): State<AppState>,
    axum::extract::Path(mode): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let url = format!("{HEATING_MVP_URL}/mode/{mode}");
    let result = match state.http_client.post(&url).send().await {
        Ok(resp) => resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    Json(heating_proxy_json(result, true))
}

async fn api_heating_away(
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let result = match state
        .http_client
        .post(format!("{HEATING_MVP_URL}/mode/away"))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) => resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    Json(heating_proxy_json(result, true))
}

async fn api_heating_kill(State(state): State<AppState>) -> Json<serde_json::Value> {
    let result = match state
        .http_client
        .post(format!("{HEATING_MVP_URL}/kill"))
        .send()
        .await
    {
        Ok(resp) => resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    Json(heating_proxy_json(result, true))
}

// ── DHW tracking loop (physics-based model) ────────────────────────────────

// Filter after LIMIT: an older register cannot stand in for a missing latest one.
// Select float8 explicitly so a conversion failure takes the query-error path,
// never the generic row decoder's numeric zero with a valid timestamp.
async fn get_current_volume(pg: &dyn PgAccess) -> (f64, String) {
    pg.query_f64(
        "SELECT volume, time FROM ( \
             SELECT dhw_volume_v1::float8 AS volume, time FROM multical \
             WHERE time >= now() - interval '1 hour' ORDER BY time DESC LIMIT 1 \
         ) AS latest WHERE volume IS NOT NULL",
    )
    .await
}

const CURRENT_T1_QUERY: &str = "SELECT t1, time FROM ( \
    SELECT dhw_t1::float8 AS t1, time FROM multical \
    WHERE time >= now() - interval '1 hour' ORDER BY time DESC LIMIT 1 \
    ) AS latest WHERE t1 IS NOT NULL";

async fn get_current_t1(pg: &dyn PgAccess) -> (f64, String) {
    let (value, timestamp) = pg.query_f64(CURRENT_T1_QUERY).await;
    if !timestamp.is_empty() && plausible_water_temp(value) {
        (value, timestamp)
    } else {
        (0.0, String::new())
    }
}

async fn get_current_dhw_flow(pg: &dyn PgAccess) -> (f64, String) {
    pg.query_f64(
        "SELECT dhw_flow, time FROM multical \
         WHERE time >= now() - interval '5 minutes' \
         ORDER BY time DESC LIMIT 1",
    )
    .await
}

async fn get_latest_multical_timestamp(pg: &dyn PgAccess) -> String {
    pg.query_f64(
        "SELECT dhw_volume_v1, time FROM multical \
         ORDER BY time DESC LIMIT 1",
    )
    .await
    .1
}

fn latest_multical_timestamp(timestamps: [&str; 3]) -> String {
    timestamps
        .into_iter()
        .filter_map(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
        .max()
        .map(|ts| ts.with_timezone(&chrono::Utc).to_rfc3339())
        .unwrap_or_default()
}

fn multical_snapshot_is_stale(volume_ts: &str, t1_ts: &str) -> bool {
    volume_ts.is_empty() || t1_ts.is_empty()
}

fn update_multical_status(s: &mut DhwState, volume_ts: &str, t1_ts: &str, flow_ts: &str) {
    s.volume_available = !volume_ts.is_empty();
    s.multical_stale = multical_snapshot_is_stale(volume_ts, t1_ts);
    s.multical_timestamp = latest_multical_timestamp([volume_ts, t1_ts, flow_ts]);
}

/// This cylinder stores liquid water. Use physical bounds, not a comfort-temperature cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct StorageTemp(f64);

fn plausible_water_temp(c: f64) -> bool {
    (f64::from(f32::MIN_POSITIVE)..100.0).contains(&c)
}

impl StorageTemp {
    fn parse(reply: &str) -> Option<Self> {
        let c = reply.trim().parse::<f64>().ok()?;
        plausible_water_temp(c).then_some(Self(c))
    }
}

async fn get_hwc_storage_temp() -> Option<StorageTemp> {
    StorageTemp::parse(&ebusd_command("read -f -c 700 HwcStorageTemp").await.ok()?)
}

async fn read_charge_status() -> ChargeStatus {
    let sfmode = ebusd_command("read -f -c 700 HwcSFMode").await.ok();
    let status = ebusd_command("read -f -c hmu Status01").await.ok();
    classify_charge_status(sfmode.as_deref(), status.as_deref())
}

#[derive(Debug, Clone, PartialEq)]
struct DhwWriteRow {
    remaining_litres: f64,
    model_version: i32,
    t1: f64,
    hwc_storage: f64,
    effective_t1: f64,
    charge_state: String,
    crossover: bool,
    bottom_zone_hot: bool,
}

fn dhw_write_row(s: &DhwState) -> DhwWriteRow {
    DhwWriteRow {
        remaining_litres: s.remaining,
        model_version: 2,
        t1: s.current_t1,
        hwc_storage: s.current_hwc,
        effective_t1: s.effective_t1,
        charge_state: s.charge_state.to_string(),
        crossover: s.crossover_achieved,
        // Bottom zone is "hot" when HwcStorage is significantly above mains (~20°C)
        bottom_zone_hot: s.current_hwc > 30.0,
    }
}

/// Log failures without stopping the loop; the caller can retry the latest estimate.
async fn write_dhw_to_pg<C>(pg: &C, s: &DhwState) -> bool
where
    C: tokio_postgres::GenericClient + Sync,
{
    let row = dhw_write_row(s);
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

/// Apply standby decay: T1 drops at configured rate, mark standby below reduced_t1
fn apply_standby_decay_for_elapsed_hours(s: &mut DhwState, cfg: &DhwConfig, hours: f64) {
    s.effective_t1 = s.t1_at_charge_end - cfg.t1_decay_rate * hours;

    let charging_active = matches!(
        s.charge_state,
        DhwChargeState::ChargingBelow | DhwChargeState::ChargingUniform
    );

    // Below reduced_t1, don't reduce remaining — the water is still there,
    // just lukewarm. The SPA shows colour (blue/amber/red) for temperature.
    // Only mark as standby once charging is no longer active.
    if !charging_active && s.effective_t1 < cfg.reduced_t1 {
        s.charge_state = DhwChargeState::Standby;
    }

    // Mark as standby after 2h.
    if !charging_active && hours >= 2.0 {
        s.charge_state = DhwChargeState::Standby;
    }
}

fn apply_standby_decay(s: &mut DhwState, cfg: &DhwConfig) {
    if let Some(end_time) = s.charge_end_time {
        let hours = end_time.elapsed().as_secs_f64() / 3600.0;
        apply_standby_decay_for_elapsed_hours(s, cfg, hours);
    }
}

/// Determine remaining litres after a no-crossover charge ends.
/// Uses the gap between T1 and HwcStorage to estimate thermocline state.
fn apply_no_crossover_charge(s: &mut DhwState, cfg: &DhwConfig, t1_now: f64, hwc_now: f64) {
    let gap = t1_now - hwc_now;
    // The 40°C draw-down calibration is supported only for verified full charges.
    // A gap alone can credit up to the older inflection estimate, never erase heat.
    const INFLECTION_LITRES: f64 = 177.0;
    let target = s.remaining.max(s.full_litres.min(INFLECTION_LITRES));
    s.charge_state = DhwChargeState::Partial;
    info!("DHW no-crossover charge ended: T1={t1_now:.1}, HwcS={hwc_now:.1}, gap={gap:.1}");

    if gap < cfg.gap_dissolved {
        s.remaining = target;
        info!(
            "  Gap <{:.1}°C → thermocline dissolved, remaining={target:.0}L",
            cfg.gap_dissolved
        );
    } else if gap > cfg.gap_sharp {
        // Sharp thermocline — remaining unchanged from before charge
        info!(
            "  Gap >{:.1}°C → sharp thermocline, remaining unchanged at {:.0}L",
            cfg.gap_sharp, s.remaining
        );
    } else {
        // Intermediate: credit part of the inferred refill.
        let frac = (cfg.gap_sharp - gap) / (cfg.gap_sharp - cfg.gap_dissolved);
        let interpolated = s.remaining + frac * (target - s.remaining);
        s.remaining = interpolated;
        info!("  Gap {gap:.1}°C → interpolated frac={frac:.2}, remaining={interpolated:.0}L");
    }
}

fn apply_charge_completion(s: &mut DhwState, cfg: &DhwConfig, t1_now: f64, hwc_now: f64) {
    let full = s.full_litres;
    s.t1_at_charge_end = t1_now;
    s.hwc_at_charge_end = hwc_now;
    s.charge_end_time = Some(std::time::Instant::now());
    s.effective_t1 = t1_now;

    if s.crossover_achieved {
        s.remaining = full;
        s.charge_state = DhwChargeState::Full;
        info!(
            "DHW charge complete (crossover): T1={t1_now:.1}, HwcS={hwc_now:.1} \
             → {full:.0}L"
        );
    } else {
        apply_no_crossover_charge(s, cfg, t1_now, hwc_now);
    }
}

fn apply_draw_tracking(
    s: &mut DhwState,
    cfg: &DhwConfig,
    volume_now: f64,
    t1_now: f64,
    hwc_now: f64,
) {
    if volume_now <= s.volume_at_reset {
        return;
    }

    let drawn = volume_now - s.volume_at_reset;
    let remaining_by_volume = (s.full_litres - drawn).max(0.0);
    s.remaining = s.remaining.min(remaining_by_volume);

    if s.drawing {
        let hwc_drop = s.hwc_pre_draw - hwc_now;
        if hwc_drop > cfg.hwc_crash_threshold && !s.hwc_crash_detected {
            s.hwc_crash_detected = true;
            let cap = cfg.vol_above_hwc;
            if s.remaining > cap {
                info!(
                    "DHW HwcS crash ({hwc_drop:.1}°C): capping remaining \
                     {:.0} → {cap:.0}L",
                    s.remaining
                );
                s.remaining = cap;
            }
        }

        let t1_drop = s.t1_pre_draw - t1_now;
        if t1_drop > 1.5 {
            if s.remaining > 0.0 {
                info!("DHW T1 crashed {t1_drop:.1}°C: remaining → 0");
            }
            s.remaining = 0.0;
        } else if t1_drop > 0.5 {
            let cap = 20.0;
            if s.remaining > cap {
                info!(
                    "DHW T1 dropping {t1_drop:.1}°C: capping remaining \
                     {:.0} → {cap:.0}L",
                    s.remaining
                );
                s.remaining = cap;
            }
        }
    }
}

/// Decide the runtime full_litres given the config value and a recommended
/// value from the database.  Returns `None` when the recommendation is
/// outside sane bounds or non-positive (caller should keep the current value).
fn apply_autoload(current: f64, recommended: f64, min: f64, max: f64) -> Option<f64> {
    if recommended >= min && recommended <= max {
        Some(current.max(recommended))
    } else {
        None
    }
}

/// Reconstruct the Multical volume register reading that corresponded to
/// the last charge-completion reset, given current sensor and persisted state.
fn reconstruct_volume_at_reset(full_litres: f64, remaining: f64, volume_now: f64) -> f64 {
    let already_drawn = (full_litres - remaining).max(0.0);
    volume_now - already_drawn
}

#[derive(Debug, Clone, Copy)]
struct LiveDhwTick {
    charge_status: ChargeStatus,
    volume_now: f64,
    t1_now: f64,
    hwc_now: Option<StorageTemp>,
    dhw_flow: f64,
}

fn apply_startup_recovery(
    s: &mut DhwState,
    remaining: f64,
    volume_now: f64,
    charging: bool,
    t1_now: f64,
    hwc_now: f64,
) {
    s.remaining = if remaining > s.full_litres {
        warn!(
            "DHW recovery: capping persisted {remaining:.1}L at {:.1}L",
            s.full_litres
        );
        s.full_litres
    } else {
        remaining
    };
    s.volume_at_reset = reconstruct_volume_at_reset(s.full_litres, s.remaining, volume_now);
    s.charge_observation = if charging {
        ChargeObservation::Charging
    } else {
        ChargeObservation::Idle
    };
    s.current_t1 = t1_now;
    s.current_hwc = hwc_now;
    s.effective_t1 = t1_now;
    s.t1_at_charge_end = t1_now;
    if charging {
        s.t1_at_charge_start = t1_now;
        s.charge_state = DhwChargeState::ChargingBelow;
    }
}

fn apply_live_dhw_tick(s: &mut DhwState, cfg: &DhwConfig, tick: LiveDhwTick) -> bool {
    if !s.storage_unavailable && tick.hwc_now.is_none() {
        warn!("DHW storage reading unavailable; holding estimate");
    }
    s.storage_unavailable = tick.hwc_now.is_none();
    if let Some(hwc) = tick.hwc_now {
        s.current_hwc = hwc.0;
    }
    let status_unavailable = tick.charge_status == ChargeStatus::Unknown;
    if status_unavailable && !s.charge_status_unavailable {
        warn!("DHW charge status unavailable; holding estimate");
    }
    s.charge_status_unavailable = status_unavailable;
    let fresh_volume = s.volume_available.then_some(tick.volume_now);
    if let ChargeObservation::Startup(first) | ChargeObservation::EndPending(first) =
        &mut s.charge_observation
    {
        if first.is_none() {
            *first = fresh_volume;
        }
    }
    let charging = match tick.charge_status {
        ChargeStatus::Active => true,
        ChargeStatus::Idle => false,
        ChargeStatus::Unknown => return false,
    };

    let Some(StorageTemp(hwc_now)) = tick.hwc_now.filter(|_| !s.multical_stale) else {
        // With known charge status, record edges even if a temperature or meter
        // reading is unavailable, but don't consume completion evidence.
        s.charge_observation = match (s.charge_observation, charging) {
            (ChargeObservation::Charging, false) => ChargeObservation::EndPending(fresh_volume),
            (ChargeObservation::EndPending(_) | ChargeObservation::Idle, true) => {
                ChargeObservation::UntrackedCharge
            }
            (phase, _) => phase,
        };
        return false;
    };
    if let ChargeObservation::Startup(first) = s.charge_observation {
        let anchor = first.unwrap_or(tick.volume_now).min(tick.volume_now);
        apply_startup_recovery(s, s.remaining, anchor, charging, tick.t1_now, hwc_now);
        s.last_volume = tick.volume_now;
        if tick.volume_now > anchor {
            apply_draw_tracking(s, cfg, tick.volume_now, tick.t1_now, hwc_now);
            s.pending_write = true;
        }
        return false;
    }
    let mut should_write = s.pending_write;
    s.current_t1 = tick.t1_now;

    if charging && s.charge_observation != ChargeObservation::Charging {
        s.t1_at_charge_start = tick.t1_now;
        s.crossover_achieved = false;
        s.charge_state = DhwChargeState::ChargingBelow;
    }

    if charging && !s.crossover_achieved && hwc_now >= s.t1_at_charge_start {
        s.crossover_achieved = true;
        s.charge_state = DhwChargeState::ChargingUniform;
    }

    if !charging && s.charge_observation == ChargeObservation::UntrackedCharge {
        // A whole charge went unmeasured. Resume with the prior litres, not a
        // fabricated completion or a charging label from before the gap.
        s.crossover_achieved = false;
        s.charge_state = DhwChargeState::Standby;
    }
    if !charging
        && matches!(
            s.charge_observation,
            ChargeObservation::Charging | ChargeObservation::EndPending(_)
        )
    {
        apply_charge_completion(s, cfg, tick.t1_now, hwc_now);
        let end_volume = match s.charge_observation {
            ChargeObservation::EndPending(Some(end)) => end.min(tick.volume_now),
            _ => tick.volume_now,
        };
        s.volume_at_reset = reconstruct_volume_at_reset(s.full_litres, s.remaining, end_volume);
        s.hwc_crash_detected = false;
        should_write = true;
    }

    let is_drawing = tick.dhw_flow > cfg.draw_flow_min;

    if is_drawing && !s.drawing {
        s.drawing = true;
        s.hwc_pre_draw = hwc_now;
        s.t1_pre_draw = tick.t1_now;
        s.hwc_crash_detected = false;
    }

    if tick.volume_now > s.volume_at_reset {
        let before = s.remaining;
        apply_draw_tracking(s, cfg, tick.volume_now, tick.t1_now, hwc_now);
        should_write |= tick.volume_now > s.last_volume || s.remaining < before;
    }
    s.last_volume = tick.volume_now;

    if s.drawing && !is_drawing {
        s.drawing = false;
        should_write = true;
    }

    if !charging && !s.drawing {
        apply_standby_decay(s, cfg);
    }

    s.charge_observation = if charging {
        ChargeObservation::Charging
    } else {
        ChargeObservation::Idle
    };
    should_write
}

async fn apply_and_persist_dhw_tick(
    s: &mut DhwState,
    cfg: &DhwConfig,
    tick: LiveDhwTick,
    pg: &dyn PgAccess,
) {
    if apply_live_dhw_tick(s, cfg, tick) {
        s.pending_write = !pg.write_dhw(s).await;
    }
}

const LAST_REMAINING_QUERY: &str = "SELECT remaining_litres, time FROM dhw \
    WHERE time >= now() - interval '24 hours' ORDER BY time DESC LIMIT 1";

async fn dhw_tracking_loop(
    state: Arc<Mutex<DhwState>>,
    pg: Arc<dyn PgAccess>,
    config: Arc<HubConfig>,
) {
    let cfg = &config.dhw;

    // Autoload recommended capacity from database (written by dhw-inflection-detector.py)
    {
        let (recommended, _) = pg
            .query_f64(
                "SELECT recommended_full_litres, time FROM dhw_capacity \
                 WHERE time >= now() - interval '90 days' \
                 ORDER BY time DESC LIMIT 1",
            )
            .await;
        if recommended > 0.0 {
            let mut s = state.lock().await;
            if let Some(new_full) = apply_autoload(
                s.full_litres,
                recommended,
                cfg.full_litres_min,
                cfg.full_litres_max,
            ) {
                let prev = s.full_litres;
                s.full_litres = new_full;
                info!(
                    "DHW autoload: recommended={recommended:.0}L, \
                     config={prev:.0}L → using {:.0}L",
                    s.full_litres
                );
            } else {
                warn!(
                    "DHW autoload: recommended={recommended:.0}L outside sane range \
                     [{:.0}, {:.0}], ignoring",
                    cfg.full_litres_min, cfg.full_litres_max
                );
            }
        }
    }

    // Initialise remaining from database
    {
        let (remaining, _) = pg.query_f64(LAST_REMAINING_QUERY).await;
        let (volume, volume_ts) = get_current_volume(pg.as_ref()).await;
        let charge_status = read_charge_status().await;
        let (t1, t1_ts) = get_current_t1(pg.as_ref()).await;
        let (dhw_flow, flow_ts) = get_current_dhw_flow(pg.as_ref()).await;
        let fallback_multical_ts = if volume_ts.is_empty() && t1_ts.is_empty() && flow_ts.is_empty()
        {
            get_latest_multical_timestamp(pg.as_ref()).await
        } else {
            String::new()
        };
        let hwc = get_hwc_storage_temp().await;

        let mut s = state.lock().await;
        s.remaining = remaining;
        update_multical_status(&mut s, &volume_ts, &t1_ts, &flow_ts);
        if s.multical_timestamp.is_empty() {
            s.multical_timestamp = fallback_multical_ts;
        }
        apply_live_dhw_tick(
            &mut s,
            cfg,
            LiveDhwTick {
                charge_status,
                volume_now: volume,
                t1_now: t1,
                hwc_now: hwc,
                dhw_flow,
            },
        );
        info!(
            "DHW init: persisted={remaining:.1}L, full={:.0}L, volume={volume:.1}, \
             T1={:?}, flow={dhw_flow:.1}, HwcS={hwc:?}, charge_status={charge_status:?}, multical_stale={}",
            s.full_litres, (!t1_ts.is_empty()).then_some(t1), s.multical_stale
        );
    }

    let mut interval = tokio::time::interval(Duration::from_secs(10));
    loop {
        interval.tick().await;

        let charge_status = read_charge_status().await;
        let (volume_now, volume_ts) = get_current_volume(pg.as_ref()).await;
        let (t1_now, t1_ts) = get_current_t1(pg.as_ref()).await;
        let hwc_now = get_hwc_storage_temp().await;
        let (dhw_flow, flow_ts) = get_current_dhw_flow(pg.as_ref()).await;
        let fallback_multical_ts = if volume_ts.is_empty() && t1_ts.is_empty() && flow_ts.is_empty()
        {
            get_latest_multical_timestamp(pg.as_ref()).await
        } else {
            String::new()
        };
        let tick = LiveDhwTick {
            charge_status,
            volume_now,
            t1_now,
            hwc_now,
            dhw_flow,
        };

        let mut s = state.lock().await;
        update_multical_status(&mut s, &volume_ts, &t1_ts, &flow_ts);
        if s.multical_timestamp.is_empty() {
            s.multical_timestamp = fallback_multical_ts;
        }
        apply_and_persist_dhw_tick(&mut s, cfg, tick, pg.as_ref()).await;
    }
}

// ── Timer loop ──────────────────────────────────────────────────────────────

async fn timer_loop(state: Arc<Mutex<AutomationState>>, cmd_tx: broadcast::Sender<Z2mMessage>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        interval.tick().await;
        let mut s = state.lock().await;
        if let Some(off_at) = s.lights_off_at {
            if Instant::now() >= off_at {
                info!("Timer expired — turning OFF {MOTION_LIGHTS:?}");
                s.lights_off_at = None;
                for light in MOTION_LIGHTS {
                    let msg = Z2mMessage {
                        topic: format!("{light}/set"),
                        payload: serde_json::json!({"state": "OFF"}),
                    };
                    let _ = cmd_tx.send(msg);
                }
            }
        }
    }
}

// ── Z2M WebSocket ───────────────────────────────────────────────────────────

async fn z2m_connection_loop(
    url: &str,
    state: Arc<Mutex<AutomationState>>,
    cmd_tx: broadcast::Sender<Z2mMessage>,
    z2m_state: Arc<Mutex<std::collections::HashMap<String, serde_json::Value>>>,
) {
    loop {
        info!("Connecting to Z2M at {url}");
        match tokio::time::timeout(Z2M_REPLY_TIMEOUT, tokio_tungstenite::connect_async(url)).await {
            Ok(Ok((mut ws, _))) => {
                use tokio_tungstenite::tungstenite::Message;
                info!("Connected to Z2M");
                let mut commands = cmd_tx.subscribe();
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

// ── Z2M message handler ────────────────────────────────────────────────────

async fn handle_z2m_message(
    text: &str,
    state: &Arc<Mutex<AutomationState>>,
    cmd_tx: &broadcast::Sender<Z2mMessage>,
    z2m_state: &Arc<Mutex<std::collections::HashMap<String, serde_json::Value>>>,
) -> bool {
    let msg: Z2mMessage = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            warn!("Failed to parse Z2M message: {e}");
            return false;
        }
    };

    // Cache device state for any non-bridge topic
    if !msg.topic.starts_with("bridge/") && !msg.topic.contains('/') {
        let mut zs = z2m_state.lock().await;
        zs.insert(msg.topic.clone(), msg.payload.clone());
    }

    match msg.topic.as_str() {
        "bridge/state" => {
            info!("Z2M bridge state: {}", msg.payload);
        }
        "bridge/info" => {
            if let Some(version) = msg.payload.get("version") {
                info!("Z2M version: {version}");
            }
        }
        topic if MOTION_SENSORS.iter().any(|(name, _)| *name == topic) => {
            let threshold = MOTION_SENSORS
                .iter()
                .find(|(name, _)| *name == topic)
                .unwrap()
                .1;
            let mut s = state.lock().await;

            if s.lights_off_at.is_none() {
                if let Some(lux) = msg.payload.get("illuminance").and_then(|v| v.as_f64()) {
                    s.illuminance.insert(topic.to_string(), lux);
                }
            }

            // Clear expired suppression
            if let Some(until) = s.suppressed_until {
                if Instant::now() >= until {
                    s.suppressed_until = None;
                }
            }

            if let Some(occupancy) = msg.payload.get("occupancy").and_then(|v| v.as_bool()) {
                if occupancy {
                    if s.suppressed_until.is_some() {
                        // Automation suppressed by manual override — ignore motion
                    } else if s.lights_off_at.is_some() {
                        s.lights_off_at = Some(Instant::now() + OFF_DELAY);
                        info!("Motion on {topic} — lights already on, reset timer");
                    } else {
                        let lux = s.illuminance.get(topic).copied().unwrap_or(0.0);
                        if lux <= threshold {
                            let now = Instant::now();
                            info!("Motion on {topic} (lux={lux}, threshold={threshold}) — turning ON {MOTION_LIGHTS:?}");

                            for light in MOTION_LIGHTS {
                                let on_msg = Z2mMessage {
                                    topic: format!("{light}/set"),
                                    payload: serde_json::json!({"state": "ON"}),
                                };
                                let _ = cmd_tx.send(on_msg);
                                s.ignore_off_until
                                    .insert((*light).to_string(), now + OFF_REPORT_GRACE);
                            }

                            s.lights_off_at = Some(now + OFF_DELAY);
                            info!("Scheduled {MOTION_LIGHTS:?} OFF in {OFF_DELAY:?}");
                        } else {
                            info!("Motion on {topic} (lux={lux}, threshold={threshold}) — too bright, skipping");
                        }
                    }
                }
            }
        }
        // Detect manual off on a motion light — cancel automation + suppress re-trigger
        topic if MOTION_LIGHTS.contains(&topic) => {
            if let Some(state_val) = msg.payload.get("state").and_then(|v| v.as_str()) {
                if state_val == "OFF" {
                    let mut s = state.lock().await;
                    if s.lights_off_at.is_some() {
                        let now = Instant::now();
                        if s.ignore_off_until
                            .get(topic)
                            .is_some_and(|ignore_until| now < *ignore_until)
                        {
                            info!("Ignoring early OFF on {topic} after automation ON; retrying ON");
                            let on_msg = Z2mMessage {
                                topic: format!("{topic}/set"),
                                payload: serde_json::json!({"state": "ON"}),
                            };
                            let _ = cmd_tx.send(on_msg);
                        } else {
                            s.lights_off_at = None;
                            s.suppressed_until = Some(now + OFF_DELAY);
                            info!(
                                "Manual OFF on {topic} — automation suppressed for {OFF_DELAY:?}"
                            );
                        }
                    }
                }
            }
        }
        _ => {}
    }
    // Outgoing commands, even if echoed, are not evidence of a live event stream.
    (!msg.topic.is_empty() && !msg.topic.contains('/'))
        || matches!(
            msg.topic.as_str(),
            "bridge/state" | "bridge/info" | "bridge/health" | "bridge/response/health_check"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Mutex as StdMutex, OnceLock},
        time::{Duration, Instant},
    };

    /// Historical 177 L calibration for existing model fixtures.
    fn test_cfg() -> DhwConfig {
        DhwConfig {
            full_litres: 177.0,
            t1_decay_rate: 0.25,
            reduced_t1: 42.0,
            hwc_crash_threshold: 5.0,
            vol_above_hwc: 148.0,
            draw_flow_min: 100.0,
            gap_sharp: 3.5,
            gap_dissolved: 1.5,
            full_litres_min: 160.0,
            full_litres_max: 220.0,
        }
    }

    /// Build a DhwState with sensible defaults for testing
    fn test_state() -> DhwState {
        DhwState {
            full_litres: 177.0,
            remaining: 100.0,
            volume_at_reset: 0.0,
            last_volume: 0.0,
            pending_write: false,
            multical_stale: false,
            multical_timestamp: "2026-01-01T00:00:00Z".to_string(),
            volume_available: true,
            t1_at_charge_start: 40.0,
            crossover_achieved: false,
            t1_at_charge_end: 50.0,
            hwc_at_charge_end: 48.0,
            charge_end_time: None,
            effective_t1: 50.0,
            hwc_pre_draw: 48.0,
            hwc_crash_detected: false,
            t1_pre_draw: 50.0,
            drawing: false,
            current_t1: 50.0,
            current_hwc: 48.0,
            charge_observation: ChargeObservation::Idle,
            charge_status_unavailable: false,
            storage_unavailable: false,
            charge_state: DhwChargeState::Full,
        }
    }

    fn test_automation_state() -> Arc<Mutex<AutomationState>> {
        Arc::new(Mutex::new(AutomationState {
            lights_off_at: None,
            suppressed_until: None,
            illuminance: std::collections::HashMap::new(),
            ignore_off_until: std::collections::HashMap::new(),
        }))
    }

    fn env_lock() -> &'static StdMutex<()> {
        static ENV_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
        ENV_LOCK.get_or_init(|| StdMutex::new(()))
    }

    fn with_env_var_removed<T>(name: &str, f: impl FnOnce() -> T) -> T {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let original = std::env::var(name).ok();
        std::env::remove_var(name);
        let result = f();
        match original {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
        result
    }

    fn with_password_env<T>(
        credentials_directory: Option<&str>,
        pgpassword: Option<&str>,
        f: impl FnOnce() -> T,
    ) -> T {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let original_credentials_directory = std::env::var("CREDENTIALS_DIRECTORY").ok();
        let original_pgpassword = std::env::var("PGPASSWORD").ok();

        match credentials_directory {
            Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
            None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
        }
        match pgpassword {
            Some(value) => std::env::set_var("PGPASSWORD", value),
            None => std::env::remove_var("PGPASSWORD"),
        }

        let result = f();

        match original_credentials_directory {
            Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
            None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
        }
        match original_pgpassword {
            Some(value) => std::env::set_var("PGPASSWORD", value),
            None => std::env::remove_var("PGPASSWORD"),
        }

        result
    }

    /// Create a PG client whose connection task is immediately dropped.
    /// Every query will fail — perfect for testing zero-default fallback
    /// and fire-and-forget write contracts.
    async fn dead_pg_client() -> Arc<tokio_postgres::Client> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port for PG mock");
        let addr = listener.local_addr().expect("get local addr");
        // Spawn a minimal PG handshake acceptor so connect() succeeds
        let accept_handle = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await.expect("accept PG connection");
            // Read the startup message
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            // Send AuthenticationOk + ReadyForQuery
            let auth_ok: &[u8] = &[b'R', 0, 0, 0, 8, 0, 0, 0, 0]; // AuthenticationOk
            let ready: &[u8] = &[b'Z', 0, 0, 0, 5, b'I']; // ReadyForQuery(Idle)
            stream.write_all(auth_ok).await.expect("send auth ok");
            stream.write_all(ready).await.expect("send ready");
            // Drop immediately — connection dies, all future queries fail
            drop(stream);
        });
        let (client, connection) = tokio_postgres::connect(
            &format!("host=127.0.0.1 port={} user=test dbname=test", addr.port()),
            tokio_postgres::NoTls,
        )
        .await
        .expect("connect to mock PG");
        // Spawn connection but it will die when the mock drops
        tokio::spawn(connection);
        // Wait for the mock acceptor to finish
        let _ = accept_handle.await;
        // Small delay so the connection task notices the drop
        tokio::time::sleep(Duration::from_millis(10)).await;
        Arc::new(client)
    }

    #[derive(Default)]
    struct FakePg {
        query_results: StdMutex<std::collections::HashMap<String, (f64, String)>>,
        queries: StdMutex<Vec<String>>,
    }

    impl FakePg {
        fn with_query_result(self, query: &str, value: f64, timestamp: &str) -> Self {
            self.query_results
                .lock()
                .expect("fake pg query results mutex")
                .insert(query.to_string(), (value, timestamp.to_string()));
            self
        }

        fn recorded_queries(&self) -> Vec<String> {
            self.queries.lock().expect("fake pg queries mutex").clone()
        }
    }

    #[async_trait]
    impl PgAccess for FakePg {
        async fn query_f64(&self, query: &str) -> (f64, String) {
            self.queries
                .lock()
                .expect("fake pg queries mutex")
                .push(query.to_string());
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

    fn test_app_state(pg: Arc<dyn PgAccess>) -> AppState {
        let (cmd_tx, _) = broadcast::channel(8);
        AppState {
            http_client: reqwest::Client::new(),
            pg,
            cmd_tx,
            z2m_state: Arc::new(Mutex::new(std::collections::HashMap::new())),
            dhw_state: Arc::new(Mutex::new(test_state())),
        }
    }

    fn dead_test_pg() -> Arc<dyn PgAccess> {
        Arc::new(FakePg::default())
    }

    fn unreachable_pg_config() -> DatabaseConfig {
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

    fn heating_test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn dhw_http_test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    async fn spawn_heating_test_server(
        requests: Arc<std::sync::Mutex<Vec<(String, Option<serde_json::Value>)>>>,
    ) -> tokio::task::JoinHandle<()> {
        let app = axum::Router::new()
            .route(
                "/status",
                axum::routing::get({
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
                axum::routing::post({
                    let requests = requests.clone();
                    move |axum::extract::Path(mode): axum::extract::Path<String>| {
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
                "/kill",
                axum::routing::post({
                    let requests = requests.clone();
                    move || {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("POST /kill".to_string(), None));
                            Json(serde_json::json!({"ok": true, "killed": true}))
                        }
                    }
                }),
            );
        let app = app.route(
            "/mode/away",
            axum::routing::post({
                let requests = requests.clone();
                move |Json(body): Json<serde_json::Value>| {
                    let requests = requests.clone();
                    async move {
                        requests
                            .lock()
                            .expect("recorded requests mutex")
                            .push(("POST /mode/away".to_string(), Some(body.clone())));
                        Json(serde_json::json!({"ok": true, "until": body["until"].clone()}))
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 3031))
            .await
            .expect("bind heating test server");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("run heating test server");
        })
    }

    async fn spawn_heating_invalid_json_server(
        requests: Arc<std::sync::Mutex<Vec<(String, Option<serde_json::Value>)>>>,
    ) -> tokio::task::JoinHandle<()> {
        use axum::{
            body::Body,
            http::{Response, StatusCode},
            response::IntoResponse,
        };

        let invalid_json_response = || {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from("not-json"))
                .expect("build invalid json response")
                .into_response()
        };

        let app = axum::Router::new()
            .route(
                "/status",
                axum::routing::get({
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
                axum::routing::post({
                    let requests = requests.clone();
                    move |axum::extract::Path(mode): axum::extract::Path<String>| {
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
                "/kill",
                axum::routing::post({
                    let requests = requests.clone();
                    move || {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("POST /kill".to_string(), None));
                            invalid_json_response()
                        }
                    }
                }),
            )
            .route(
                "/mode/away",
                axum::routing::post({
                    let requests = requests.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let requests = requests.clone();
                        async move {
                            requests
                                .lock()
                                .expect("recorded requests mutex")
                                .push(("POST /mode/away".to_string(), Some(body)));
                            invalid_json_response()
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 3031))
            .await
            .expect("bind heating invalid json test server");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("run heating invalid json test server");
        })
    }

    async fn spawn_ebusd_test_server(
        responses: Arc<std::collections::HashMap<String, impl AsRef<[u8]> + Send + Sync + 'static>>,
        commands: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 8888))
            .await
            .expect("bind ebusd test server");
        let expected_connections = responses.len();

        tokio::spawn(async move {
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
        })
    }

    async fn spawn_ebusd_observing_server(
        response: &'static str,
    ) -> (
        tokio::task::JoinHandle<Vec<u8>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 8888))
            .await
            .expect("bind observing ebusd test server");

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
            let reply = ebusd_command("read -f -c 700 HwcStorageTemp")
                .await
                .expect("ebusd_command reply");
            assert_eq!(reply, "done");
        });

        (server, client)
    }

    // ── apply_no_crossover_charge tests ─────────────────────────────────

    // @lat: [[tests#DHW no crossover#Dissolved thermocline credits the inferred refill]]
    #[test]
    fn no_crossover_dissolved_thermocline_credits_inferred_refill() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 80.0;

        // gap = 45 - 44 = 1.0 < gap_dissolved(1.5) → full
        apply_no_crossover_charge(&mut s, &cfg, 45.0, 44.0);

        assert_eq!(s.remaining, 177.0);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
    }

    // @lat: [[tests#DHW no crossover#Sharp thermocline preserves prior remaining]]
    #[test]
    fn no_crossover_sharp_thermocline_preserves_remaining() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 80.0;

        // gap = 48 - 44 = 4.0 > gap_sharp(3.5) → remaining unchanged
        apply_no_crossover_charge(&mut s, &cfg, 48.0, 44.0);

        assert_eq!(s.remaining, 80.0);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
    }

    // @lat: [[tests#DHW no crossover#Intermediate gap interpolates toward the inferred refill]]
    #[test]
    fn no_crossover_intermediate_interpolates() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 80.0;

        // gap = 46 - 43.5 = 2.5, between dissolved(1.5) and sharp(3.5)
        // frac = (3.5 - 2.5) / (3.5 - 1.5) = 1.0 / 2.0 = 0.5
        // interpolated = 80 + 0.5 * (177 - 80) = 80 + 48.5 = 128.5
        apply_no_crossover_charge(&mut s, &cfg, 46.0, 43.5);

        assert!((s.remaining - 128.5).abs() < 0.01);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
    }

    // @lat: [[tests#DHW no crossover#Dissolved boundary stays on interpolation path]]
    #[test]
    fn no_crossover_at_dissolved_boundary() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 60.0;

        // gap = exactly gap_dissolved (1.5) → should be full (gap < is strict, so 1.5 is NOT < 1.5)
        // Actually gap < 1.5 is false when gap == 1.5, so it falls to intermediate
        // frac = (3.5 - 1.5) / (3.5 - 1.5) = 1.0
        // interpolated = 60 + 1.0 * (177 - 60) = 177
        apply_no_crossover_charge(&mut s, &cfg, 45.0, 43.5);

        assert!((s.remaining - 177.0).abs() < 0.01);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
    }

    // @lat: [[tests#DHW no crossover#Sharp boundary keeps prior litres without full reset]]
    #[test]
    fn no_crossover_at_sharp_boundary() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 60.0;

        // gap = exactly gap_sharp (3.5) → not > 3.5, falls to intermediate
        // frac = (3.5 - 3.5) / (3.5 - 1.5) = 0.0
        // interpolated = 60 + 0.0 * (177 - 60) = 60
        apply_no_crossover_charge(&mut s, &cfg, 47.0, 43.5);

        assert!((s.remaining - 60.0).abs() < 0.01);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
    }

    // @lat: [[tests#DHW no crossover#Dissolved gap can recover from zero remaining]]
    #[test]
    fn no_crossover_zero_remaining_recovers_inferred_refill() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 0.0;

        // Dissolved thermocline should set to full even from 0
        apply_no_crossover_charge(&mut s, &cfg, 44.0, 43.0);

        assert_eq!(s.remaining, 177.0);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
    }

    // ── apply_charge_completion tests ───────────────────────────────────

    // @lat: [[tests#DHW charge completion#Crossover completion restores full litres and full state]]
    #[test]
    fn charge_completion_with_crossover_restores_full_litres_and_full_state() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 45.0;
        s.full_litres = 177.0;
        s.crossover_achieved = true;
        s.charge_state = DhwChargeState::ChargingUniform;

        apply_charge_completion(&mut s, &cfg, 49.0, 46.0);

        assert_eq!(s.remaining, 177.0);
        assert_eq!(s.charge_state, DhwChargeState::Full);
        assert_eq!(s.t1_at_charge_end, 49.0);
        assert_eq!(s.hwc_at_charge_end, 46.0);
        assert_eq!(s.effective_t1, 49.0);
        assert!(s.charge_end_time.is_some());
    }

    // @lat: [[tests#DHW charge completion#Charge completion without crossover falls back to the gap model]]
    #[test]
    fn charge_completion_without_crossover_uses_gap_model() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = 80.0;
        s.crossover_achieved = false;
        s.charge_state = DhwChargeState::ChargingBelow;

        apply_charge_completion(&mut s, &cfg, 46.0, 43.5);

        assert!((s.remaining - 128.5).abs() < 0.01);
        assert_eq!(s.charge_state, DhwChargeState::Partial);
        assert_eq!(s.t1_at_charge_end, 46.0);
        assert_eq!(s.hwc_at_charge_end, 43.5);
        assert_eq!(s.effective_t1, 46.0);
        assert!(s.charge_end_time.is_some());
    }

    // ── apply_draw_tracking tests ───────────────────────────────────────

    // @lat: [[tests#DHW draw tracking#Volume draw alone reduces remaining litres]]
    #[test]
    fn draw_tracking_volume_only_reduces_remaining() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 120.0;
        s.volume_at_reset = 1000.0;
        s.drawing = false;

        apply_draw_tracking(&mut s, &cfg, 1025.0, 50.0, 48.0);

        assert_eq!(s.remaining, 120.0_f64.min(177.0 - 25.0));
        assert!(!s.hwc_crash_detected);
    }

    // @lat: [[tests#DHW draw tracking#Hwc storage crash caps remaining at the upper sensor volume]]
    #[test]
    fn draw_tracking_hwc_crash_caps_remaining_at_upper_sensor_volume() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 170.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 50.0;
        s.hwc_crash_detected = false;
        s.t1_pre_draw = 50.0;

        apply_draw_tracking(&mut s, &cfg, 1010.0, 49.8, 44.0);

        assert_eq!(s.remaining, cfg.vol_above_hwc);
        assert!(s.hwc_crash_detected);
    }

    // @lat: [[tests#DHW draw tracking#A repeated Hwc storage crash does not reapply the cap logic]]
    #[test]
    fn draw_tracking_repeated_hwc_crash_does_not_reapply_cap_logic() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 160.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 50.0;
        s.hwc_crash_detected = true;
        s.t1_pre_draw = 50.0;

        apply_draw_tracking(&mut s, &cfg, 1010.0, 49.8, 44.0);

        assert_eq!(s.remaining, 160.0_f64.min(177.0 - 10.0));
        assert!(s.hwc_crash_detected);
    }

    // @lat: [[tests#DHW draw tracking#A moderate T1 drop caps remaining at twenty litres]]
    #[test]
    fn draw_tracking_moderate_t1_drop_caps_remaining_at_twenty_litres() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 150.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 48.0;
        s.t1_pre_draw = 50.0;

        apply_draw_tracking(&mut s, &cfg, 1010.0, 49.0, 47.5);

        assert_eq!(s.remaining, 20.0);
    }

    // @lat: [[tests#DHW draw tracking#A severe T1 drop forces remaining to zero]]
    #[test]
    fn draw_tracking_severe_t1_drop_forces_remaining_to_zero() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 150.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 48.0;
        s.t1_pre_draw = 50.0;

        apply_draw_tracking(&mut s, &cfg, 1010.0, 48.4, 47.5);

        assert_eq!(s.remaining, 0.0);
    }

    // @lat: [[tests#DHW draw tracking#A T1 drop exactly at one point five degrees stays on the twenty litre cap]]
    #[test]
    fn draw_tracking_t1_drop_at_one_point_five_degrees_stays_on_twenty_litre_cap() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 150.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 48.0;
        s.t1_pre_draw = 50.0;

        apply_draw_tracking(&mut s, &cfg, 1010.0, 48.5, 47.5);

        assert_eq!(s.remaining, 20.0);
    }

    // @lat: [[tests#DHW draw tracking#A severe T1 drop overrides a Hwc crash cap]]
    #[test]
    fn draw_tracking_severe_t1_drop_overrides_hwc_crash_cap() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 170.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 50.0;
        s.hwc_crash_detected = false;
        s.t1_pre_draw = 50.0;

        apply_draw_tracking(&mut s, &cfg, 1010.0, 48.0, 44.0);

        assert_eq!(s.remaining, 0.0);
        assert!(s.hwc_crash_detected);
    }

    // @lat: [[tests#DHW draw tracking#Hwc storage crash sets detected flag when remaining already within cap]]
    #[test]
    fn draw_tracking_hwc_crash_sets_flag_when_remaining_already_within_cap() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 100.0; // already < vol_above_hwc (148.0)
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 50.0;
        s.hwc_crash_detected = false;
        s.t1_pre_draw = 50.0;

        // hwc_drop = 50.0 - 44.0 = 6.0 > 5.0 → crash fires for first time
        apply_draw_tracking(&mut s, &cfg, 1010.0, 49.8, 44.0);

        assert!(s.hwc_crash_detected, "crash flag must be armed");
        // remaining was 100.0 → volume draw reduces by 10L → 100.0.min(167.0) = 100.0
        // crash fires but remaining (100.0) is already below cap (148.0), so no change
        assert_eq!(
            s.remaining, 100.0,
            "remaining must not be raised to cap when already within it"
        );
    }

    // @lat: [[tests#DHW draw tracking#Severe T1 drop is idempotent when remaining is already zero]]
    #[test]
    fn draw_tracking_severe_t1_drop_is_idempotent_when_remaining_already_zero() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 0.0;
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 48.0;
        s.t1_pre_draw = 50.0;

        // t1_drop = 50.0 - 47.9 = 2.1 > 1.5 → severe
        apply_draw_tracking(&mut s, &cfg, 1010.0, 47.9, 47.5);

        assert_eq!(s.remaining, 0.0, "remaining must stay at zero");
    }

    // @lat: [[tests#DHW draw tracking#Moderate T1 drop does not raise remaining when already below twenty litres]]
    #[test]
    fn draw_tracking_moderate_t1_drop_does_not_raise_remaining_when_already_below_cap() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 15.0; // already below 20L cap
        s.volume_at_reset = 1000.0;
        s.drawing = true;
        s.hwc_pre_draw = 48.0;
        s.t1_pre_draw = 50.0;

        // t1_drop = 50.0 - 49.0 = 1.0, > 0.5 and <= 1.5 → moderate
        apply_draw_tracking(&mut s, &cfg, 1010.0, 49.0, 47.5);

        assert_eq!(
            s.remaining, 15.0,
            "remaining must not be raised by the 20L cap"
        );
    }

    // ── apply_standby_decay tests ───────────────────────────────────────

    // @lat: [[tests#DHW standby decay#No charge end time leaves state unchanged]]
    #[test]
    fn standby_decay_no_charge_end_time_is_noop() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_end_time = None;
        s.effective_t1 = 50.0;
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay(&mut s, &cfg);

        assert_eq!(s.effective_t1, 50.0);
        assert_eq!(s.charge_state, DhwChargeState::Full);
    }

    // @lat: [[tests#DHW standby decay#Two hour decay cools top temperature and marks standby]]
    #[test]
    fn standby_decay_at_exact_two_hours_marks_standby() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.t1_at_charge_end = 50.0;
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay_for_elapsed_hours(&mut s, &cfg, 2.0);

        assert_eq!(s.effective_t1, 49.5);
        assert_eq!(s.charge_state, DhwChargeState::Standby);
    }

    // @lat: [[tests#DHW standby decay#Cooling below reduced temperature marks standby]]
    #[test]
    fn standby_decay_below_reduced_t1_sets_standby() {
        let cfg = test_cfg();
        let mut s = test_state();
        // Simulate charge ended long ago — T1 has decayed below reduced_t1 (42°C)
        s.charge_end_time = Some(Instant::now() - Duration::from_secs(3600 * 40));
        s.t1_at_charge_end = 50.0;
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay(&mut s, &cfg);

        // effective_t1 = 50 - 0.25 * 40 = 40.0, which is < reduced_t1(42)
        assert!(s.effective_t1 < cfg.reduced_t1);
        assert_eq!(s.charge_state, DhwChargeState::Standby);
    }

    // @lat: [[tests#DHW standby decay#Short standby keeps full state]]
    #[test]
    fn standby_decay_under_2h_preserves_full_state() {
        let cfg = test_cfg();
        let mut s = test_state();
        // Charge ended 1 hour ago, T1 still above reduced_t1
        s.charge_end_time = Some(Instant::now() - Duration::from_secs(3600));
        s.t1_at_charge_end = 50.0;
        s.charge_state = DhwChargeState::Full;

        apply_standby_decay(&mut s, &cfg);

        // effective_t1 ≈ 49.75, still above reduced_t1(42) and under 2h
        assert!(s.effective_t1 > cfg.reduced_t1);
        assert_eq!(s.charge_state, DhwChargeState::Full);
    }

    // @lat: [[tests#DHW standby decay#Decay never overwrites active charging states]]
    #[test]
    fn standby_decay_does_not_override_charging_state_after_two_hours() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.t1_at_charge_end = 50.0;
        s.charge_state = DhwChargeState::ChargingBelow;

        apply_standby_decay_for_elapsed_hours(&mut s, &cfg, 3.0);

        assert_eq!(s.effective_t1, 49.25);
        assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
    }

    #[test]
    fn standby_decay_below_reduced_t1_does_not_override_active_charging_state() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.t1_at_charge_end = 50.0;
        s.charge_state = DhwChargeState::ChargingUniform;

        apply_standby_decay_for_elapsed_hours(&mut s, &cfg, 40.0);

        assert!(s.effective_t1 < cfg.reduced_t1);
        assert_eq!(s.charge_state, DhwChargeState::ChargingUniform);
    }

    // ── Config and eBUS helper tests ─────────────────────────────────────

    // @lat: [[tests#Config loading#Missing config file falls back to built in defaults]]
    #[test]
    fn missing_config_file_falls_back_to_built_in_defaults() {
        let missing = format!(
            "/tmp/z2m-hub-missing-{}-{}.toml",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );

        let cfg = HubConfig::load(&missing);

        assert_eq!(cfg.dhw.full_litres, 220.0);
        assert_eq!(cfg.dhw.t1_decay_rate, 0.25);
        assert_eq!(cfg.dhw.full_litres_min, 160.0);
        assert_eq!(cfg.dhw.full_litres_max, 220.0);
    }

    // @lat: [[tests#Config loading#Partial config uses serde defaults for sane bounds]]
    #[test]
    fn partial_config_uses_serde_defaults_for_sane_bounds() {
        let cfg = HubConfig::parse(
            r#"[dhw]
full_litres = 190.0
t1_decay_rate = 0.4
reduced_t1 = 41.5
hwc_crash_threshold = 6.0
vol_above_hwc = 150.0
draw_flow_min = 120.0
gap_sharp = 4.0
gap_dissolved = 2.0
"#,
        )
        .expect("config should parse");

        assert_eq!(cfg.dhw.full_litres, 190.0);
        assert_eq!(cfg.dhw.full_litres_min, 160.0);
        assert_eq!(cfg.dhw.full_litres_max, 220.0);
    }

    // @lat: [[tests#Config loading#Invalid config falls back to built in defaults]]
    #[test]
    fn invalid_config_falls_back_to_built_in_defaults() {
        let path = format!(
            "/tmp/z2m-hub-invalid-{}-{}.toml",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );
        std::fs::write(&path, "not = [valid toml").expect("write invalid config");

        let cfg = HubConfig::load(&path);
        let _ = std::fs::remove_file(&path);

        assert_eq!(cfg.dhw.full_litres, 220.0);
        assert_eq!(cfg.dhw.gap_dissolved, 1.5);
        assert_eq!(cfg.dhw.full_litres_min, 160.0);
        assert_eq!(cfg.dhw.full_litres_max, 220.0);
    }

    // ── Password resolution order ──────────────────────────────────────

    // @lat: [[tests#Password resolution#Systemd credential is used when available]]
    #[test]
    fn systemd_credential_is_used_when_available() {
        with_env_var_removed("PGPASSWORD", || {
            let dir = format!("/tmp/z2m-creds-{}", std::process::id());
            std::fs::create_dir_all(&dir).expect("create temp creds dir");
            std::fs::write(format!("{dir}/pgpassword"), "cred-secret\n").expect("write cred file");

            std::env::set_var("CREDENTIALS_DIRECTORY", &dir);

            let cfg = DatabaseConfig::default();
            let pw = cfg.resolve_password();

            std::env::remove_var("CREDENTIALS_DIRECTORY");
            let _ = std::fs::remove_dir_all(&dir);

            assert_eq!(pw.as_deref(), Some("cred-secret"));
        });
    }

    // @lat: [[tests#Password resolution#Systemd credential takes precedence over PGPASSWORD]]
    #[test]
    fn systemd_credential_takes_precedence_over_pgpassword() {
        let dir = format!("/tmp/z2m-creds-priority-{}", std::process::id());
        std::fs::create_dir_all(&dir).expect("create temp creds dir");
        std::fs::write(format!("{dir}/pgpassword"), "cred-secret\n").expect("write cred file");

        with_password_env(Some(&dir), Some("env-secret"), || {
            let cfg = DatabaseConfig::default();
            let pw = cfg.resolve_password();
            assert_eq!(pw.as_deref(), Some("cred-secret"));
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    // @lat: [[tests#Password resolution#Connection string includes resolved password]]
    #[test]
    fn connection_string_includes_resolved_password() {
        with_env_var_removed("PGPASSWORD", || {
            let dir = format!("/tmp/z2m-creds-conn-{}", std::process::id());
            std::fs::create_dir_all(&dir).expect("create temp creds dir");
            std::fs::write(format!("{dir}/pgpassword"), "test-pw").expect("write cred file");

            std::env::set_var("CREDENTIALS_DIRECTORY", &dir);

            let cfg = DatabaseConfig::default();
            let conn = cfg.to_connection_string();

            std::env::remove_var("CREDENTIALS_DIRECTORY");
            let _ = std::fs::remove_dir_all(&dir);

            assert!(
                conn.contains("password=test-pw"),
                "conn string must include password: {conn}"
            );
        });
    }

    // @lat: [[tests#Password resolution#Blank systemd credential falls back to PGPASSWORD]]
    #[test]
    fn blank_systemd_credential_falls_back_to_pgpassword() {
        let dir = format!("/tmp/z2m-creds-blank-{}", std::process::id());
        std::fs::create_dir_all(&dir).expect("create temp creds dir");
        std::fs::write(format!("{dir}/pgpassword"), "   \n").expect("write blank cred file");

        with_password_env(Some(&dir), Some("env-secret"), || {
            let cfg = DatabaseConfig::default();
            let pw = cfg.resolve_password();
            assert_eq!(pw.as_deref(), Some("env-secret"));
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    // @lat: [[tests#Password resolution#Missing systemd credential file falls back to PGPASSWORD]]
    #[test]
    fn missing_systemd_credential_file_falls_back_to_pgpassword() {
        let dir = format!("/tmp/z2m-creds-missing-{}", std::process::id());
        std::fs::create_dir_all(&dir).expect("create temp creds dir without credential file");

        with_password_env(Some(&dir), Some("env-secret"), || {
            let cfg = DatabaseConfig::default();
            let pw = cfg.resolve_password();
            assert_eq!(pw.as_deref(), Some("env-secret"));

            let conn = cfg.to_connection_string();
            assert!(
                conn.contains("password=env-secret"),
                "conn string must include env password fallback: {conn}"
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    // @lat: [[tests#Password resolution#Connection string omits password when none resolved]]
    #[test]
    fn connection_string_omits_password_when_none_resolved() {
        with_env_var_removed("PGPASSWORD", || {
            std::env::remove_var("CREDENTIALS_DIRECTORY");

            let cfg = DatabaseConfig::default();
            let conn = cfg.to_connection_string();
            assert!(
                !conn.contains("password"),
                "conn string must not include password field: {conn}"
            );
        });
    }

    // @lat: [[tests#eBUS interface#Status01 hwc suffix marks charging]]
    #[test]
    fn status01_hwc_suffix_marks_charging() {
        let (charging, return_temp) = parse_status01("50.0;37.5;8.0;55.0;49.0;hwc", "auto");

        assert!(charging);
        assert_eq!(return_temp, 37.5);
    }

    // @lat: [[tests#eBUS interface#Sfmode load marks charging without hwc suffix]]
    #[test]
    fn sfmode_load_marks_charging_without_hwc_suffix() {
        let (charging, return_temp) = parse_status01("50.0;36.0;8.0;55.0;49.0;off", "load");

        assert!(charging);
        assert_eq!(return_temp, 36.0);
    }

    // @lat: [[tests#eBUS interface#Malformed Status01 falls back to zero return temperature]]
    #[test]
    fn malformed_status01_falls_back_to_zero_return_temperature() {
        let (charging, return_temp) = parse_status01("garbage", "auto");

        assert!(!charging);
        assert_eq!(return_temp, 0.0);
    }

    // @lat: [[tests#eBUS interface#eBUS command sends one newline-terminated request and trims the reply]]
    #[tokio::test]
    async fn ebusd_command_sends_one_newline_terminated_request_and_trims_the_reply() {
        let _guard = dhw_http_test_lock().lock().await;
        let (server, client) = spawn_ebusd_observing_server("  done\n").await;

        client.await.expect("ebusd observing client task");
        let raw = server.await.expect("ebusd observing server task");

        assert_eq!(raw, b"read -f -c 700 HwcStorageTemp\n");
    }

    // @lat: [[tests#eBUS interface#eBUS command closes the write side before waiting for the reply]]
    #[tokio::test]
    async fn ebusd_command_closes_the_write_side_before_waiting_for_the_reply() {
        let _guard = dhw_http_test_lock().lock().await;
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

    // @lat: [[tests#eBUS interface#Storage helper rejects unusable readings]]
    #[tokio::test]
    async fn storage_helper_rejects_unusable_readings() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c 700 HwcStorageTemp".to_string(),
            "47.25".to_string(),
        )]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;

        let temp = get_hwc_storage_temp().await;

        ebusd.await.expect("ebusd task");
        assert_eq!(temp, Some(StorageTemp(47.25)));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c 700 HwcStorageTemp".to_string()]
        );

        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c 700 HwcStorageTemp".to_string(),
            "not-a-number".to_string(),
        )]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;

        let temp = get_hwc_storage_temp().await;

        ebusd.await.expect("ebusd task");
        assert_eq!(temp, None);
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c 700 HwcStorageTemp".to_string()]
        );
    }

    // @lat: [[tests#eBUS interface#Charging helper treats either sfmode load or Status01 hwc as charging]]
    #[tokio::test]
    async fn charging_helper_treats_either_sfmode_load_or_status01_hwc_as_charging() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "auto".to_string()),
            (
                "read -f -c hmu Status01".to_string(),
                "50.0;37.5;8.0;55.0;49.0;hwc".to_string(),
            ),
        ]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;

        assert_eq!(read_charge_status().await, ChargeStatus::Active);

        ebusd.await.expect("ebusd task");
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &[
                "read -f -c 700 HwcSFMode".to_string(),
                "read -f -c hmu Status01".to_string(),
            ]
        );

        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "idle".to_string()),
            (
                "read -f -c hmu Status01".to_string(),
                "50.0;37.5;8.0;55.0;49.0;off".to_string(),
            ),
        ]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;

        assert_eq!(read_charge_status().await, ChargeStatus::Idle);

        ebusd.await.expect("ebusd task");
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &[
                "read -f -c 700 HwcSFMode".to_string(),
                "read -f -c hmu Status01".to_string(),
            ]
        );
    }

    // ── PostgreSQL write-row mapping ─────────────────────────────────

    // @lat: [[tests#PostgreSQL interface#Write row maps all dhw columns from state]]
    #[test]
    fn dhw_write_row_maps_all_dhw_columns_from_state() {
        let mut s = test_state();
        s.remaining = 134.5;
        s.current_t1 = 51.23;
        s.current_hwc = 47.89;
        s.effective_t1 = 49.67;
        s.charge_state = DhwChargeState::Full;
        s.crossover_achieved = true;

        let row = dhw_write_row(&s);

        assert_eq!(
            row,
            DhwWriteRow {
                remaining_litres: 134.5,
                model_version: 2,
                t1: 51.23,
                hwc_storage: 47.89,
                effective_t1: 49.67,
                charge_state: "full".to_string(),
                crossover: true,
                bottom_zone_hot: true,
            }
        );
    }

    // @lat: [[tests#PostgreSQL interface#Bottom zone hot threshold at thirty degrees]]
    #[test]
    fn bottom_zone_hot_threshold_at_thirty_degrees() {
        let mut s = test_state();

        s.current_hwc = 30.1;
        assert!(dhw_write_row(&s).bottom_zone_hot);

        s.current_hwc = 30.0;
        assert!(!dhw_write_row(&s).bottom_zone_hot);

        s.current_hwc = 20.0;
        assert!(!dhw_write_row(&s).bottom_zone_hot);
    }

    // @lat: [[tests#PostgreSQL interface#Charge state strings match dhw schema values]]
    #[test]
    fn dhw_write_row_encodes_all_charge_states_correctly() {
        let mut s = test_state();
        for (state, expected) in [
            (DhwChargeState::Full, "full"),
            (DhwChargeState::Partial, "partial"),
            (DhwChargeState::Standby, "standby"),
            (DhwChargeState::ChargingBelow, "charging_below"),
            (DhwChargeState::ChargingUniform, "charging_uniform"),
        ] {
            s.charge_state = state;
            let row = dhw_write_row(&s);
            assert_eq!(row.charge_state, expected, "wrong string for {state:?}");
        }
    }

    // @lat: [[tests#PostgreSQL interface#Query fallback returns zero defaults on transport failure]]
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

    // @lat: [[tests#PostgreSQL interface#Reconnecting reader returns zero defaults when connect fails]]
    #[tokio::test]
    async fn reconnecting_reader_returns_zero_defaults_when_connect_fails() {
        let pg = ReconnectingPg::new(unreachable_pg_config());

        let (value, timestamp) = pg
            .query_f64("SELECT dhw_t1, time FROM multical ORDER BY time DESC LIMIT 1")
            .await;

        assert_eq!(value, 0.0);
        assert_eq!(timestamp, "");
    }

    // @lat: [[tests#PostgreSQL interface#Reconnecting writer ignores connect failures before a session exists]]
    #[tokio::test]
    async fn reconnecting_writer_ignores_connect_failures_before_a_session_exists() {
        let pg = ReconnectingPg::new(unreachable_pg_config());
        let s = test_state();

        pg.write_dhw(&s).await;
    }

    // @lat: [[tests#PostgreSQL interface#DHW polling helpers query the intended columns and windows]]
    #[tokio::test]
    async fn dhw_polling_helpers_query_the_intended_columns_and_windows() {
        let fake_pg = Arc::new(
            FakePg::default()
                .with_query_result(
                    "SELECT volume, time FROM ( \
                         SELECT dhw_volume_v1::float8 AS volume, time FROM multical \
                         WHERE time >= now() - interval '1 hour' ORDER BY time DESC LIMIT 1 \
                     ) AS latest WHERE volume IS NOT NULL",
                    123.4,
                    "2026-01-01T00:00:00Z",
                )
                .with_query_result(CURRENT_T1_QUERY, 54.5, "2026-01-01T00:00:00Z")
                .with_query_result(
                    "SELECT dhw_flow, time FROM multical \
                     WHERE time >= now() - interval '5 minutes' \
                     ORDER BY time DESC LIMIT 1",
                    8.75,
                    "2026-01-01T00:00:00Z",
                ),
        );

        assert_eq!(
            get_current_volume(fake_pg.as_ref()).await,
            (123.4, "2026-01-01T00:00:00Z".to_string())
        );
        assert_eq!(
            get_current_t1(fake_pg.as_ref()).await,
            (54.5, "2026-01-01T00:00:00Z".to_string())
        );
        assert_eq!(
            get_current_dhw_flow(fake_pg.as_ref()).await,
            (8.75, "2026-01-01T00:00:00Z".to_string())
        );
        assert_eq!(
            fake_pg.recorded_queries(),
            vec![
                "SELECT volume, time FROM ( \
                     SELECT dhw_volume_v1::float8 AS volume, time FROM multical \
                     WHERE time >= now() - interval '1 hour' ORDER BY time DESC LIMIT 1 \
                 ) AS latest WHERE volume IS NOT NULL"
                    .to_string(),
                CURRENT_T1_QUERY.to_string(),
                "SELECT dhw_flow, time FROM multical \
                 WHERE time >= now() - interval '5 minutes' \
                 ORDER BY time DESC LIMIT 1"
                    .to_string(),
            ]
        );
    }

    // @lat: [[tests#PostgreSQL interface#DHW polling helpers default to zero when PostgreSQL returns no row]]
    #[tokio::test]
    async fn dhw_polling_helpers_default_to_zero_when_postgres_returns_no_row() {
        let fake_pg = FakePg::default();

        assert_eq!(get_current_volume(&fake_pg).await, (0.0, String::new()));
        assert_eq!(get_current_t1(&fake_pg).await, (0.0, String::new()));
        assert_eq!(get_current_dhw_flow(&fake_pg).await, (0.0, String::new()));
    }

    // @lat: [[tests#PostgreSQL interface#Latest Multical timestamp falls back to the last historical row]]
    #[tokio::test]
    async fn latest_multical_timestamp_falls_back_to_the_last_historical_row() {
        let fake_pg = FakePg::default().with_query_result(
            "SELECT dhw_volume_v1, time FROM multical \
             ORDER BY time DESC LIMIT 1",
            104089.99,
            "2026-04-16T10:08:50Z",
        );

        assert_eq!(
            get_latest_multical_timestamp(&fake_pg).await,
            "2026-04-16T10:08:50Z"
        );
    }

    // @lat: [[tests#PostgreSQL interface#Write failure does not stop the caller]]
    #[tokio::test]
    async fn write_failure_does_not_stop_the_caller() {
        // Dead PG client — connection has been dropped, every query fails
        let pg = dead_pg_client().await;
        let s = test_state();

        // This must return normally — not panic, not propagate an error
        write_dhw_to_pg(pg.as_ref(), &s).await;
    }

    // @lat: [[tests#PostgreSQL interface#Write to unreachable server does not stop the caller]]
    #[tokio::test]
    async fn write_to_unreachable_server_does_not_stop_the_caller() {
        // Dead PG client — simulates unreachable server
        let pg = dead_pg_client().await;
        let s = test_state();

        // This must return normally despite the transport error
        write_dhw_to_pg(pg.as_ref(), &s).await;
    }

    // ── Autoload bounds logic (pre-migration regression) ────────────

    // @lat: [[tests#DHW autoload#Autoload applies max of config and recommended when in sane range]]
    #[test]
    fn autoload_applies_max_when_in_sane_range() {
        // recommended > current → upgrade
        assert_eq!(apply_autoload(150.0, 177.0, 100.0, 250.0), Some(177.0));
        // recommended < current → keep current
        assert_eq!(apply_autoload(177.0, 150.0, 100.0, 250.0), Some(177.0));
        // recommended == current → no change
        assert_eq!(apply_autoload(177.0, 177.0, 100.0, 250.0), Some(177.0));
    }

    // @lat: [[tests#DHW autoload#Autoload rejects values outside sane bounds]]
    #[test]
    fn autoload_rejects_outside_sane_bounds() {
        // Too high
        assert_eq!(apply_autoload(177.0, 300.0, 100.0, 250.0), None);
        // Too low
        assert_eq!(apply_autoload(177.0, 50.0, 100.0, 250.0), None);
    }

    // @lat: [[tests#DHW autoload#Autoload accepts values at exact boundaries]]
    #[test]
    fn autoload_accepts_at_exact_boundaries() {
        // At min boundary
        assert_eq!(apply_autoload(80.0, 100.0, 100.0, 250.0), Some(100.0));
        // At max boundary
        assert_eq!(apply_autoload(177.0, 250.0, 100.0, 250.0), Some(250.0));
    }

    // ── Volume-at-reset reconstruction (pre-migration regression) ───

    // @lat: [[tests#DHW startup#Volume at reset reconstructs from drawn volume]]
    #[test]
    fn volume_at_reset_reconstructs_from_drawn_volume() {
        // 66L drawn from 177L full → volume_at_reset should be 66L before current reading
        assert_eq!(reconstruct_volume_at_reset(177.0, 111.0, 1000.0), 934.0);
    }

    // @lat: [[tests#DHW startup#Volume at reset at full capacity gives current volume]]
    #[test]
    fn volume_at_reset_at_full_capacity_gives_current_volume() {
        // remaining == full → nothing drawn → reset == current register
        assert_eq!(reconstruct_volume_at_reset(177.0, 177.0, 1000.0), 1000.0);
    }

    // @lat: [[tests#DHW startup#Volume at reset clamps negative drawn to zero]]
    #[test]
    fn volume_at_reset_clamps_negative_drawn_to_zero() {
        // remaining > full (shouldn't happen but defensive) → already_drawn clamped to 0
        assert_eq!(reconstruct_volume_at_reset(177.0, 200.0, 1000.0), 1000.0);
    }

    // @lat: [[tests#DHW startup#Startup recovery hydrates cached sensors and volume offset]]
    #[test]
    fn startup_recovery_hydrates_cached_sensors_and_volume_offset() {
        let mut s = test_state();
        s.full_litres = 177.0;
        s.remaining = 5.0;
        s.volume_at_reset = 0.0;
        s.charge_observation = ChargeObservation::Idle;
        s.current_t1 = 0.0;
        s.current_hwc = 0.0;
        s.effective_t1 = 0.0;
        s.t1_at_charge_end = 0.0;
        s.charge_state = DhwChargeState::Standby;

        apply_startup_recovery(&mut s, 111.0, 1000.0, false, 49.5, 46.0);

        assert_eq!(s.remaining, 111.0);
        assert_eq!(s.volume_at_reset, 934.0);
        assert_eq!(s.charge_observation, ChargeObservation::Idle);
        assert_eq!(s.current_t1, 49.5);
        assert_eq!(s.current_hwc, 46.0);
        assert_eq!(s.effective_t1, 49.5);
        assert_eq!(s.t1_at_charge_end, 49.5);
        assert_eq!(s.charge_state, DhwChargeState::Standby);
    }

    // @lat: [[tests#DHW startup#Restored litres respect the selected capacity]]
    #[test]
    fn startup_recovery_caps_persisted_litres_at_selected_capacity() {
        for (capacity, expected) in [(177.0, 177.0), (201.0, 201.0)] {
            let mut s = test_state();
            s.full_litres = capacity;
            s.remaining = 201.0;
            s.charge_observation = ChargeObservation::Startup(None);
            let tick = LiveDhwTick {
                hwc_now: Some(StorageTemp(45.0)),
                ..idle_without_storage(1000.0)
            };

            assert!(!apply_live_dhw_tick(&mut s, &test_cfg(), tick));
            assert_eq!(s.remaining, expected);
            assert_eq!(s.full_litres, capacity);
            assert_eq!(s.volume_at_reset, 1000.0);

            apply_live_dhw_tick(
                &mut s,
                &test_cfg(),
                LiveDhwTick {
                    volume_now: 1020.0,
                    ..tick
                },
            );
            assert_eq!(s.remaining, expected - 20.0);
        }
    }

    // @lat: [[tests#DHW startup#Full-capacity calibration preserves absolute litres]]
    #[test]
    fn calibration_restart_preserves_147_litres_until_verified_full_charge() {
        let mut old = test_state();
        old.full_litres = 177.0;
        old.remaining = 147.0;
        check_220_litre_recovery(dhw_write_row(&old).remaining_litres);
    }

    fn check_220_litre_recovery(saved_litres: f64) {
        let cfg = HubConfig::parse(include_str!("../z2m-hub.toml"))
            .unwrap()
            .dhw;
        assert_eq!(cfg.full_litres, 220.0);
        let mut s = test_state();
        s.full_litres = cfg.full_litres;
        s.remaining = saved_litres;
        s.charge_observation = ChargeObservation::Startup(None);
        s.charge_state = DhwChargeState::Standby;
        let idle = LiveDhwTick {
            t1_now: 45.0,
            hwc_now: Some(StorageTemp(41.0)),
            ..idle_without_storage(1000.0)
        };
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
        assert_eq!(
            (s.remaining, s.full_litres, s.volume_at_reset),
            (147.0, 220.0, 927.0)
        );
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
        let mut drawn = s.clone();
        assert!(apply_live_dhw_tick(
            &mut drawn,
            &cfg,
            LiveDhwTick {
                volume_now: 1010.0,
                ..idle
            }
        ));
        assert_eq!(drawn.remaining, 137.0);

        let active = LiveDhwTick {
            charge_status: ChargeStatus::Active,
            ..idle
        };
        apply_live_dhw_tick(&mut s, &cfg, active);
        apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                hwc_now: Some(StorageTemp(45.0)),
                ..active
            },
        );
        assert!(s.crossover_achieved);
        assert_eq!(s.remaining, 147.0);
        assert!(!apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Unknown,
                ..idle
            }
        ));
        assert_eq!(s.remaining, 147.0);
        assert!(apply_live_dhw_tick(&mut s, &cfg, idle));
        assert_eq!(s.remaining, 220.0);
        assert_eq!(s.charge_state, DhwChargeState::Full);
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
    }

    // @lat: [[tests#DHW startup#Full-capacity calibration preserves absolute litres]]
    #[test]
    fn calibration_unverified_charge_cannot_award_the_extra_litres() {
        for prior in [147.0_f64, 196.0] {
            for gap in [1.0, 1.5] {
                let mut s = test_state();
                let cfg = test_cfg();
                s.full_litres = 220.0;
                s.remaining = prior;
                s.charge_observation = ChargeObservation::Startup(None);
                let idle = LiveDhwTick {
                    t1_now: 45.0,
                    hwc_now: Some(StorageTemp(45.0 - gap)),
                    ..idle_without_storage(1000.0)
                };
                apply_live_dhw_tick(&mut s, &cfg, idle);
                apply_live_dhw_tick(
                    &mut s,
                    &cfg,
                    LiveDhwTick {
                        charge_status: ChargeStatus::Active,
                        ..idle
                    },
                );
                assert!(!s.crossover_achieved);
                assert!(apply_live_dhw_tick(&mut s, &cfg, idle));
                assert_eq!(s.remaining, prior.max(177.0));
                assert_eq!(s.charge_state, DhwChargeState::Partial);
                apply_live_dhw_tick(
                    &mut s,
                    &cfg,
                    LiveDhwTick {
                        volume_now: 1010.0,
                        ..idle
                    },
                );
                assert_eq!(s.remaining, prior.max(177.0) - 10.0);
            }
        }
    }

    // @lat: [[tests#DHW startup#Startup recovery while charging captures the charge start baseline]]
    #[test]
    fn startup_recovery_while_charging_captures_the_charge_start_baseline() {
        let mut s = test_state();
        s.t1_at_charge_start = 0.0;
        s.charge_state = DhwChargeState::Standby;

        apply_startup_recovery(&mut s, 90.0, 1200.0, true, 47.0, 43.0);

        assert_eq!(s.charge_observation, ChargeObservation::Charging);
        assert_eq!(s.t1_at_charge_start, 47.0);
        assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
    }

    // @lat: [[tests#DHW charge completion#Missing storage defers estimation]]
    #[tokio::test]
    async fn invalid_storage_cannot_change_crossover_completion_or_evidence() {
        let _guard = dhw_http_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());
        let failed_read = get_hwc_storage_temp().await; // connection refused by local eBUS fixture
        assert_eq!(failed_read, None);
        let cfg = test_cfg();
        for crossover in [false, true] {
            let mut s = state.dhw_state.lock().await;
            *s = test_state();
            s.charge_observation = ChargeObservation::Charging;
            s.crossover_achieved = crossover;
            let prior = if crossover {
                DhwChargeState::ChargingUniform
            } else {
                DhwChargeState::ChargingBelow
            };
            s.charge_state = prior;
            s.volume_at_reset = 900.0;
            let tick = LiveDhwTick {
                charge_status: ChargeStatus::Active,
                volume_now: 910.0,
                dhw_flow: 200.0,
                t1_now: 47.0,
                hwc_now: failed_read,
            };
            assert!(!apply_live_dhw_tick(&mut s, &cfg, tick));
            for raw in [
                "",
                "ERR: no data",
                "0",
                "-1",
                "NaN",
                "inf",
                "100",
                "131077",
                "2.15352e-41",
            ] {
                let storage = StorageTemp::parse(raw);
                assert_eq!(storage, None, "{raw}");
                let invalid = LiveDhwTick {
                    charge_status: ChargeStatus::Idle,
                    hwc_now: storage,
                    ..tick
                };
                assert!(!apply_live_dhw_tick(&mut s, &cfg, invalid));
                assert_eq!(s.crossover_achieved, crossover);
                assert_eq!(s.charge_state, prior);
                assert_eq!(s.remaining, 100.0);
                assert_eq!(s.volume_at_reset, 900.0);
                assert_eq!(s.current_hwc, 48.0);
                assert_eq!(s.hwc_at_charge_end, 48.0);
                assert_eq!(s.t1_at_charge_end, 50.0);
                assert!(s.charge_end_time.is_none());
                assert!(!s.drawing);
            }
            drop(s);
            let Json(view) = api_hot_water(State(state.clone())).await;
            assert_eq!(view["charge_state"], "unknown");
            assert!(view["hwc_storage"].is_null() && view["remaining_litres"].is_null());

            let mut s = state.dhw_state.lock().await;
            assert!(apply_live_dhw_tick(
                &mut s,
                &cfg,
                LiveDhwTick {
                    charge_status: ChargeStatus::Idle,
                    hwc_now: StorageTemp::parse(" 8.5 "),
                    dhw_flow: 0.0,
                    ..tick
                }
            ));
            assert!(!s.storage_unavailable);
            assert_eq!(s.hwc_at_charge_end, 8.5);
            assert_eq!(s.volume_at_reset, if crossover { 910.0 } else { 833.0 });
            assert_eq!(s.remaining, if crossover { s.full_litres } else { 100.0 });
        }
    }

    // @lat: [[tests#DHW charge completion#Missing storage defers estimation]]
    #[test]
    fn missing_storage_at_startup_and_between_charges_does_not_reuse_evidence() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Startup(None);
        let tick = LiveDhwTick {
            charge_status: ChargeStatus::Active,
            volume_now: 150.0,
            dhw_flow: 0.0,
            t1_now: 49.0,
            hwc_now: None,
        };
        assert!(!apply_live_dhw_tick(&mut s, &cfg, tick));
        assert!(matches!(
            s.charge_observation,
            ChargeObservation::Startup(_)
        ));
        assert_eq!(s.current_hwc, 48.0);
        let valid = LiveDhwTick {
            hwc_now: StorageTemp::parse("50"),
            ..tick
        };
        assert!(!apply_live_dhw_tick(&mut s, &cfg, valid));
        assert!(!matches!(
            s.charge_observation,
            ChargeObservation::Startup(_)
        ));
        apply_live_dhw_tick(&mut s, &cfg, valid);
        assert!(s.crossover_achieved);
        assert!(!apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                ..tick
            }
        ));
        assert!(!apply_live_dhw_tick(&mut s, &cfg, tick));
        // If the next usable reading arrives after this new charge also ends,
        // neither the old crossover nor an unobserved new completion counts.
        let mut missed = s.clone();
        let remaining = missed.remaining;
        let baseline = missed.volume_at_reset;
        assert!(!apply_live_dhw_tick(
            &mut missed,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: baseline,
                ..valid
            }
        ));
        assert_eq!(missed.charge_state, DhwChargeState::Standby);
        assert!(!missed.crossover_achieved);
        assert_eq!(missed.remaining, remaining);
        assert_eq!(missed.volume_at_reset, baseline);

        apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                hwc_now: StorageTemp::parse("12"),
                ..tick
            },
        );
        assert!(!s.crossover_achieved);
        assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
    }

    fn idle_without_storage(volume_now: f64) -> LiveDhwTick {
        LiveDhwTick {
            charge_status: ChargeStatus::Idle,
            volume_now,
            t1_now: 50.0,
            hwc_now: None,
            dhw_flow: 0.0,
        }
    }

    // @lat: [[tests#DHW charge completion#Missing storage defers estimation]]
    #[test]
    fn deferred_meter_charge_completion_counts_draw_since_confirmed_end() {
        for crossover in [true, false] {
            let mut s = tracked_crossover_state();
            s.crossover_achieved = crossover;
            let cfg = test_cfg();
            let end = idle_without_storage(1000.0);
            assert!(!apply_live_dhw_tick(&mut s, &cfg, end));
            assert!(!apply_live_dhw_tick(
                &mut s,
                &cfg,
                idle_without_storage(1030.0)
            ));
            let recovered = LiveDhwTick {
                hwc_now: Some(StorageTemp(45.0)), // sharp gap if no crossover
                ..idle_without_storage(1050.0)
            };
            assert!(apply_live_dhw_tick(&mut s, &cfg, recovered));
            assert_eq!(s.remaining, if crossover { 127.0 } else { 50.0 });
        }
    }

    // @lat: [[tests#DHW startup#Startup recovery hydrates cached sensors and volume offset]]
    #[test]
    fn deferred_meter_startup_counts_draw_since_first_fresh_read() {
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Startup(None);
        s.remaining = 150.0;
        let cfg = test_cfg();
        let ts = "2026-01-02T00:00:00Z";
        update_multical_status(&mut s, ts, "", ""); // fresh volume even without T1
        assert!(!apply_live_dhw_tick(
            &mut s,
            &cfg,
            idle_without_storage(1000.0)
        ));
        update_multical_status(&mut s, ts, ts, "");
        assert!(!apply_live_dhw_tick(
            &mut s,
            &cfg,
            idle_without_storage(1010.0)
        ));
        apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                hwc_now: Some(StorageTemp(45.0)),
                ..idle_without_storage(1020.0)
            },
        );
        assert_eq!(s.remaining, 130.0);
        assert_eq!(s.volume_at_reset, 973.0);
        assert!(
            s.pending_write,
            "checkpoint the deferred draw on the next usable tick"
        );
    }

    // @lat: [[tests#DHW charge completion#Missing storage defers estimation]]
    #[test]
    fn deferred_meter_missing_register_cannot_supply_a_baseline() {
        for startup in [false, true] {
            let mut s = tracked_crossover_state();
            if startup {
                s.charge_observation = ChargeObservation::Startup(None);
            }
            s.remaining = 150.0;
            let cfg = test_cfg();
            let ts = "2026-01-02T00:00:00Z";
            update_multical_status(&mut s, "", ts, "");
            assert!(!apply_live_dhw_tick(
                &mut s,
                &cfg,
                idle_without_storage(0.0)
            ));
            update_multical_status(&mut s, ts, ts, "");
            apply_live_dhw_tick(
                &mut s,
                &cfg,
                LiveDhwTick {
                    hwc_now: Some(StorageTemp(45.0)),
                    ..idle_without_storage(1050.0)
                },
            );
            assert_eq!(s.remaining, if startup { 150.0 } else { 177.0 });
        }
    }

    const CHARGE_PUMP_IDLE: &[u8] = b"50.0;37.5;8.0;55.0;49.0;off";
    const CHARGE_PUMP_ACTIVE: &[u8] = b"50.0;37.5;8.0;55.0;49.0;hwc";

    async fn read_charge_tick(replies: Option<[&'static [u8]; 2]>) -> LiveDhwTick {
        let fixture = if let Some([sfmode, status]) = replies {
            let commands = Arc::new(StdMutex::new(Vec::new()));
            let responses = Arc::new(std::collections::HashMap::from([
                ("read -f -c 700 HwcSFMode".to_string(), sfmode),
                ("read -f -c hmu Status01".to_string(), status),
            ]));
            let server = spawn_ebusd_test_server(responses, commands.clone()).await;
            Some((server, commands))
        } else {
            None // both local connections refused
        };

        let charge_status = read_charge_status().await;
        if let Some((server, commands)) = fixture {
            server.await.expect("charge status fixture");
            assert_eq!(
                commands.lock().unwrap().as_slice(),
                ["read -f -c 700 HwcSFMode", "read -f -c hmu Status01"]
            );
        }
        LiveDhwTick {
            charge_status,
            volume_now: 1020.0,
            t1_now: 47.0,
            hwc_now: Some(StorageTemp(46.0)),
            dhw_flow: 0.0,
        }
    }

    fn tracked_crossover_state() -> DhwState {
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Charging;
        s.charge_state = DhwChargeState::ChargingUniform;
        s.crossover_achieved = true;
        s.volume_at_reset = 1000.0;
        s.t1_at_charge_start = 50.0;
        s
    }

    // @lat: [[tests#DHW loop orchestration#Unknown charge status holds the estimate]]
    #[tokio::test]
    async fn charge_status_read_failure_holds_tracked_charge() {
        let _guard = dhw_http_test_lock().lock().await;
        let mut s = tracked_crossover_state();
        let before = dhw_write_row(&s);
        let tick = read_charge_tick(None).await;
        assert!(
            !apply_live_dhw_tick(&mut s, &test_cfg(), tick),
            "status connection failures must not complete or persist a charge"
        );
        assert_eq!(s.charge_observation, ChargeObservation::Charging);
        assert_eq!(s.volume_at_reset, 1000.0);
        assert!(s.charge_end_time.is_none());
        // Storage remains visible as separately measured telemetry.
        assert_eq!(s.current_hwc, 46.0);
        assert_eq!(
            dhw_write_row(&s),
            DhwWriteRow {
                hwc_storage: 46.0,
                ..before
            }
        );
    }

    // @lat: [[tests#DHW loop orchestration#Unknown charge status holds the estimate]]
    #[tokio::test]
    async fn charge_status_malformed_or_partial_reads_do_not_establish_idle() {
        let _guard = dhw_http_test_lock().lock().await;
        let cfg = test_cfg();
        for replies in [
            [b"ERR: no data" as &[u8], CHARGE_PUMP_IDLE],
            [b"auto", b"50.0;37.5;8.0;55.0;49.0;unexpected"],
            [b"auto", b"ERR: no data;off"],
            [b"auto", b"50.0;bad;8.0;55.0;49.0;off"],
            [b"auto", b"50.0;37.5;8.0;55.0;49.0;off;extra"],
            [b"auto", b"ERR: no data;hwc"],
            [b"auto", b"\xff"],
            [b"\xff", CHARGE_PUMP_IDLE],
            [b"", b""],
        ] {
            let state = test_app_state(dead_test_pg());
            let tick = read_charge_tick(Some(replies)).await;
            {
                let mut s = state.dhw_state.lock().await;
                *s = tracked_crossover_state();
                assert!(
                    !apply_live_dhw_tick(&mut s, &cfg, tick),
                    "unusable charge status must not trigger a write: {replies:?}"
                );
                assert_eq!(s.charge_observation, ChargeObservation::Charging);
                assert_eq!(s.volume_at_reset, 1000.0);
            }
            let Json(view) = api_hot_water(State(state)).await;
            assert_eq!(view["charge_state"], "unknown", "{replies:?}");
            assert_eq!(view["charge_status_unavailable"], true);
            assert_eq!(view["multical_stale"], false);
            assert_eq!(view["storage_unavailable"], false);
            assert_eq!(view["hwc_storage"], 46.0);
            for field in [
                "remaining_litres",
                "effective_t1",
                "t1",
                "crossover_achieved",
            ] {
                assert_eq!(view.get(field), Some(&serde_json::Value::Null), "{field}");
            }
        }
    }

    // @lat: [[tests#DHW loop orchestration#Either valid positive status establishes charging]]
    #[tokio::test]
    async fn charge_status_either_valid_positive_updates_charge_tracking() {
        let _guard = dhw_http_test_lock().lock().await;
        let cfg = test_cfg();
        for replies in [
            [b"load" as &[u8], b"ERR: no data"],
            [b"load", b"\xff"],
            [b"ERR: no data", CHARGE_PUMP_ACTIVE],
            [b"\xff", b"50.0;37.5;-;-;-;hwc"],
        ] {
            let mut s = test_state();
            let tick = read_charge_tick(Some(replies)).await;
            s.volume_at_reset = tick.volume_now;
            assert!(!apply_live_dhw_tick(&mut s, &cfg, tick));
            assert_eq!(s.charge_observation, ChargeObservation::Charging);
            assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
            assert_eq!(s.t1_at_charge_start, tick.t1_now);
        }
    }

    // @lat: [[tests#DHW loop orchestration#Charge tracking recovers after an unknown status]]
    #[tokio::test]
    async fn charge_status_recovers_on_fresh_meter_without_restarting_active_charge() {
        let _guard = dhw_http_test_lock().lock().await;
        let cfg = test_cfg();
        let mut s = tracked_crossover_state();
        update_multical_status(&mut s, "", "", "");
        assert!(!apply_live_dhw_tick(
            &mut s,
            &cfg,
            read_charge_tick(None).await
        ));

        let timestamp = "2026-01-02T00:00:00Z";
        update_multical_status(&mut s, timestamp, timestamp, timestamp);
        let active = read_charge_tick(Some([b"auto", CHARGE_PUMP_ACTIVE])).await;
        s.volume_at_reset = active.volume_now;
        assert!(!apply_live_dhw_tick(&mut s, &cfg, active));
        assert_eq!(
            s.t1_at_charge_start, 50.0,
            "must not restart the tracked charge"
        );
        assert!(s.crossover_achieved);
        assert_eq!(s.charge_state, DhwChargeState::ChargingUniform);

        let idle = read_charge_tick(Some([b"auto", CHARGE_PUMP_IDLE])).await;
        assert!(apply_live_dhw_tick(&mut s, &cfg, idle));
        assert_eq!(s.remaining, s.full_litres);
        assert_eq!(s.charge_observation, ChargeObservation::Idle);
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
    }

    // @lat: [[tests#DHW loop orchestration#Charge tracking recovers after an unknown status]]
    #[tokio::test]
    async fn charge_status_recovery_waits_for_missing_meter_without_consuming_pending_end() {
        let _guard = dhw_http_test_lock().lock().await;
        let cfg = test_cfg();
        let mut s = tracked_crossover_state();
        let idle = read_charge_tick(Some([b"auto", CHARGE_PUMP_IDLE])).await;
        let timestamp = "2026-01-02T00:00:00Z";
        update_multical_status(&mut s, "", timestamp, "");
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
        assert!(matches!(
            s.charge_observation,
            ChargeObservation::EndPending(_)
        ));

        update_multical_status(&mut s, timestamp, timestamp, "");
        let unknown = read_charge_tick(Some([b"ERR: no data", CHARGE_PUMP_IDLE])).await;
        assert!(
            !apply_live_dhw_tick(&mut s, &cfg, unknown),
            "fresh meter data alone must not consume a pending completion"
        );
        assert!(matches!(
            s.charge_observation,
            ChargeObservation::EndPending(_)
        ));

        update_multical_status(&mut s, timestamp, "", "");
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
        assert!(matches!(
            s.charge_observation,
            ChargeObservation::EndPending(_)
        ));
        assert_eq!(s.volume_at_reset, 1000.0);
        assert!(s.charge_end_time.is_none());

        update_multical_status(&mut s, timestamp, timestamp, "");
        assert!(apply_live_dhw_tick(&mut s, &cfg, idle));
        assert_eq!(s.remaining, s.full_litres);
        assert_eq!(s.volume_at_reset, idle.volume_now);
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
    }

    // @lat: [[tests#DHW loop orchestration#Multical freshness is independent of charge status]]
    #[tokio::test]
    async fn charge_status_unknown_does_not_mask_stale_meter_or_refresh_model() {
        let _guard = dhw_http_test_lock().lock().await;
        let cfg = test_cfg();
        let state = test_app_state(dead_test_pg());
        let timestamp = "2026-01-02T00:00:00Z";
        let tick = read_charge_tick(None).await;
        {
            let mut s = state.dhw_state.lock().await;
            *s = tracked_crossover_state();
            update_multical_status(&mut s, "", "", timestamp);
            assert!(!apply_live_dhw_tick(&mut s, &cfg, tick));
            assert_eq!(
                s.charge_observation,
                ChargeObservation::Charging,
                "unknown status must not invent an end while Multical is stale"
            );
            assert_eq!(s.volume_at_reset, 1000.0);
        }
        let Json(view) = api_hot_water(State(state)).await;
        assert_eq!(view["charge_state"], "unknown");
        assert_eq!(view["charge_status_unavailable"], true);
        assert_eq!(view["multical_stale"], true);
        assert_eq!(view["timestamp"], "2026-01-02T00:00:00+00:00");
        assert_eq!(view["hwc_storage"], 46.0);
        assert!(view["remaining_litres"].is_null());
    }

    // @lat: [[tests#DHW startup#Unknown charge status defers startup recovery]]
    #[tokio::test]
    async fn charge_status_unknown_defers_startup_recovery() {
        let _guard = dhw_http_test_lock().lock().await;
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Startup(None);
        assert!(!apply_live_dhw_tick(
            &mut s,
            &cfg,
            read_charge_tick(None).await
        ));
        assert!(
            matches!(s.charge_observation, ChargeObservation::Startup(_)),
            "charge status is required at startup"
        );
        assert_eq!(s.volume_at_reset, 0.0);
        let idle = read_charge_tick(Some([b"idle", b"50.0;37.5;-;-;-;overrun"])).await;
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
        assert!(!matches!(
            s.charge_observation,
            ChargeObservation::Startup(_)
        ));
        assert_eq!(s.volume_at_reset, 943.0);
        assert_eq!(s.charge_observation, ChargeObservation::Idle);
    }

    // @lat: [[tests#DHW loop orchestration#Charge start captures T1 baseline and resets crossover tracking]]
    #[test]
    fn live_tick_charge_start_captures_t1_baseline_and_resets_crossover_tracking() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Idle;
        s.crossover_achieved = true;
        s.charge_state = DhwChargeState::Standby;
        s.t1_at_charge_start = 0.0;
        s.volume_at_reset = 1000.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Active,
                volume_now: 1000.0,
                t1_now: 46.5,
                hwc_now: Some(StorageTemp(42.0)),
                dhw_flow: 0.0,
            },
        );

        assert!(!should_write);
        assert_eq!(s.t1_at_charge_start, 46.5);
        assert!(!s.crossover_achieved);
        assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
        assert_eq!(s.charge_observation, ChargeObservation::Charging);
    }

    // @lat: [[tests#DHW loop orchestration#Crossover at the charge start threshold promotes uniform charging]]
    #[test]
    fn live_tick_crossover_at_charge_start_threshold_promotes_uniform_charging() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Charging;
        s.crossover_achieved = false;
        s.charge_state = DhwChargeState::ChargingBelow;
        s.t1_at_charge_start = 45.0;
        s.volume_at_reset = 1000.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Active,
                volume_now: 1000.0,
                t1_now: 47.0,
                hwc_now: Some(StorageTemp(45.0)),
                dhw_flow: 0.0,
            },
        );

        assert!(!should_write);
        assert!(s.crossover_achieved);
        assert_eq!(s.charge_state, DhwChargeState::ChargingUniform);
        assert_eq!(s.charge_observation, ChargeObservation::Charging);
    }

    // @lat: [[tests#DHW loop orchestration#Achieved crossover stays uniform for the rest of the charge]]
    #[test]
    fn live_tick_achieved_crossover_stays_uniform_for_the_rest_of_the_charge() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Charging;
        s.crossover_achieved = true;
        s.charge_state = DhwChargeState::ChargingUniform;
        s.t1_at_charge_start = 45.0;
        s.volume_at_reset = 1000.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Active,
                volume_now: 1000.0,
                t1_now: 46.0,
                hwc_now: Some(StorageTemp(43.0)),
                dhw_flow: 0.0,
            },
        );

        assert!(!should_write);
        assert!(s.crossover_achieved);
        assert_eq!(s.charge_state, DhwChargeState::ChargingUniform);
        assert_eq!(s.charge_observation, ChargeObservation::Charging);
    }

    // @lat: [[tests#DHW loop orchestration#Steady charging without draw or completion does not request persistence]]
    #[test]
    fn live_tick_steady_charging_without_draw_or_completion_does_not_request_persistence() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Charging;
        s.crossover_achieved = false;
        s.charge_state = DhwChargeState::ChargingBelow;
        s.t1_at_charge_start = 45.0;
        s.volume_at_reset = 1000.0;
        s.remaining = 150.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Active,
                volume_now: 1000.0,
                t1_now: 46.5,
                hwc_now: Some(StorageTemp(44.0)),
                dhw_flow: 0.0,
            },
        );

        assert!(!should_write);
        assert_eq!(s.charge_observation, ChargeObservation::Charging);
        assert_eq!(s.charge_state, DhwChargeState::ChargingBelow);
        assert_eq!(s.remaining, 150.0);
        assert_eq!(s.volume_at_reset, 1000.0);
    }

    // @lat: [[tests#DHW loop orchestration#Charge end resets volume and requests a write]]
    #[test]
    fn live_tick_charge_end_resets_volume_and_requests_a_write() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.charge_observation = ChargeObservation::Charging;
        s.crossover_achieved = true;
        s.hwc_crash_detected = true;
        s.volume_at_reset = 900.0;
        s.charge_state = DhwChargeState::ChargingUniform;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: 1040.0,
                t1_now: 51.0,
                hwc_now: Some(StorageTemp(49.0)),
                dhw_flow: 0.0,
            },
        );

        assert!(should_write);
        assert_eq!(s.remaining, s.full_litres);
        assert_eq!(s.volume_at_reset, 1040.0);
        assert!(!s.hwc_crash_detected);
        assert_eq!(s.charge_state, DhwChargeState::Full);
        assert_eq!(s.charge_observation, ChargeObservation::Idle);
    }

    // @lat: [[tests#DHW loop orchestration#Draw start snapshots temperatures and clears prior crash state]]
    #[test]
    fn live_tick_draw_start_snapshots_temperatures_and_clears_prior_crash_state() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.drawing = false;
        s.hwc_crash_detected = true;

        let volume_at_reset = s.volume_at_reset;
        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: volume_at_reset,
                t1_now: 48.5,
                hwc_now: Some(StorageTemp(44.5)),
                dhw_flow: cfg.draw_flow_min + 1.0,
            },
        );

        assert!(!should_write);
        assert!(s.drawing);
        assert_eq!(s.t1_pre_draw, 48.5);
        assert_eq!(s.hwc_pre_draw, 44.5);
        assert!(!s.hwc_crash_detected);
    }

    // @lat: [[tests#DHW loop orchestration#Draw flow at the exact threshold does not start a draw]]
    #[test]
    fn live_tick_draw_flow_at_exact_threshold_does_not_start_a_draw() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.drawing = false;
        s.hwc_crash_detected = true;
        s.charge_end_time = Some(Instant::now() - Duration::from_secs(3600));
        s.t1_at_charge_end = 50.0;
        s.effective_t1 = 50.0;

        let original_remaining = s.remaining;
        let original_t1_pre_draw = s.t1_pre_draw;
        let original_hwc_pre_draw = s.hwc_pre_draw;
        let volume_at_reset = s.volume_at_reset;
        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: volume_at_reset,
                t1_now: 48.5,
                hwc_now: Some(StorageTemp(44.5)),
                dhw_flow: cfg.draw_flow_min,
            },
        );

        assert!(!should_write);
        assert!(!s.drawing);
        assert!(s.hwc_crash_detected);
        assert_eq!(s.remaining, original_remaining);
        assert_eq!(s.t1_pre_draw, original_t1_pre_draw);
        assert_eq!(s.hwc_pre_draw, original_hwc_pre_draw);
        assert!(
            s.effective_t1 < 50.0,
            "standby decay should still run when not drawing"
        );
    }

    // @lat: [[tests#DHW loop orchestration#Draw start with volume advance requests a write]]
    #[test]
    fn live_tick_draw_start_with_volume_advance_requests_a_write() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.drawing = false;
        s.volume_at_reset = 1000.0;
        s.remaining = 177.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: 1012.0,
                t1_now: 48.5,
                hwc_now: Some(StorageTemp(44.5)),
                dhw_flow: cfg.draw_flow_min + 5.0,
            },
        );

        assert!(should_write);
        assert!(s.drawing);
        assert_eq!(s.t1_pre_draw, 48.5);
        assert_eq!(s.hwc_pre_draw, 44.5);
        assert!(s.remaining < 177.0);
    }

    // @lat: [[tests#DHW loop orchestration#Active draw skips standby decay]]
    #[test]
    fn live_tick_active_draw_skips_standby_decay() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.drawing = true;
        s.charge_end_time = Some(Instant::now() - Duration::from_secs(3 * 3600));
        s.t1_at_charge_end = 50.0;
        s.effective_t1 = 50.0;
        s.volume_at_reset = 1000.0;
        s.remaining = 150.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: 1005.0,
                t1_now: 49.0,
                hwc_now: Some(StorageTemp(46.0)),
                dhw_flow: cfg.draw_flow_min + 10.0,
            },
        );

        assert!(should_write);
        assert!(s.drawing);
        assert_eq!(s.effective_t1, 50.0);
    }

    // @lat: [[tests#DHW loop orchestration#Draw writes stop at a flat register]]
    #[test]
    fn draw_write_stops_after_end_and_resumes_on_next_meter_step() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = s.full_litres;
        s.charge_observation = ChargeObservation::Startup(None);
        let idle = LiveDhwTick {
            hwc_now: Some(StorageTemp(45.0)),
            ..idle_without_storage(1000.0)
        };
        assert!(!apply_live_dhw_tick(&mut s, &cfg, idle));
        let draw = LiveDhwTick {
            volume_now: 1020.0,
            dhw_flow: cfg.draw_flow_min + 5.0,
            ..idle
        };
        assert!(apply_live_dhw_tick(&mut s, &cfg, draw));
        assert_eq!(s.remaining, 157.0);
        let end = LiveDhwTick {
            dhw_flow: 0.0,
            ..draw
        };
        assert!(apply_live_dhw_tick(&mut s, &cfg, end), "record draw end");
        for _ in 0..3 {
            assert!(!apply_live_dhw_tick(&mut s, &cfg, end), "no idle rewrite");
        }
        assert!(apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                volume_now: 1030.0,
                ..end
            }
        ));
        assert_eq!(s.remaining, 147.0);
    }

    // @lat: [[tests#DHW loop orchestration#Draw writes stop at a flat register]]
    #[test]
    fn draw_write_skips_flat_meter_but_persists_new_thermal_cap() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.remaining = s.full_litres;
        s.volume_at_reset = 1000.0;
        let draw = LiveDhwTick {
            volume_now: 1010.0,
            dhw_flow: cfg.draw_flow_min + 5.0,
            hwc_now: Some(StorageTemp(45.0)),
            ..idle_without_storage(1010.0)
        };
        assert!(apply_live_dhw_tick(&mut s, &cfg, draw));
        let cooler = LiveDhwTick {
            t1_now: draw.t1_now - 1.0,
            ..draw
        };
        assert!(
            apply_live_dhw_tick(&mut s, &cfg, cooler),
            "persist draw cap before next meter step"
        );
        assert_eq!(s.remaining, 20.0);
        assert!(!apply_live_dhw_tick(&mut s, &cfg, cooler), "unchanged cap");
    }

    // @lat: [[tests#DHW loop orchestration#Draw writes stop at a flat register]]
    #[tokio::test]
    async fn draw_write_failure_retries_only_when_inputs_recover() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.volume_at_reset = 1000.0;
        let tick = LiveDhwTick {
            hwc_now: Some(StorageTemp(45.0)),
            ..idle_without_storage(1010.0)
        };
        apply_and_persist_dhw_tick(
            &mut s,
            &cfg,
            tick,
            &ReconnectingPg::new(unreachable_pg_config()),
        )
        .await;
        assert!(s.pending_write);
        let pg = FakePg::default();
        apply_and_persist_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                hwc_now: None,
                ..tick
            },
            &pg,
        )
        .await;
        assert!(s.pending_write, "do not write an unknown estimate");
        apply_and_persist_dhw_tick(&mut s, &cfg, tick, &pg).await;
        assert!(
            !s.pending_write,
            "successful retry clears the write request"
        );
        assert!(!apply_live_dhw_tick(&mut s, &cfg, tick));
    }

    // @lat: [[tests#DHW loop orchestration#Draw end clears drawing and requests a write]]
    #[test]
    fn live_tick_draw_end_clears_drawing_and_requests_a_write() {
        let cfg = test_cfg();
        let mut s = test_state();
        s.drawing = true;
        s.volume_at_reset = 1000.0;
        s.remaining = 150.0;

        let should_write = apply_live_dhw_tick(
            &mut s,
            &cfg,
            LiveDhwTick {
                charge_status: ChargeStatus::Idle,
                volume_now: 1000.0,
                t1_now: 49.0,
                hwc_now: Some(StorageTemp(47.0)),
                dhw_flow: 0.0,
            },
        );

        assert!(should_write);
        assert!(!s.drawing);
    }

    // @lat: [[tests#Heating proxy#Heating proxy passes success JSON through unchanged]]
    #[test]
    fn heating_proxy_passes_success_json_through_unchanged() {
        let payload = serde_json::json!({"ok": true, "mode": "away"});

        let relayed = heating_proxy_json(Ok(payload.clone()), true);

        assert_eq!(relayed, payload);
    }

    // @lat: [[tests#Heating proxy#Heating mode style errors include ok false]]
    #[test]
    fn heating_proxy_mode_errors_include_ok_false() {
        let relayed = heating_proxy_json(Err("transport failed".to_string()), true);

        assert_eq!(
            relayed,
            serde_json::json!({"ok": false, "error": "transport failed"})
        );
    }

    // @lat: [[tests#Heating proxy#Heating status style errors omit ok false]]
    #[test]
    fn heating_proxy_status_errors_omit_ok_false() {
        let relayed = heating_proxy_json(Err("bad json".to_string()), false);

        assert_eq!(relayed, serde_json::json!({"error": "bad json"}));
    }

    // @lat: [[tests#Heating proxy#Heating status calls upstream status with GET]]
    #[tokio::test]
    async fn heating_status_calls_upstream_status_with_get() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_test_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_heating_status(State(state)).await;

        assert_eq!(resp, serde_json::json!({"ok": true, "status": "idle"}));
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("GET /status".to_string(), None)]
        );

        server.abort();
        let _ = server.await;
    }

    // @lat: [[tests#Heating proxy#Heating status invalid JSON keeps status error shape]]
    #[tokio::test]
    async fn heating_status_invalid_json_keeps_status_error_shape() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_invalid_json_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());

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
        let _guard = heating_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());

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

    // @lat: [[tests#Heating proxy#Heating mode and kill call their upstream POST endpoints]]
    #[tokio::test]
    async fn heating_mode_and_kill_call_their_upstream_post_endpoints() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_test_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());

        let Json(mode_resp) = api_heating_mode(
            State(state.clone()),
            axum::extract::Path("comfort".to_string()),
        )
        .await;
        let Json(kill_resp) = api_heating_kill(State(state)).await;

        assert_eq!(
            mode_resp,
            serde_json::json!({"ok": true, "mode": "comfort"})
        );
        assert_eq!(kill_resp, serde_json::json!({"ok": true, "killed": true}));
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[
                ("POST /mode/comfort".to_string(), None),
                ("POST /kill".to_string(), None),
            ]
        );

        server.abort();
        let _ = server.await;
    }

    // @lat: [[tests#Heating proxy#Heating away forwards request JSON body unchanged]]
    #[tokio::test]
    async fn heating_away_forwards_request_json_body_unchanged() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_test_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());
        let body = serde_json::json!({"until": "2026-04-11T18:30:00Z", "reason": "school run"});

        let Json(resp) = api_heating_away(State(state), Json(body.clone())).await;

        assert_eq!(
            resp,
            serde_json::json!({"ok": true, "until": "2026-04-11T18:30:00Z"})
        );
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("POST /mode/away".to_string(), Some(body))]
        );

        server.abort();
        let _ = server.await;
    }

    // @lat: [[tests#Heating proxy#Heating mode invalid JSON keeps ok false error shape]]
    #[tokio::test]
    async fn heating_mode_invalid_json_keeps_ok_false_error_shape() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_invalid_json_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) =
            api_heating_mode(State(state), axum::extract::Path("comfort".to_string())).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(
            resp["error"].as_str().is_some(),
            "mode error text missing: {resp}"
        );
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("POST /mode/comfort".to_string(), None)]
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn heating_mode_transport_failures_include_ok_false() {
        let _guard = heating_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) =
            api_heating_mode(State(state), axum::extract::Path("comfort".to_string())).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(
            resp["error"].as_str().is_some(),
            "mode transport error missing: {resp}"
        );
    }

    #[tokio::test]
    async fn heating_away_invalid_json_keeps_ok_false_error_shape() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_invalid_json_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());
        let body = serde_json::json!({"until": "2026-04-11T18:30:00Z", "reason": "school run"});

        let Json(resp) = api_heating_away(State(state), Json(body.clone())).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(
            resp["error"].as_str().is_some(),
            "away error text missing: {resp}"
        );
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("POST /mode/away".to_string(), Some(body))]
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn heating_away_transport_failures_include_ok_false() {
        let _guard = heating_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());
        let body = serde_json::json!({"until": "2026-04-11T18:30:00Z"});

        let Json(resp) = api_heating_away(State(state), Json(body)).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(
            resp["error"].as_str().is_some(),
            "away transport error missing: {resp}"
        );
    }

    #[tokio::test]
    async fn heating_kill_invalid_json_keeps_ok_false_error_shape() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_invalid_json_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_heating_kill(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(
            resp["error"].as_str().is_some(),
            "kill error text missing: {resp}"
        );
        assert_eq!(
            requests.lock().expect("recorded requests mutex").as_slice(),
            &[("POST /kill".to_string(), None)]
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn heating_kill_transport_failures_include_ok_false() {
        let _guard = heating_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_heating_kill(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(
            resp["error"].as_str().is_some(),
            "kill transport error missing: {resp}"
        );
    }

    // ── HTTP handler tests ───────────────────────────────────────────────

    // @lat: [[tests#HTTP API#Light toggle uses cached ON state to send OFF]]
    #[tokio::test]
    async fn light_toggle_uses_cached_on_state_to_send_off() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();
        {
            let mut zs = state.z2m_state.lock().await;
            zs.insert("hall".to_string(), serde_json::json!({"state": "ON"}));
        }

        let Json(resp) = api_light_toggle(
            State(state.clone()),
            axum::extract::Path("hall".to_string()),
        )
        .await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["light"], serde_json::json!("hall"));
        assert_eq!(resp["state"], serde_json::json!("OFF"));

        let msg = cmd_rx.try_recv().expect("toggle should publish a command");
        assert_eq!(msg.topic, "hall/set");
        assert_eq!(msg.payload, serde_json::json!({"state": "OFF"}));
    }

    // @lat: [[tests#HTTP API#Light toggle assumes OFF when cache is missing]]
    #[tokio::test]
    async fn light_toggle_assumes_off_when_cache_is_missing() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();

        let Json(resp) = api_light_toggle(
            State(state.clone()),
            axum::extract::Path("landing".to_string()),
        )
        .await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["light"], serde_json::json!("landing"));
        assert_eq!(resp["state"], serde_json::json!("ON"));

        let msg = cmd_rx.try_recv().expect("toggle should publish a command");
        assert_eq!(msg.topic, "landing/set");
        assert_eq!(msg.payload, serde_json::json!({"state": "ON"}));
    }

    // @lat: [[tests#HTTP API#Light toggle treats malformed cached state as OFF]]
    #[tokio::test]
    async fn light_toggle_treats_malformed_cached_state_as_off() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();
        {
            let mut zs = state.z2m_state.lock().await;
            zs.insert("landing".to_string(), serde_json::json!({"state": true}));
        }

        let Json(resp) = api_light_toggle(
            State(state.clone()),
            axum::extract::Path("landing".to_string()),
        )
        .await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["light"], serde_json::json!("landing"));
        assert_eq!(resp["state"], serde_json::json!("ON"));

        let msg = cmd_rx.try_recv().expect("toggle should publish a command");
        assert_eq!(msg.topic, "landing/set");
        assert_eq!(msg.payload, serde_json::json!({"state": "ON"}));
    }

    // @lat: [[tests#HTTP API#Unknown light commands fail without publishing Zigbee traffic]]
    #[tokio::test]
    async fn unknown_light_commands_fail_without_publishing() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();

        let Json(on_resp) = api_light_on(
            State(state.clone()),
            axum::extract::Path("kitchen".to_string()),
        )
        .await;
        assert_eq!(
            on_resp,
            serde_json::json!({"ok": false, "error": "unknown light"})
        );

        let Json(off_resp) = api_light_off(
            State(state.clone()),
            axum::extract::Path("kitchen".to_string()),
        )
        .await;
        assert_eq!(
            off_resp,
            serde_json::json!({"ok": false, "error": "unknown light"})
        );

        let Json(toggle_resp) = api_light_toggle(
            State(state.clone()),
            axum::extract::Path("kitchen".to_string()),
        )
        .await;
        assert_eq!(
            toggle_resp,
            serde_json::json!({"ok": false, "error": "unknown light"})
        );

        assert!(cmd_rx.try_recv().is_err());
    }

    // @lat: [[tests#HTTP API#Light on and off publish the requested state for known lights]]
    #[tokio::test]
    async fn light_on_and_off_publish_requested_state_for_known_lights() {
        let state = test_app_state(dead_test_pg());
        let mut cmd_rx = state.cmd_tx.subscribe();

        let Json(on_resp) = api_light_on(
            State(state.clone()),
            axum::extract::Path("hall".to_string()),
        )
        .await;
        assert_eq!(
            on_resp,
            serde_json::json!({"ok": true, "light": "hall", "state": "ON"})
        );
        let on_msg = cmd_rx
            .try_recv()
            .expect("light on should publish a command");
        assert_eq!(on_msg.topic, "hall/set");
        assert_eq!(on_msg.payload, serde_json::json!({"state": "ON"}));

        let Json(off_resp) = api_light_off(
            State(state.clone()),
            axum::extract::Path("top_landing".to_string()),
        )
        .await;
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

    // @lat: [[tests#HTTP API#Lights state reports missing cache entries as off]]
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

    // @lat: [[tests#HTTP API#Lights state treats malformed cached state as off]]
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

    // @lat: [[tests#HTTP API#Hot water endpoint returns the current DHW snapshot]]
    #[tokio::test]
    async fn hot_water_endpoint_returns_the_current_dhw_snapshot() {
        let state = test_app_state(dead_test_pg());
        {
            let mut dhw = state.dhw_state.lock().await;
            dhw.remaining = 91.5;
            dhw.full_litres = 177.0;
            dhw.effective_t1 = 47.25;
            dhw.current_t1 = 48.0;
            dhw.current_hwc = 43.5;
            dhw.charge_state = DhwChargeState::Partial;
            dhw.crossover_achieved = false;
            dhw.multical_stale = false;
            dhw.multical_timestamp = "2026-04-23T08:30:00Z".to_string();
        }

        let Json(resp) = api_hot_water(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["remaining_litres"], serde_json::json!(91.5));
        assert_eq!(resp["full_litres"], serde_json::json!(177.0));
        assert_eq!(resp["effective_t1"], serde_json::json!(47.25));
        assert_eq!(resp["charge_state"], serde_json::json!("partial"));
        assert_eq!(resp["crossover_achieved"], serde_json::json!(false));
        assert_eq!(resp["t1"], serde_json::json!(48.0));
        assert_eq!(resp["hwc_storage"], serde_json::json!(43.5));
        assert_eq!(resp["multical_stale"], serde_json::json!(false));
        assert_eq!(resp["timestamp"], serde_json::json!("2026-04-23T08:30:00Z"));
    }

    // @lat: [[tests#HTTP API#Hot water endpoint marks Multical-backed values unknown when telemetry is stale]]
    #[tokio::test]
    async fn hot_water_endpoint_marks_multical_values_unknown_when_telemetry_is_stale() {
        let state = test_app_state(dead_test_pg());
        {
            let mut dhw = state.dhw_state.lock().await;
            dhw.remaining = 91.5;
            dhw.effective_t1 = 47.25;
            dhw.current_t1 = 48.0;
            dhw.current_hwc = 25.5;
            dhw.charge_state = DhwChargeState::Partial;
            dhw.crossover_achieved = true;
            dhw.multical_stale = true;
            dhw.multical_timestamp = "2026-04-16T10:08:50Z".to_string();
        }

        let Json(resp) = api_hot_water(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["remaining_litres"], serde_json::Value::Null);
        assert_eq!(resp["effective_t1"], serde_json::Value::Null);
        assert_eq!(resp["t1"], serde_json::Value::Null);
        assert_eq!(resp["crossover_achieved"], serde_json::Value::Null);
        assert_eq!(resp["charge_state"], serde_json::json!("unknown"));
        assert_eq!(resp["hwc_storage"], serde_json::json!(25.5));
        assert_eq!(resp["multical_stale"], serde_json::json!(true));
        assert_eq!(resp["timestamp"], serde_json::json!("2026-04-16T10:08:50Z"));
    }

    // @lat: [[tests#HTTP API#DHW boost returns ok true only for done]]
    #[tokio::test]
    async fn dhw_boost_returns_ok_true_only_for_done() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "write -c 700 HwcSFMode load".to_string(),
            "done".to_string(),
        )]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_dhw_boost(State(state)).await;

        assert_eq!(resp, serde_json::json!({"ok": true}));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["write -c 700 HwcSFMode load".to_string()]
        );

        let _ = ebusd.await;
    }

    // @lat: [[tests#HTTP API#DHW boost unexpected replies include ok false and the reply text]]
    #[tokio::test]
    async fn dhw_boost_unexpected_replies_include_ok_false_and_reply_text() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "write -c 700 HwcSFMode load".to_string(),
            "busy".to_string(),
        )]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_dhw_boost(State(state)).await;

        assert_eq!(resp, serde_json::json!({"ok": false, "error": "busy"}));
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["write -c 700 HwcSFMode load".to_string()]
        );

        let _ = ebusd.await;
    }

    // @lat: [[tests#HTTP API#DHW boost transport failures include ok false and error text]]
    #[tokio::test]
    async fn dhw_boost_transport_failures_include_ok_false_and_error_text() {
        let _guard = dhw_http_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_dhw_boost(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(false));
        assert!(resp["error"].as_str().is_some_and(|s| !s.is_empty()));
    }

    // @lat: [[tests#HTTP API#DHW status combines ebusd and database readings into one snapshot]]
    #[tokio::test]
    async fn dhw_status_combines_ebusd_and_db_readings_into_one_snapshot() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([
            ("read -f -c 700 HwcSFMode".to_string(), "load".to_string()),
            (
                "read -f -c hmu Status01".to_string(),
                "55.0;38.5;10.0;60.0;48.2;off".to_string(),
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
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;
        let pg = Arc::new(FakePg::default().with_query_result(
            CURRENT_T1_QUERY,
            12.75,
            "2026-04-11T11:15:00Z",
        ));
        let state = test_app_state(pg);

        let Json(resp) = api_dhw_status(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["charging"], serde_json::json!(true));
        assert_eq!(resp["sfmode"], serde_json::json!("load"));
        assert_eq!(resp["t1_hot"], serde_json::json!(12.75));
        assert_eq!(resp["cylinder_temp"], serde_json::json!(47.25));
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

        let _ = ebusd.await;
    }

    // @lat: [[tests#HTTP API#DHW status falls back to safe defaults when upstream reads fail]]
    #[tokio::test]
    async fn dhw_status_falls_back_to_safe_defaults_when_upstream_reads_fail() {
        let _guard = dhw_http_test_lock().lock().await;
        let state = test_app_state(dead_test_pg());

        let Json(resp) = api_dhw_status(State(state)).await;

        assert_eq!(
            resp,
            serde_json::json!({
                "ok": true,
                "charging": false,
                "sfmode": "",
                "t1_hot": null,
                "cylinder_temp": null,
                "return_temp": 0.0,
                "target_temp": 0.0,
            })
        );
    }

    // @lat: [[tests#HTTP API#DHW status malformed numeric replies default only the affected fields]]
    #[tokio::test]
    async fn dhw_status_malformed_numeric_replies_default_only_the_affected_fields() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([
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
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;
        let pg = Arc::new(FakePg::default().with_query_result(
            CURRENT_T1_QUERY,
            12.75,
            "2026-04-11T11:15:00Z",
        ));
        let state = test_app_state(pg);

        let Json(resp) = api_dhw_status(State(state)).await;

        assert_eq!(resp["ok"], serde_json::json!(true));
        assert_eq!(resp["charging"], serde_json::json!(false));
        assert_eq!(resp["sfmode"], serde_json::json!("auto"));
        assert_eq!(resp["t1_hot"], serde_json::json!(12.75));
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

        let _ = ebusd.await;
    }

    // ── Motion automation tests ─────────────────────────────────────────

    // @lat: [[tests#Zigbee stream recovery#Quiet and stalled connected peers]]
    #[tokio::test]
    async fn quiet_z2m_session_probes_and_reconnects_only_without_fresh_events() {
        use tokio::net::{TcpListener, TcpStream};
        use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

        // Use real loopback I/O but advance only the session deadlines in virtual time.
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
        // Pong orders all preceding frames before the next clock advance.
        async fn sync_peer(peer: &mut WebSocketStream<TcpStream>) {
            peer.send(Message::Ping(vec![1].into())).await.unwrap();
            assert!(matches!(peer.next().await, Some(Ok(Message::Pong(_)))));
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api", listener.local_addr().unwrap());
        let (tx, _) = broadcast::channel(8);
        let cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let controller = tokio::spawn(async move {
            z2m_connection_loop(&url, test_automation_state(), tx, cache).await;
        });

        // Timeouts around I/O run on real time (not across virtual clock jumps).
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
        // A stale original deadline would send a probe before this Pong.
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
        // No bridge events, despite a connected peer and working control frames.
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

    // @lat: [[tests#HTTP API#Retained slashless Zigbee topics are cached for dashboard decisions]]
    #[tokio::test]
    async fn slashless_non_bridge_topics_are_cached_for_dashboard_decisions() {
        let state = test_automation_state();
        let (cmd_tx, _cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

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

    // @lat: [[tests#HTTP API#Bridge and nested Zigbee topics are not cached as device state]]
    #[tokio::test]
    async fn bridge_and_nested_topics_are_not_cached_as_device_state() {
        let state = test_automation_state();
        let (cmd_tx, _cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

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

    // @lat: [[tests#HTTP API#Retained slashless Zigbee topics overwrite older cached state]]
    #[tokio::test]
    async fn slashless_non_bridge_topics_overwrite_older_cached_state() {
        let state = test_automation_state();
        let (cmd_tx, _cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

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

    // @lat: [[tests#HTTP API#Malformed Zigbee JSON leaves cached state unchanged]]
    #[tokio::test]
    async fn malformed_zigbee_json_leaves_cached_state_unchanged() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::from([(
            "top_landing".to_string(),
            serde_json::json!({"state": "ON", "brightness": 180}),
        )])));

        {
            let mut s = state.lock().await;
            s.suppressed_until = Some(tokio::time::Instant::now() + Duration::from_secs(30));
        }

        handle_z2m_message("not-json", &state, &cmd_tx, &z2m_state).await;

        assert!(cmd_rx.try_recv().is_err());
        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("top_landing"),
            Some(&serde_json::json!({"state": "ON", "brightness": 180}))
        );
        drop(zs);

        let s = state.lock().await;
        assert!(s.suppressed_until.is_some());
        assert!(s.lights_off_at.is_none());
        assert!(s.illuminance.is_empty());
    }

    // @lat: [[tests#Motion lighting automation#Dark motion turns on both motion lights and arms the timer]]
    #[tokio::test]
    async fn dark_motion_turns_on_both_motion_lights_and_arms_timer() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"hall_motion","payload":{"occupancy":true,"illuminance":10.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        let first = cmd_rx.try_recv().expect("first ON command");
        let second = cmd_rx.try_recv().expect("second ON command");
        assert_eq!(first.topic, "landing/set");
        assert_eq!(first.payload, serde_json::json!({"state": "ON"}));
        assert_eq!(second.topic, "hall/set");
        assert_eq!(second.payload, serde_json::json!({"state": "ON"}));
        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_some());
        assert_eq!(s.illuminance.get("hall_motion"), Some(&10.0));
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("hall_motion"),
            Some(&serde_json::json!({"occupancy": true, "illuminance": 10.0}))
        );
    }

    // @lat: [[tests#Motion lighting automation#Motion at the darkness threshold still triggers the lights]]
    #[tokio::test]
    async fn motion_at_darkness_threshold_still_triggers_lights() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":true,"illuminance":15.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert_eq!(
            cmd_rx.try_recv().expect("first ON command").topic,
            "landing/set"
        );
        assert_eq!(
            cmd_rx.try_recv().expect("second ON command").topic,
            "hall/set"
        );
        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_some());
        assert_eq!(s.illuminance.get("landing_motion"), Some(&15.0));
    }

    // @lat: [[tests#Motion lighting automation#Motion during an active timer refreshes the deadline]]
    #[tokio::test]
    async fn active_timer_motion_refreshes_the_deadline_without_duplicate_on_commands() {
        let state = test_automation_state();
        let previous_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(previous_deadline);
            s.illuminance.insert("landing_motion".to_string(), 10.0);
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":true,"illuminance":10.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        let refreshed_deadline = s.lights_off_at.expect("timer should stay armed");
        assert!(refreshed_deadline > previous_deadline);
    }

    // @lat: [[tests#Motion lighting automation#Bright motion only refreshes cached lux and does not switch lights]]
    #[tokio::test]
    async fn bright_motion_only_refreshes_cached_lux_and_does_not_switch_lights() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":true,"illuminance":30.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert_eq!(s.illuminance.get("landing_motion"), Some(&30.0));
    }

    // @lat: [[tests#Motion lighting automation#Occupancy false refreshes cached lux without switching lights]]
    #[tokio::test]
    async fn occupancy_false_refreshes_cached_lux_without_switching_lights() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":false,"illuminance":7.5}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert_eq!(s.illuminance.get("landing_motion"), Some(&7.5));
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("landing_motion"),
            Some(&serde_json::json!({"occupancy": false, "illuminance": 7.5}))
        );
    }

    // @lat: [[tests#Motion lighting automation#Illuminance-only reports refresh lux without switching lights]]
    #[tokio::test]
    async fn illuminance_only_reports_refresh_lux_without_switching_lights() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"hall_motion","payload":{"illuminance":11.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert_eq!(s.illuminance.get("hall_motion"), Some(&11.0));
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("hall_motion"),
            Some(&serde_json::json!({"illuminance": 11.0}))
        );
    }

    // @lat: [[tests#Motion lighting automation#Non boolean occupancy refreshes lux without switching lights]]
    #[tokio::test]
    async fn non_boolean_occupancy_refreshes_lux_without_switching_lights() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"hall_motion","payload":{"occupancy":"true","illuminance":2.5}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert_eq!(s.illuminance.get("hall_motion"), Some(&2.5));
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("hall_motion"),
            Some(&serde_json::json!({"occupancy": "true", "illuminance": 2.5}))
        );
    }

    // @lat: [[tests#Motion lighting automation#Active timer motion keeps the pre light lux sample]]
    #[tokio::test]
    async fn active_timer_motion_keeps_the_pre_light_lux_sample() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(tokio::time::Instant::now() + OFF_DELAY);
            s.illuminance.insert("landing_motion".to_string(), 9.0);
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":true,"illuminance":30.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_some());
        assert_eq!(s.illuminance.get("landing_motion"), Some(&9.0));
    }

    // @lat: [[tests#Motion lighting automation#Manual off cancels the timer and suppresses retriggering]]
    #[tokio::test]
    async fn manual_off_cancels_timer_and_suppresses_retriggering() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(tokio::time::Instant::now() + OFF_DELAY);
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"hall","payload":{"state":"OFF"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());
        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert!(s.suppressed_until.is_some());
    }

    // @lat: [[tests#Motion lighting automation#Early OFF after automation ON is ignored and retried]]
    #[tokio::test]
    async fn early_off_after_automation_on_is_ignored_and_retried() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(tokio::time::Instant::now() + OFF_DELAY);
            s.ignore_off_until.insert(
                "landing".to_string(),
                tokio::time::Instant::now() + OFF_REPORT_GRACE,
            );
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing","payload":{"state":"OFF"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        let retry = cmd_rx
            .try_recv()
            .expect("early OFF should trigger an ON retry");
        assert_eq!(retry.topic, "landing/set");
        assert_eq!(retry.payload, serde_json::json!({"state": "ON"}));

        let s = state.lock().await;
        assert!(s.lights_off_at.is_some());
        assert!(s.suppressed_until.is_none());
    }

    // @lat: [[tests#Motion lighting automation#Motion light off while timer is idle does not suppress automation]]
    #[tokio::test]
    async fn motion_light_off_while_timer_is_idle_does_not_suppress_automation() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"hall","payload":{"state":"OFF"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert!(s.suppressed_until.is_none());
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(zs.get("hall"), Some(&serde_json::json!({"state": "OFF"})));
    }

    // @lat: [[tests#Motion lighting automation#Non motion light off does not suppress automation]]
    #[tokio::test]
    async fn non_motion_light_off_does_not_suppress_automation() {
        let state = test_automation_state();
        let original_deadline = tokio::time::Instant::now() + OFF_DELAY;
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(original_deadline);
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"top_landing","payload":{"state":"OFF"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert_eq!(s.lights_off_at, Some(original_deadline));
        assert!(s.suppressed_until.is_none());
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(
            zs.get("top_landing"),
            Some(&serde_json::json!({"state": "OFF"}))
        );
    }

    // @lat: [[tests#Motion lighting automation#Motion light ON does not suppress automation]]
    #[tokio::test]
    async fn motion_light_on_does_not_suppress_automation() {
        let state = test_automation_state();
        let original_deadline = tokio::time::Instant::now() + OFF_DELAY;
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(original_deadline);
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"hall","payload":{"state":"ON"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert_eq!(s.lights_off_at, Some(original_deadline));
        assert!(s.suppressed_until.is_none());
        drop(s);

        let zs = z2m_state.lock().await;
        assert_eq!(zs.get("hall"), Some(&serde_json::json!({"state": "ON"})));
    }

    // @lat: [[tests#Motion lighting automation#Active suppression blocks dark motion retriggering]]
    #[tokio::test]
    async fn active_suppression_blocks_dark_motion_retriggering() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.suppressed_until = Some(tokio::time::Instant::now() + Duration::from_secs(60));
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":true,"illuminance":10.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.suppressed_until.is_some());
        assert!(s.lights_off_at.is_none());
    }

    // @lat: [[tests#Motion lighting automation#Expired suppression is cleared before a fresh dark motion trigger]]
    #[tokio::test]
    async fn expired_suppression_is_cleared_before_fresh_dark_motion_trigger() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.suppressed_until = Some(tokio::time::Instant::now() - Duration::from_secs(1));
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        handle_z2m_message(
            r#"{"topic":"landing_motion","payload":{"occupancy":true,"illuminance":10.0}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        assert_eq!(
            cmd_rx.try_recv().expect("first ON command").topic,
            "landing/set"
        );
        assert_eq!(
            cmd_rx.try_recv().expect("second ON command").topic,
            "hall/set"
        );

        let s = state.lock().await;
        assert!(s.suppressed_until.is_none());
        assert!(s.lights_off_at.is_some());
    }

    // @lat: [[tests#Motion lighting automation#Timer expiry at the exact deadline turns both lights off once]]
    #[tokio::test(start_paused = true)]
    async fn timer_expiry_at_the_exact_deadline_turns_both_lights_off_once() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);

        let timer_task = tokio::spawn(timer_loop(state.clone(), cmd_tx));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;

        assert_eq!(
            cmd_rx.try_recv().expect("first OFF command").topic,
            "landing/set"
        );
        assert_eq!(
            cmd_rx.try_recv().expect("second OFF command").topic,
            "hall/set"
        );
        assert!(cmd_rx.try_recv().is_err());

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert!(s.suppressed_until.is_none());
        drop(s);

        timer_task.abort();
        let _ = timer_task.await;
    }

    // @lat: [[tests#Motion lighting automation#Idle timer loop publishes nothing]]
    #[tokio::test(start_paused = true)]
    async fn idle_timer_loop_publishes_nothing() {
        let state = test_automation_state();
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);

        let timer_task = tokio::spawn(timer_loop(state.clone(), cmd_tx));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;

        assert!(cmd_rx.try_recv().is_err());
        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert!(s.suppressed_until.is_none());
        drop(s);

        timer_task.abort();
        let _ = timer_task.await;
    }

    // @lat: [[tests#Motion lighting automation#Timer expiry off does not create manual suppression]]
    #[tokio::test(start_paused = true)]
    async fn timer_expiry_off_does_not_create_manual_suppression() {
        let state = test_automation_state();
        {
            let mut s = state.lock().await;
            s.lights_off_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
        }
        let (cmd_tx, mut cmd_rx) = broadcast::channel(8);
        let z2m_state = Arc::new(Mutex::new(std::collections::HashMap::new()));

        let timer_task = tokio::spawn(timer_loop(state.clone(), cmd_tx.clone()));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;

        assert_eq!(
            cmd_rx.try_recv().expect("first OFF command").topic,
            "landing/set"
        );
        assert_eq!(
            cmd_rx.try_recv().expect("second OFF command").topic,
            "hall/set"
        );
        assert!(cmd_rx.try_recv().is_err());

        {
            let s = state.lock().await;
            assert!(s.lights_off_at.is_none());
            assert!(s.suppressed_until.is_none());
        }

        handle_z2m_message(
            r#"{"topic":"hall","payload":{"state":"OFF"}}"#,
            &state,
            &cmd_tx,
            &z2m_state,
        )
        .await;

        let s = state.lock().await;
        assert!(s.lights_off_at.is_none());
        assert!(s.suppressed_until.is_none());

        timer_task.abort();
        let _ = timer_task.await;
    }

    // ── Property tests ──────────────────────────────────────────────────

    mod prop {
        use super::*;
        use proptest::prelude::*;

        /// Config strategy with sane ranges
        fn arb_cfg() -> impl Strategy<Value = DhwConfig> {
            (
                100.0..300.0_f64, // full_litres
                0.1..1.0_f64,     // t1_decay_rate
                35.0..45.0_f64,   // reduced_t1
                2.0..10.0_f64,    // hwc_crash_threshold
                50.0..200.0_f64,  // vol_above_hwc
                50.0..200.0_f64,  // draw_flow_min
            )
                .prop_flat_map(|(full, decay, reduced, crash, vol, flow)| {
                    // gap_dissolved must be < gap_sharp
                    (0.5..5.0_f64).prop_flat_map(move |gap_d| {
                        ((gap_d + 0.1)..10.0_f64).prop_map(move |gap_s| DhwConfig {
                            full_litres: full,
                            t1_decay_rate: decay,
                            reduced_t1: reduced,
                            hwc_crash_threshold: crash,
                            vol_above_hwc: vol,
                            draw_flow_min: flow,
                            gap_sharp: gap_s,
                            gap_dissolved: gap_d,
                            full_litres_min: 160.0,
                            full_litres_max: 220.0,
                        })
                    })
                })
        }

        proptest! {
            /// Remaining is always bounded in [0, full_litres] after no-crossover charge
            // @lat: [[tests#DHW no crossover#Remaining stays within zero and full capacity]]
            #[test]
            fn no_crossover_remaining_bounded(
                cfg in arb_cfg(),
                prior_remaining in 0.0..300.0_f64,
                t1 in 30.0..60.0_f64,
                hwc in 20.0..60.0_f64,
            ) {
                let mut s = test_state();
                s.full_litres = cfg.full_litres;
                s.remaining = prior_remaining.min(cfg.full_litres);

                apply_no_crossover_charge(&mut s, &cfg, t1, hwc);

                prop_assert!(s.remaining >= 0.0,
                    "remaining {} < 0", s.remaining);
                prop_assert!(s.remaining <= cfg.full_litres,
                    "remaining {} > full {}", s.remaining, cfg.full_litres);
            }

            /// Monotonicity: increasing gap should never increase remaining
            /// (for same prior state and config)
            // @lat: [[tests#DHW no crossover#Larger temperature gaps never increase remaining litres]]
            #[test]
            fn no_crossover_monotonic_in_gap(
                cfg in arb_cfg(),
                prior_remaining in 0.0..300.0_f64,
                t1_base in 35.0..55.0_f64,
                hwc_hi in 30.0..50.0_f64,
            ) {
                // Two gaps: small gap (hwc close to t1) and large gap (hwc further from t1)
                let hwc_lo = hwc_hi - 2.0; // larger gap
                if hwc_lo < 0.0 || hwc_hi >= t1_base {
                    return Ok(());  // skip degenerate cases
                }

                let mut s1 = test_state();
                s1.full_litres = cfg.full_litres;
                s1.remaining = prior_remaining.min(cfg.full_litres);

                let mut s2 = test_state();
                s2.full_litres = cfg.full_litres;
                s2.remaining = prior_remaining.min(cfg.full_litres);

                apply_no_crossover_charge(&mut s1, &cfg, t1_base, hwc_hi); // small gap
                apply_no_crossover_charge(&mut s2, &cfg, t1_base, hwc_lo); // large gap

                prop_assert!(s1.remaining >= s2.remaining,
                    "small gap remaining {} < large gap remaining {} (gaps: {}, {})",
                    s1.remaining, s2.remaining,
                    t1_base - hwc_hi, t1_base - hwc_lo);
            }

            /// Autoload result is always >= current (capacity can only increase)
            // @lat: [[tests#DHW autoload#Autoload never decreases current capacity]]
            #[test]
            fn autoload_never_decreases_current(
                current in 50.0..300.0_f64,
                recommended in 50.0..300.0_f64,
                min in 50.0..150.0_f64,
                max_offset in 50.0..200.0_f64,
            ) {
                let max = min + max_offset;
                if let Some(result) = apply_autoload(current, recommended, min, max) {
                    prop_assert!(result >= current,
                        "autoload {} < current {}", result, current);
                }
            }

            /// Volume-at-reset increases monotonically with volume_now
            // @lat: [[tests#DHW startup#Volume at reset increases with register reading]]
            #[test]
            fn volume_at_reset_monotonic_in_volume(
                full in 100.0..300.0_f64,
                remaining in 0.0..300.0_f64,
                vol_a in 0.0..10000.0_f64,
                delta in 0.0..1000.0_f64,
            ) {
                let remaining = remaining.min(full);
                let vol_b = vol_a + delta;
                let reset_a = reconstruct_volume_at_reset(full, remaining, vol_a);
                let reset_b = reconstruct_volume_at_reset(full, remaining, vol_b);
                prop_assert!(reset_b >= reset_a,
                    "reset_b {} < reset_a {} for volumes {}, {}",
                    reset_b, reset_a, vol_a, vol_b);
            }

            /// Volume-at-reset increases monotonically with remaining (less drawn = higher reset)
            // @lat: [[tests#DHW startup#Volume at reset increases with remaining litres]]
            #[test]
            fn volume_at_reset_monotonic_in_remaining(
                full in 100.0..300.0_f64,
                rem_a in 0.0..300.0_f64,
                delta in 0.0..100.0_f64,
                volume in 0.0..10000.0_f64,
            ) {
                let rem_a = rem_a.min(full);
                let rem_b = (rem_a + delta).min(full);
                let reset_a = reconstruct_volume_at_reset(full, rem_a, volume);
                let reset_b = reconstruct_volume_at_reset(full, rem_b, volume);
                prop_assert!(reset_b >= reset_a,
                    "reset_b {} < reset_a {} for remaining {}, {}",
                    reset_b, reset_a, rem_a, rem_b);
            }

            /// Standby decay: effective_t1 never increases with time
            // @lat: [[tests#DHW standby decay#Effective top temperature never rises during standby]]
            #[test]
            fn standby_decay_t1_never_increases(
                cfg in arb_cfg(),
                t1_end in 40.0..55.0_f64,
                secs_elapsed in 0u64..200_000,
            ) {
                let mut s = test_state();
                s.t1_at_charge_end = t1_end;
                s.effective_t1 = t1_end;
                s.charge_end_time = Some(Instant::now() - Duration::from_secs(secs_elapsed));
                s.charge_state = DhwChargeState::Full;

                apply_standby_decay(&mut s, &cfg);

                prop_assert!(s.effective_t1 <= t1_end,
                    "effective_t1 {} > t1_at_charge_end {}", s.effective_t1, t1_end);
            }

            /// Draw tracking never increases remaining litres
            // @lat: [[tests#DHW draw tracking#Remaining never increases during a draw]]
            #[test]
            fn draw_tracking_remaining_never_increases(
                cfg in arb_cfg(),
                full in 100.0..300.0_f64,
                remaining in 0.0..300.0_f64,
                volume_at_reset in 0.0..10000.0_f64,
                volume_advance in 0.1..200.0_f64,
                t1_pre in 35.0..60.0_f64,
                t1_drop in -5.0..5.0_f64,
                hwc_pre in 30.0..55.0_f64,
                hwc_drop in -5.0..10.0_f64,
                drawing in proptest::bool::ANY,
                hwc_crash_detected in proptest::bool::ANY,
            ) {
                let mut cfg = cfg;
                cfg.full_litres = full;
                let remaining = remaining.min(full);

                let mut s = test_state();
                s.full_litres = full;
                s.remaining = remaining;
                s.volume_at_reset = volume_at_reset;
                s.drawing = drawing;
                s.t1_pre_draw = t1_pre;
                s.hwc_pre_draw = hwc_pre;
                s.hwc_crash_detected = hwc_crash_detected;

                let volume_now = volume_at_reset + volume_advance; // always > volume_at_reset
                let t1_now = (t1_pre - t1_drop).max(0.0);
                let hwc_now = (hwc_pre - hwc_drop).max(0.0);

                apply_draw_tracking(&mut s, &cfg, volume_now, t1_now, hwc_now);

                prop_assert!(s.remaining <= remaining,
                    "remaining increased: before={remaining} after={} (volume_advance={volume_advance:.1}, t1_drop={t1_drop:.2}, hwc_drop={hwc_drop:.2}, drawing={drawing})",
                    s.remaining);
            }
        }
    }

    // ── Real PostgreSQL integration tests ─────────────────────────────
    //
    // Never load the service config or credentials for integration tests.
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

    // Keep the real poll and row decoder on one connection so the TEMP table
    // shadows the fixture's seeded multical table without changing it.
    #[async_trait]
    impl PgAccess for tokio_postgres::Transaction<'_> {
        async fn query_f64(&self, query: &str) -> (f64, String) {
            query_pg_f64(self, query, &[]).await
        }
        async fn write_dhw(&self, s: &DhwState) -> bool {
            write_dhw_to_pg(self, s).await
        }
    }

    async fn check_volume_row_recovery(first: Option<f64>) {
        let mut client = real_pg_client().await;
        let pg = client.transaction().await.unwrap();
        pg.batch_execute(
            "CREATE TEMP TABLE multical (time timestamptz, dhw_volume_v1 float8);
            INSERT INTO multical VALUES (now() - interval '2 minutes', 0)",
        )
        .await
        .unwrap();
        pg.execute(
            "INSERT INTO multical VALUES (now() - interval '1 minute', $1)",
            &[&first],
        )
        .await
        .unwrap();
        let (volume, first_ts) = get_current_volume(&pg).await;
        let t1_ts = chrono::Utc::now().to_rfc3339();
        let mut startup = test_state();
        startup.charge_observation = ChargeObservation::Startup(None);
        startup.remaining = 150.0;
        let mut completion = tracked_crossover_state();
        for state in [&mut startup, &mut completion] {
            update_multical_status(state, &first_ts, &t1_ts, "");
            assert!(!apply_live_dhw_tick(
                state,
                &test_cfg(),
                idle_without_storage(volume)
            ));
        }
        pg.batch_execute("INSERT INTO multical VALUES (now(), 20)")
            .await
            .unwrap();
        let (volume, ts) = get_current_volume(&pg).await;
        assert_eq!(volume, 20.0);
        assert!(!ts.is_empty());
        for state in [&mut startup, &mut completion] {
            update_multical_status(state, &ts, &ts, "");
            apply_live_dhw_tick(
                state,
                &test_cfg(),
                LiveDhwTick {
                    hwc_now: Some(StorageTemp(45.0)),
                    ..idle_without_storage(volume)
                },
            );
        }
        let draw = if first.is_some() { 20.0 } else { 0.0 };
        assert_eq!(startup.remaining, 150.0 - draw);
        assert_eq!(completion.remaining, completion.full_litres - draw);
        assert_eq!(!first_ts.is_empty(), first.is_some());
        pg.rollback().await.unwrap();
    }

    // @lat: [[tests#Real PostgreSQL integration#Volume row validity during deferred recovery]]
    #[tokio::test]
    #[ignore]
    async fn pg_null_volume_cannot_anchor_recovery() {
        check_volume_row_recovery(None).await;
    }

    // @lat: [[tests#Real PostgreSQL integration#Volume row validity during deferred recovery]]
    #[tokio::test]
    #[ignore]
    async fn pg_measured_zero_volume_can_anchor_recovery() {
        check_volume_row_recovery(Some(0.0)).await;
    }

    // @lat: [[tests#Real PostgreSQL integration#Volume row validity during deferred recovery]]
    #[tokio::test]
    #[ignore]
    async fn pg_undecodable_volume_is_unavailable() {
        let mut client = real_pg_client().await;
        let pg = client.transaction().await.unwrap();
        pg.batch_execute(
            "CREATE TEMP TABLE multical (time timestamptz, dhw_volume_v1 text);
            INSERT INTO multical VALUES (now(), 'no reading')",
        )
        .await
        .unwrap();
        assert_eq!(get_current_volume(&pg).await, (0.0, String::new()));
        pg.rollback().await.unwrap();
    }

    // @lat: [[tests#Real PostgreSQL integration#Latest hot outlet temperature must be usable]]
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
        pg.rollback().await.unwrap();
    }

    // @lat: [[tests#Real PostgreSQL integration#Row decoding returns f64 and timestamp string]]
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
        // If there's recent data, value should be a plausible temperature
        // and timestamp should be a non-empty RFC3339 string.
        // If no data in the last hour, both default to zero — still valid.
        assert!(
            value >= 0.0,
            "temperature must be non-negative, got {value}"
        );
        if value > 0.0 {
            assert!(!ts.is_empty(), "non-zero value must have a timestamp");
            assert!(value < 100.0, "temperature must be plausible, got {value}");
        }
    }

    // @lat: [[tests#Real PostgreSQL integration#INSERT includes explicit time column]]
    #[tokio::test]
    #[ignore]
    async fn pg_insert_includes_explicit_time_column() {
        let mut pg = real_pg_client().await;
        let tx = pg.transaction().await.expect("start transaction");

        let mut s = test_state();
        s.remaining = 111.111; // distinctive value to find our row inside this transaction
        write_dhw_to_pg(&tx, &s).await;

        // Find our specific row by its distinctive remaining value
        let row = tx
            .query_one(
                "SELECT time FROM dhw \
                 WHERE remaining_litres = 111.111 \
                 ORDER BY time DESC LIMIT 1",
                &[],
            )
            .await
            .expect("read back inserted row");

        let time: chrono::DateTime<chrono::Utc> = row.get(0);
        let age = chrono::Utc::now() - time;
        assert!(
            age.num_seconds() < 10,
            "inserted row must have a recent timestamp, age={age}"
        );

        tx.rollback().await.expect("rollback transaction");
    }

    // @lat: [[tests#Real PostgreSQL integration#INSERT column types match dhw table schema]]
    #[tokio::test]
    #[ignore]
    async fn pg_insert_column_types_match_schema() {
        let mut pg = real_pg_client().await;
        let tx = pg.transaction().await.expect("start transaction");

        let mut s = test_state();
        s.remaining = 122.222; // distinctive value to find our row inside this transaction
        write_dhw_to_pg(&tx, &s).await;

        // Find our specific row by its distinctive remaining value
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

        // Type assertions — these will panic if the column type doesn't match
        let _time: chrono::DateTime<chrono::Utc> = row.get(0);
        let remaining: f64 = row.get(1);
        let model_version: i32 = row.get(2);
        let t1: f64 = row.get(3);
        let hwc_storage: f64 = row.get(4);
        let effective_t1: f64 = row.get(5);
        let charge_state: String = row.get(6);
        let crossover: bool = row.get(7);
        let bottom_zone_hot: bool = row.get(8);

        assert!((remaining - 122.222).abs() < f64::EPSILON);
        assert_eq!(model_version, 2);
        assert!((t1 - s.current_t1).abs() < f64::EPSILON);
        assert!((hwc_storage - s.current_hwc).abs() < f64::EPSILON);
        assert!((effective_t1 - s.effective_t1).abs() < f64::EPSILON);
        assert_eq!(charge_state, s.charge_state.to_string());
        assert_eq!(crossover, s.crossover_achieved);
        assert_eq!(bottom_zone_hot, s.current_hwc > 30.0);

        tx.rollback().await.expect("rollback transaction");
    }

    // @lat: [[tests#DHW startup#Full-capacity calibration preserves absolute litres]]
    #[tokio::test]
    #[ignore]
    async fn pg_calibration_restores_saved_absolute_litres() {
        let mut pg = real_pg_client().await;
        let tx = pg.transaction().await.unwrap();
        let mut old = test_state();
        old.full_litres = 177.0;
        old.remaining = 147.0;
        assert!(write_dhw_to_pg(&tx, &old).await);
        let (litres, ts) = tx.query_f64(LAST_REMAINING_QUERY).await;
        assert!(!ts.is_empty());
        check_220_litre_recovery(litres);
        tx.rollback().await.unwrap();
    }

    // @lat: [[tests#Real PostgreSQL integration#Consecutive writes produce distinct rows]]
    #[tokio::test]
    #[ignore]
    async fn pg_consecutive_writes_produce_distinct_rows() {
        let mut pg = real_pg_client().await;
        let tx = pg.transaction().await.expect("start transaction");

        // Use distinctive values that no other test uses
        let mut s1 = test_state();
        s1.remaining = 133.331;
        write_dhw_to_pg(&tx, &s1).await;

        let mut s2 = test_state();
        s2.remaining = 133.332;
        write_dhw_to_pg(&tx, &s2).await;

        // Find both rows by their distinctive values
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

        let t1: chrono::DateTime<chrono::Utc> = rows[0].get(0);
        let t2: chrono::DateTime<chrono::Utc> = rows[rows.len() - 1].get(0);
        assert!(t2 >= t1, "second write must have equal or later timestamp");

        tx.rollback().await.expect("rollback transaction");
    }

    // @lat: [[tests#Real PostgreSQL integration#End-to-end read and write against seeded tables]]
    #[tokio::test]
    #[ignore]
    async fn pg_end_to_end_seeded_integration() {
        let mut pg = real_pg_client().await;
        let tx = pg.transaction().await.expect("start transaction");

        // Verify we can read from all three tables the service depends on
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

        // Write and read back — round-trip verification
        let mut s = test_state();
        s.remaining = 123.456;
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
}
