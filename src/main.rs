mod dhw_draw;
use dhw_draw::Balance;
mod dhw_gap;
mod dhw_hot;

use chrono::Utc;
use dhw_gap::{MeterSample, RestartRange, IO_TIMEOUT, POLL_PERIOD};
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
    /// Fully charged from qualified hot evidence.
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum ChargeObservation {
    Idle,
    Charging,
    // No trustworthy idle-to-active edge. An end from here cannot refill.
    UntrackedCharge,
}

#[derive(Debug, Clone, Copy)]
enum Quantity {
    Known(Balance),
    Range(RestartRange),
    Unknown,
}

impl Quantity {
    fn litres(self) -> Option<f64> {
        match self {
            Self::Known(b) => Some(b.litres()),
            _ => None,
        }
    }
}

/// DHW tracking state — physics-based model per dhw-cylinder-analysis.md
#[cfg_attr(test, derive(Clone))]
struct DhwState {
    /// Runtime full capacity (config value, possibly upgraded by database autoload)
    full_litres: f64,
    quantity: Quantity,
    // Phone history only, never a model/DB input. Time is the source meter sample.
    last_known: Option<(chrono::DateTime<Utc>, f64)>,
    last_sample: Option<MeterSample>,
    /// Last usable physical heat observation; short bus faults cannot refill or erase water.
    last_heat: Option<chrono::DateTime<Utc>>,
    /// Draw down from the first hot crossover even before the charge ends.
    full_candidate: Option<Balance>,
    /// Gap-only partial credit is unsupported when water left during the charge.
    charge_had_draw: bool,
    /// Persist a changed estimate or invalidation on the next write attempt.
    pending_write: bool,
    /// Measured lower-probe reference behind this draw-down, not a crossover flag.
    hot_reference_at: Option<chrono::DateTime<Utc>>,
    /// Whether the Multical-backed inputs needed for litre reporting are stale
    multical_stale: bool,
    /// Latest observed Multical timestamp from the PostgreSQL polling helpers
    multical_timestamp: String,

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

    let pg = Arc::new(ReconnectingPg::new(config.database.clone()));
    info!(
        "Configured PostgreSQL target at {}:{} (connect on demand)",
        config.database.host, config.database.port
    );

    let dhw_state = Arc::new(Mutex::new(DhwState {
        full_litres: config.dhw.full_litres,

        quantity: Quantity::Unknown,
        last_known: None,
        last_sample: None,
        last_heat: None,
        full_candidate: None,
        charge_had_draw: false,

        pending_write: false,
        hot_reference_at: None,
        multical_stale: true,
        multical_timestamp: String::new(),
        t1_at_charge_start: 0.0,
        crossover_achieved: false,
        t1_at_charge_end: 0.0,
        hwc_at_charge_end: 0.0,
        charge_end_time: None,
        effective_t1: 0.0,

        current_t1: 0.0,
        current_hwc: 0.0,
        charge_observation: ChargeObservation::UntrackedCharge,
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
            "/api/heating/feedback",
            axum::routing::post(api_heating_feedback),
        )
        .route(
            "/api/heating/action/{action}",
            axum::routing::post(api_heating_action),
        )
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

// A recorded estimate is display history, not a new meter sample or a restart baseline.
const PHONE_CHECKPOINT_QUERY: &str = "SELECT remaining_litres::float8, time FROM dhw
    WHERE time <= now() AND model_version IN (2,3,4) AND remaining_litres >= 0
    AND remaining_litres < 'Infinity'::float8 ORDER BY time DESC LIMIT 1";

async fn api_hot_water(State(state): State<AppState>) -> Json<serde_json::Value> {
    hot_water_snapshot(state, Utc::now()).await
}

async fn hot_water_snapshot(
    state: AppState,
    now: chrono::DateTime<Utc>,
) -> Json<serde_json::Value> {
    let dhw = state.dhw_state.lock().await;
    let multical_stale =
        dhw.multical_stale || dhw.last_sample.is_some_and(|sample| !sample.fresh_at(now));
    let inputs_unavailable =
        multical_stale || dhw.storage_unavailable || dhw.charge_status_unavailable;
    let estimate_unknown = multical_stale || dhw.quantity.litres().is_none();
    let range = match dhw.quantity {
        Quantity::Range(range) if !inputs_unavailable => Some(range.litres),
        _ => None,
    };
    let previous = dhw
        .last_known
        .filter(|(at, _)| {
            let age = now - *at;
            estimate_unknown
                && range.is_none()
                && age >= chrono::TimeDelta::zero()
                && age <= chrono::TimeDelta::minutes(30)
        })
        .map(|(at, litres)| serde_json::json!({"litres":litres,"sample_at":at.to_rfc3339()}));
    let need_checkpoint = estimate_unknown && range.is_none() && previous.is_none();
    let mut view = serde_json::json!({
        "last_known_estimate":previous,
        "remaining_litres": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.quantity.litres()) },
        "remaining_litres_range": range,
        "full_litres": dhw.full_litres,
        "hot_reference_at": dhw.hot_reference_at.filter(|_| !estimate_unknown).map(|at|at.to_rfc3339()),
        "effective_t1": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.effective_t1) },
        "charge_state": if estimate_unknown || inputs_unavailable { "unknown".to_string() } else { dhw.charge_state.to_string() },
        "crossover_achieved": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.crossover_achieved) },
        "t1": if estimate_unknown { serde_json::Value::Null } else { serde_json::json!(dhw.current_t1) },
        "charge_status_unavailable": dhw.charge_status_unavailable,
        "storage_unavailable": dhw.storage_unavailable,
        "hwc_storage": (!dhw.storage_unavailable).then_some(dhw.current_hwc),
        "multical_stale": multical_stale,
        "timestamp": if dhw.multical_timestamp.is_empty() { serde_json::Value::Null } else { serde_json::json!(dhw.multical_timestamp) },
        "ok": true
    });
    drop(dhw);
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

fn classify_charge_status(status: Option<&str>) -> ChargeStatus {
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
    match pump {
        Some("hwc") => ChargeStatus::Active,
        Some("off" | "on" | "overrun") => ChargeStatus::Idle,
        _ => ChargeStatus::Unknown,
    }
}

fn circuit_temps(status: &str) -> (Option<StorageTemp>, Option<StorageTemp>) {
    let fields: Vec<_> = status.trim().split(';').collect();
    match fields.as_slice() {
        [flow, ret, _, _, _, "on" | "off" | "overrun" | "hwc"] => {
            (StorageTemp::parse(flow), StorageTemp::parse(ret))
        }
        _ => (None, None),
    }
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
    let dhw_circuit_active = classify_charge_status(Some(&status)) == ChargeStatus::Active;
    // The button reflects a pending user request too; the estimator never does.
    let charging = sfmode == "load" || dhw_circuit_active;
    let (flow_temp, return_temp) = circuit_temps(&status);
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
        "dhw_circuit_active": dhw_circuit_active,
        "flow_temp": flow_temp,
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
  .litres { font-size: 36px; font-weight: 700; }
  .water-temps { margin-top: 5px; color: #bbb; font-size: 15px; }
  .hw-age { color: #aaa; font-size: 16px; white-space: nowrap; }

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
    margin-top: 10px;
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

  /* Heating */
  .heating-mode {
    font-size: 28px;
    font-weight: 700;
    text-transform: capitalize;
    margin-bottom: 10px;
  }
  .heating-mode.heating_trial { color: #44cc44; }
  .heating-mode.heating_preview { color: #6699ff; }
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
  #comfort-form { display: grid; gap: 10px; }
  #comfort-form label { display: grid; gap: 3px; }
  #comfort-form select, #comfort-form input {
    width: 100%; min-width: 0; padding: 8px; font: inherit;
    color: inherit; background: #222; border: 1px solid #666; border-radius: 8px;
  }
  #comfort-form [hidden] { display: none; }
  .heating-info {
    font-size: 13px;
    color: #666;
    margin-top: 6px;
  }
</style>
</head>
<body>
  <div class="section">
    <h2>Hot water</h2>
    <p><span class="litres" id="litres">—</span><span class="hw-age" id="hw-age"></span></p>
    <p class="water-temps" id="tank-temps">Top — · Bottom —</p>
    <p class="water-temps" id="circuit-temps" hidden></p>
    <button class="boost-btn" id="boost-btn" onclick="boostDhw()">Boost</button>
  </div>

  <div class="section">
    <h2>Lights</h2>
    <div id="lights"></div>
  </div>

  <div class="section">
    <form id="comfort-form" aria-label="Room comfort">
      <label>Who
        <select id="comfort-person" required>
          <option value="">Choose a person</option>
          <option>Jack</option><option>Carol</option><option>Elvina</option><option>Aldora</option><option>Sterling</option>
        </select>
      </label>
      <label>Room
        <select id="comfort-room" required>
          <option value="">Choose a room</option>
          <option value="aldora">Aldora’s room</option><option value="bathroom">Bathroom</option>
          <option value="conservatory">Conservatory</option><option value="elvina">Elvina’s room</option>
          <option value="front">Front room</option><option value="hall">Hall</option>
          <option value="jackcarol">Jack and Carol’s room</option><option value="kitchen">Kitchen</option>
          <option value="landing">Landing</option><option value="leather" selected>Leather</option>
          <option value="office">Office</option><option value="shower">Shower room</option>
          <option value="sterling">Sterling’s room</option><option value="top_landing">Top landing</option>
          <option value="_other">Other room</option>
        </select>
      </label>
      <label id="comfort-other-label" hidden>Room name <input id="comfort-other" maxlength="80"></label>
      <label>How did it feel?
        <select id="comfort-sensation" required>
          <option value="ok" selected>OK (comfortable)</option>
          <option value="too_hot">Too hot</option><option value="too_cold">Too cold</option>
        </select>
      </label>
      <label>When (leave blank for now) <input id="comfort-time" type="datetime-local"></label>
      <button type="submit" class="mode-btn" id="comfort-save">Save comfort report</button>
      <div role="status" id="comfort-result"></div>
    </form>
  </div>

  <div class="section">
    <h2>Space heating</h2>
    <div class="heating-mode" id="heating-mode">—</div>
    <div class="heating-btns">
      <button class="mode-btn" onclick="heatingAction('preview')">Preview (no writes)</button>
      <button class="mode-btn" onclick="heatingAction('start-trial')">Start adaptive period</button>
      <button class="mode-btn" onclick="heatingAction('handback')">Return to Vaillant control</button>
    </div>
    <div class="heating-info" id="heating-reason"></div>
    <div role="status" id="heating-result"></div>
  </div>

<script>
const LIGHTS = ['landing', 'hall', 'top_landing'];

// Display history only. Never feed a cached reading back to the hub.
const waterKey = 'hotWater.displayReading.v1';
let lastWater = null;
function validWater(r) {
  return r && Number.isFinite(r.at) && r.at > 0 && Number.isFinite(r.min)
    && Number.isFinite(r.max) && r.min >= 0 && r.max >= r.min;
}
function waterReading(d) {
  const range = d.remaining_litres_range;
  if (range) return {min:range.min, max:range.max, at:Date.parse(d.timestamp)};
  const live = Number.isFinite(d.remaining_litres);
  const last = d.last_known_estimate ?? d.last_recorded_estimate;
  const litres = live ? d.remaining_litres : last?.litres;
  return {min:litres, max:litres, at:Date.parse(live ? d.timestamp : last?.sample_at ?? last?.recorded_at)};
}
function renderHotWater() {
  const amount = document.getElementById('litres'), age = document.getElementById('hw-age');
  if (!lastWater) { amount.textContent = 'No estimate yet'; age.textContent = ''; return; }
  const {min,max,at} = lastWater, minutes = Math.max(0, Math.floor((Date.now()-at)/60000));
  amount.textContent = (min === max ? Math.round(min) : Math.round(min) + '–' + Math.round(max)) + ' L';
  const elapsed = minutes < 1 ? 'just now' : minutes < 60 ? minutes + ' min ago'
    : minutes < 1440 ? Math.floor(minutes/60) + ' h ago' : Math.floor(minutes/1440) + ' d ago';
  age.textContent = ' · updated ' + elapsed;
}
try {
  const saved = JSON.parse(localStorage.getItem(waterKey));
  if (validWater(saved)) lastWater = saved;
} catch { /* Storage is optional. */ }
renderHotWater();
async function updateHotWater() {
  try {
    const response = await fetch('/api/hot-water');
    if (!response.ok) return;
    const data = await response.json();
    if (!data.ok) return;
    const reading = waterReading(data);
    if (validWater(reading) && (!lastWater || reading.at >= lastWater.at)) {
      lastWater = reading;
      renderHotWater();
      try { localStorage.setItem(waterKey, JSON.stringify(reading)); } catch {}
    }
  } catch { /* Keep the amount and its original time if this request fails. */ }
}

function buildLights() {
  const container = document.getElementById('lights');
  LIGHTS.forEach(name => {
    const row = document.createElement('div');
    row.className = 'light-row';
    row.id = 'light-' + name;
    row.innerHTML = `
      <span class="light-name">${name.replaceAll('_', ' ')}</span>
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

function showWaterTemps(d) {
  const temp = c => Number.isFinite(c) ? c.toFixed(1) + '°C' : '—';
  document.getElementById('tank-temps').textContent = 'Top ' + temp(d.t1_hot) + ' · Bottom ' + temp(d.cylinder_temp);
  const circuit = document.getElementById('circuit-temps');
  circuit.hidden = !d.dhw_circuit_active;
  circuit.textContent = circuit.hidden ? '' : 'Flow ' + temp(d.flow_temp) + ' · Return ' + temp(d.return_temp);
}

async function updateDhwStatus() {
  try {
    const r = await fetch('/api/dhw/status');
    const d = await r.json();
    if (!r.ok || !d.ok) throw new Error('DHW status unavailable');
    showWaterTemps(d);
    const btn = document.getElementById('boost-btn');
    if (d.charging) {
      btn.textContent = 'Boosting…';
      btn.className = 'boost-btn charging';
    } else {
      btn.textContent = 'Boost';
      btn.className = 'boost-btn';
    }
  } catch(e) { showWaterTemps({}); console.error(e); }
}

// ── Heating MVP ──
async function updateHeating() {
  const el = document.getElementById('heating-mode');
  const reason = document.getElementById('heating-reason');
  try {
    const r = await fetch('/api/heating/status');
    const d = await r.json();
    if (!r.ok || typeof d.mode !== 'string') throw new Error(d.error || 'No controller status');
    el.textContent = d.handback_pending ? 'Hand-back not verified'
      : d.mode === 'disabled' ? 'Controller disabled'
      : d.mode === 'occupied' && d.write_scope === 'heating_only' ? 'Adaptive space heating'
      : d.mode.replaceAll('_', ' ');
    el.className = 'heating-mode ' + d.mode;
    reason.textContent = d.last_reason || '';
  } catch (e) {
    el.textContent = 'Status unavailable';
    reason.textContent = e.message;
  }
}

async function heatingAction(action) {
  if (action === 'start-trial' && !confirm('Start the supervised space-heating trial now? The controller may change heating settings. Hot water stays with the Vaillant.')) return;
  const result = document.getElementById('heating-result');
  const buttons = document.querySelectorAll('.heating-btns button');
  buttons.forEach(b => b.disabled = true);
  result.textContent = 'Waiting for controller…';
  try {
    const r = await fetch('/api/heating/action/' + action, {method: 'POST'});
    const d = await r.json();
    if (!r.ok || d.ok !== true) throw new Error(d.error || d.reason || 'No acknowledgement');
    result.textContent = d.summary || (action === 'handback' ? 'Hand-back verified.'
      : action === 'preview' ? 'Preview: ' + JSON.stringify(d)
      : 'Adaptive period acknowledged.');
  } catch (e) {
    result.textContent = 'Action unconfirmed: ' + e.message + '. Check controller status.';
  }
  buttons.forEach(b => b.disabled = false);
  await updateHeating();
}

// An ambiguous POST must keep its ID *and* original observation time on retry.
const comfort = id => document.getElementById('comfort-' + id);
const comfortKey = 'heating.pendingComfort';
function showRoomInput() {
  const other = comfort('room').value === '_other';
  comfort('other-label').hidden = !other;
  comfort('other').required = other;
}
comfort('room').addEventListener('change', showRoomInput);
function restoreComfort() {
  const draft = JSON.parse(sessionStorage.getItem(comfortKey) || 'null');
  if (!draft) return;
  for (const id of ['person', 'room', 'other', 'sensation', 'time']) comfort(id).value = draft.fields[id];
  showRoomInput();
  comfort('result').textContent = 'Previous report not confirmed. Retry unchanged to check it.';
}
comfort('form').addEventListener('submit', async event => {
  event.preventDefault();
  const btn = comfort('save'), result = comfort('result');
  if (btn.disabled) return;
  btn.disabled = true;
  try {
    const fields = Object.fromEntries(['person','room','other','sensation','time']
      .map(id => [id, comfort(id).value]));
    if (fields.room !== '_other') fields.other = '';
    const room = fields.room === '_other' ? fields.other.trim() : fields.room;
    if (!fields.person || !room || !fields.sensation) throw new Error('Choose a person, room and feeling.');
    let draft = JSON.parse(sessionStorage.getItem(comfortKey) || 'null');
    if (!draft || JSON.stringify(draft.fields) !== JSON.stringify(fields)) {
      const when = fields.time ? new Date(fields.time) : new Date();
      if (!Number.isFinite(when.getTime()) || when > new Date()) throw new Error('Choose now or a time in the past.');
      const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2,'0')).join('');
      draft = {fields, body:{observation_id:id, observed_at:when.toISOString(),
        person:fields.person, room, sensation:fields.sensation}};
      sessionStorage.setItem(comfortKey, JSON.stringify(draft));
    }
    const r = await fetch('/api/heating/feedback', {method:'POST',
      headers:{'Content-Type':'application/json'}, body:JSON.stringify(draft.body)});
    const d = await r.json();
    if (!r.ok || d.ok !== true || d.observation_id !== draft.body.observation_id
        || d.person !== draft.body.person || d.room !== draft.body.room || d.sensation !== draft.body.sensation
        || Date.parse(d.observed_at) !== Date.parse(draft.body.observed_at))
      throw new Error(d.error || 'No matching receipt. Retry to check.');
    sessionStorage.removeItem(comfortKey);
    comfort('time').value = '';
    comfort('room').value = 'leather';
    comfort('other').value = '';
    showRoomInput();
    comfort('sensation').value = 'ok';
    result.textContent = 'Recorded: ' + d.person + ', ' + d.room + ', ' + (d.sensation === 'ok' ? 'OK' : d.sensation.replace('_',' '))
      + ' at ' + new Date(d.observed_at).toLocaleString() + '.';
  } catch (e) { result.textContent = 'Not confirmed: ' + e.message; }
  btn.disabled = false;
});
try { restoreComfort(); } catch { comfort('result').textContent = 'Unable to read the pending report on this device.'; }

buildLights();
updateHotWater();
updateLights();
updateDhwStatus();
updateHeating();
setInterval(updateHotWater, 30000);
setInterval(renderHotWater, 10000);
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

// Only these operations may cross the heating proxy. Never translate an action
// to legacy /kill or /mode/occupied when running against an older controller.
#[derive(Debug, serde::Deserialize)]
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
    axum::extract::Path(action): axum::extract::Path<HeatingAction>,
) -> Json<serde_json::Value> {
    let url = format!("{HEATING_MVP_URL}{}", action.upstream_path());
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
            .post(format!("{HEATING_MVP_URL}/trial/feedback"))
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

// ── DHW tracking loop (physics-based model) ────────────────────────────────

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
    let status = ebusd_command("read -f -c hmu Status01").await.ok();
    classify_charge_status(status.as_deref())
}

#[derive(Debug, Clone, PartialEq)]
struct DhwWriteRow {
    remaining_litres: f64,
    model_version: i32,
    t1: f64,
    hwc_storage: Option<f64>,
    effective_t1: f64,
    charge_state: String,
    crossover: bool,
    bottom_zone_hot: Option<bool>,
}

fn dhw_write_row(s: &DhwState) -> DhwWriteRow {
    DhwWriteRow {
        remaining_litres: s
            .quantity
            .litres()
            .expect("numeric checkpoint requires a balance"),
        model_version: 4,
        t1: s.current_t1,
        hwc_storage: (!s.storage_unavailable).then_some(s.current_hwc),
        effective_t1: s.effective_t1,
        charge_state: if s.charge_status_unavailable || s.storage_unavailable {
            "unknown".into()
        } else {
            s.charge_state.to_string()
        },
        crossover: s.crossover_achieved,
        // Bottom zone is "hot" when HwcStorage is significantly above mains (~20°C)
        bottom_zone_hot: (!s.storage_unavailable).then_some(s.current_hwc > 30.0),
    }
}

/// Log failures without stopping the loop; the caller can retry the latest estimate.
async fn write_dhw_to_pg<C>(pg: &C, s: &DhwState) -> bool
where
    C: tokio_postgres::GenericClient + Sync,
{
    if !matches!(s.quantity, Quantity::Known(_)) {
        // A NULL marker, not zero and not a skipped write: downstream consumers
        // must see that the older numeric estimate is no longer authoritative.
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
fn partial_charge_litres(prior: f64, capacity: f64, gap: f64, cfg: &DhwConfig) -> f64 {
    let target = prior.max(capacity.min(177.0));
    if gap <= cfg.gap_dissolved {
        target
    } else if gap >= cfg.gap_sharp {
        prior
    } else {
        prior + (target - prior) * (cfg.gap_sharp - gap) / (cfg.gap_sharp - cfg.gap_dissolved)
    }
}

fn apply_autoload(current: f64, recommended: f64, min: f64, max: f64) -> Option<f64> {
    if recommended >= min && recommended <= max {
        Some(current.max(recommended))
    } else {
        None
    }
}

// Limit the time a metered point can outlive unobserved heating.
const HEAT_OBSERVATION_GAP: chrono::TimeDelta = chrono::TimeDelta::minutes(3);

fn forget_charge(s: &mut DhwState) {
    s.charge_observation = ChargeObservation::UntrackedCharge;
    s.crossover_achieved = false;
    s.full_candidate = None;
}

fn break_dhw_continuity(s: &mut DhwState) {
    s.pending_write |= s.quantity.litres().is_some();
    s.quantity = Quantity::Unknown;
    s.hot_reference_at = None;
    s.charge_end_time = None;
    forget_charge(s);
}

fn advance_intermediate_rows(s: &mut DhwState, cfg: &DhwConfig, rows: &[MeterSample]) -> bool {
    let (Some(old), Some((_, earlier))) = (s.last_sample, rows.split_last()) else {
        return false;
    };
    let mut write = false;
    for &m in earlier.iter().filter(|m| m.time > old.time) {
        let p = s.last_sample.unwrap();
        if !m.follows(p) {
            break_dhw_continuity(s);
            return s.pending_write;
        }
        if s.charge_observation == ChargeObservation::Charging
            && (m.flow != Some(0.) || p.volume != m.volume)
        {
            s.charge_had_draw = true;
        }
        if let Quantity::Known(b) = &mut s.quantity {
            let before = b.litres();
            if !b.advance(m, None, cfg) {
                break_dhw_continuity(s);
                return s.pending_write;
            }
            write |= before != b.litres()
                || p.volume != m.volume
                || (p.flow != Some(0.) && m.flow == Some(0.));
        }
        if let Some(b) = &mut s.full_candidate {
            if !b.advance(m, None, cfg) {
                forget_charge(s);
            }
        }
        if matches!(s.quantity, Quantity::Range(_)) && (p.volume != m.volume || m.flow != Some(0.))
        {
            s.quantity = Quantity::Unknown;
        }
        s.last_sample = Some(m);
    }
    write
}

fn apply_dhw_sample(
    s: &mut DhwState,
    cfg: &DhwConfig,
    sample: Option<MeterSample>,
    now: chrono::DateTime<Utc>,
    status: ChargeStatus,
    lower: Option<StorageTemp>,
) -> bool {
    let lower = lower.map(|v| v.0);
    s.storage_unavailable = lower.is_none();
    s.charge_status_unavailable = status == ChargeStatus::Unknown;
    if let Some(v) = lower {
        s.current_hwc = v;
    }
    if let Some(m) = sample {
        s.multical_timestamp = m.time.to_rfc3339();
    }
    let previous = s.last_sample;
    s.last_sample = sample.filter(|m| m.fresh_at(now) && m.inputs().is_some());
    s.multical_stale = s.last_sample.is_none();
    let Some(m) = s.last_sample else {
        break_dhw_continuity(s);
        return s.pending_write;
    };
    let (volume, t1, flow) = m.inputs().unwrap();
    s.current_t1 = t1;
    if previous.is_some_and(|p| !m.follows(p) || (p.time == m.time && m.inputs() != p.inputs()))
        || s.last_heat.is_some_and(|t| now - t > HEAT_OBSERVATION_GAP)
    {
        break_dhw_continuity(s);
    }
    let heat = lower.filter(|_| status != ChargeStatus::Unknown);
    if heat.is_some() {
        s.last_heat = Some(now);
    }
    let previous_flow = previous.and_then(MeterSample::inputs).map_or(0., |v| v.2);
    let stepped = previous
        .and_then(MeterSample::inputs)
        .is_some_and(|v| volume > v.0);
    let overlap = flow > 0. || previous_flow > 0. || stepped;
    if let Quantity::Range(range) = s.quantity {
        if flow > 0.
            || status != ChargeStatus::Idle
            || !lower.is_some_and(|v| range.still_supported(volume, t1, v))
        {
            s.quantity = Quantity::Unknown;
        }
    }
    let before = s.quantity.litres();
    if let Quantity::Known(b) = &mut s.quantity {
        if !b.advance(m, lower, cfg) {
            break_dhw_continuity(s);
            return s.pending_write;
        }
    }
    if let Some(candidate) = &mut s.full_candidate {
        if !candidate.advance(m, lower, cfg) {
            forget_charge(s);
        }
    }
    let mut write = s.pending_write
        || (before.is_some()
            && (s.quantity.litres() != before || stepped || (previous_flow > 0. && flow == 0.)));
    let Some(hwc) = heat else {
        // We can still account for this water; an unwitnessed charge earns no credit.
        forget_charge(s);
        return write;
    };
    match status {
        ChargeStatus::Active => {
            if s.charge_observation == ChargeObservation::Idle {
                s.charge_had_draw = false;
                s.t1_at_charge_start = t1;
                s.charge_observation = ChargeObservation::Charging;
                s.crossover_achieved = false;
                s.full_candidate = None;
            }
            if s.charge_observation == ChargeObservation::Charging {
                s.charge_had_draw |= overlap;
                if !s.crossover_achieved
                    && hwc >= s.t1_at_charge_start
                    && hwc >= 45.
                    && t1 >= 44.
                    && !overlap
                {
                    s.crossover_achieved = true;
                    s.full_candidate = Balance::new(m, s.full_litres);
                }
            }
            s.charge_state = if s.crossover_achieved {
                DhwChargeState::ChargingUniform
            } else {
                DhwChargeState::ChargingBelow
            };
        }
        ChargeStatus::Idle => {
            if s.charge_observation == ChargeObservation::Charging {
                if let Some(candidate) = s.full_candidate.take().filter(|_| hwc >= 45. && t1 >= 44.)
                {
                    s.quantity = Quantity::Known(candidate);
                    s.charge_state = if candidate.litres() == s.full_litres {
                        DhwChargeState::Full
                    } else {
                        DhwChargeState::Partial
                    };
                    write = true;
                } else if let Quantity::Known(b) = &mut s.quantity {
                    // Never use the partial-charge gap to cancel a measured draw on this tick.
                    if !s.charge_had_draw && !overlap && t1 >= 44. && hwc >= 40. {
                        b.credit_charge(partial_charge_litres(
                            b.litres(),
                            s.full_litres,
                            t1 - hwc,
                            cfg,
                        ));
                    }
                    s.charge_state = DhwChargeState::Partial;
                    s.crossover_achieved = false;
                    write = true;
                }
                s.hot_reference_at = None;
                s.t1_at_charge_end = t1;
                s.hwc_at_charge_end = hwc;
                s.effective_t1 = t1;
                s.charge_end_time = Some(std::time::Instant::now());
            } else if s.charge_observation == ChargeObservation::UntrackedCharge {
                // Missing charge end: don't keep advertising "charging" once independently idle.
                s.charge_state = DhwChargeState::Standby;
            }
            s.charge_observation = ChargeObservation::Idle;
            if flow == 0. {
                apply_standby_decay(s, cfg);
            }
        }
        ChargeStatus::Unknown => unreachable!("validated above"),
    }
    write
}

fn apply_hot_reference(s: &mut DhwState, r: dhw_hot::Reference, b: Balance) {
    s.hot_reference_at = Some(r.at);
    s.quantity = Quantity::Known(b);
    s.charge_state = if b.litres() == s.full_litres {
        DhwChargeState::Full
    } else {
        DhwChargeState::Partial
    };
    s.t1_at_charge_end = r.t1;
    s.hwc_at_charge_end = r.lower;
    s.effective_t1 = r.t1;
    s.charge_end_time = (Utc::now() - r.at)
        .to_std()
        .ok()
        .and_then(|age| std::time::Instant::now().checked_sub(age));
    s.crossover_achieved = false;
    info!(
        "DHW reference {} (register {:.2} L): {:.1} L at meter time {}",
        r.at,
        r.volume,
        b.litres(),
        b.sample().time
    );
}

fn remember_phone_estimate(s: &mut DhwState, now: chrono::DateTime<Utc>) {
    if let (Some(q), Some(m)) = (
        s.quantity.litres(),
        s.last_sample.filter(|m| m.fresh_at(now)),
    ) {
        s.last_known = Some((m.time, q));
    }
}

async fn persist_dhw_tick(s: &mut DhwState, should_write: bool, pg: &dyn PgAccess) {
    if should_write {
        s.pending_write = !tokio::time::timeout(IO_TIMEOUT, pg.write_dhw(s))
            .await
            .unwrap_or_else(|_| {
                warn!("DHW checkpoint write timed out; will retry");
                false
            });
    }
}

async fn dhw_tracking_loop(
    state: Arc<Mutex<DhwState>>,
    pg: Arc<ReconnectingPg>,
    config: Arc<HubConfig>,
) {
    let cfg = &config.dhw;

    // Autoload recommended capacity from database (written by dhw-inflection-detector.py)
    {
        let (recommended, _) = tokio::time::timeout(
            IO_TIMEOUT,
            pg.query_f64(
                "SELECT recommended_full_litres, time FROM dhw_capacity \
                 WHERE time >= now() - interval '90 days' \
                 ORDER BY time DESC LIMIT 1",
            ),
        )
        .await
        .unwrap_or_default();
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

    let mut first = true;
    let mut recent_charge = None;
    let mut previous_status = ChargeStatus::Unknown;
    let mut next_replay = tokio::time::Instant::now();
    let mut interval = tokio::time::interval(POLL_PERIOD);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let (sample, charge_status, hwc) = tokio::join!(
            tokio::time::timeout(IO_TIMEOUT, async {
                let client = pg.connect().await?;
                dhw_gap::poll_window(&client).await
            }),
            tokio::time::timeout(IO_TIMEOUT, read_charge_status()),
            tokio::time::timeout(IO_TIMEOUT, get_hwc_storage_temp()),
        );
        let window = sample.ok().and_then(|result| match result {
            Ok(rows) => Some(rows),
            Err(e) => {
                warn!("DHW Multical read failed: {e}");
                None
            }
        });
        let window = window.unwrap_or_default();
        let sample = window.last().copied();
        let charge_status = charge_status.unwrap_or(ChargeStatus::Unknown);
        let hwc = hwc.ok().flatten();

        // Keep the first observation separate from the write timestamp.
        // Do not re-anchor an older DHW row to a later, more convenient sample.
        if first {
            first = false;
            let capacity = state.lock().await.full_litres;
            let range = match (sample, charge_status, hwc) {
                (Some(meter), ChargeStatus::Idle, Some(StorageTemp(storage))) => {
                    match tokio::time::timeout(IO_TIMEOUT, async {
                        let client = pg.connect().await?;
                        dhw_gap::restart_range(&client, meter, Utc::now(), storage, capacity).await
                    })
                    .await
                    {
                        Ok(Ok(range)) => range,
                        Ok(Err(e)) => {
                            warn!("DHW restart history unavailable: {e}");
                            None
                        }
                        Err(_) => None,
                    }
                }
                _ => None,
            };
            let mut s = state.lock().await;
            s.quantity = range.map(Quantity::Range).unwrap_or(Quantity::Unknown);
            s.pending_write = true;
        }

        let now = Utc::now();
        let mut s = state.lock().await;
        let mut should_write = advance_intermediate_rows(&mut s, cfg, &window);
        should_write |= apply_dhw_sample(&mut s, cfg, sample, now, charge_status, hwc);
        if charge_status == ChargeStatus::Active && previous_status != ChargeStatus::Active {
            recent_charge = Some(now);
        }
        previous_status = charge_status;
        if s.crossover_achieved
            && s.quantity.litres().is_some()
            && charge_status == ChargeStatus::Idle
        {
            recent_charge = None;
        }
        if let Some(meter) = sample.filter(|m| m.fresh_at(now) && m.inputs().is_some()) {
            if charge_status == ChargeStatus::Idle
                && hwc.is_some()
                && (s.quantity.litres().is_none() || recent_charge.is_some())
                && tokio::time::Instant::now() >= next_replay
            {
                next_replay = tokio::time::Instant::now() + Duration::from_secs(60);
                let capacity = s.full_litres;
                drop(s);
                let found = tokio::time::timeout(IO_TIMEOUT, async {
                    let client = pg.connect().await?;
                    dhw_hot::recover(&client, meter, cfg, capacity).await
                })
                .await;
                s = state.lock().await;
                match found {
                    Ok(Ok(Some((r, b))))
                        if meter.fresh_at(Utc::now())
                            && recent_charge.is_none_or(|charge| {
                                r.at >= charge - chrono::TimeDelta::seconds(60)
                            }) =>
                    {
                        apply_hot_reference(&mut s, r, b);
                        recent_charge = None;
                        should_write = true;
                    }
                    Ok(Err(err)) => warn!("DHW hot-history check unavailable: {err}"),
                    Err(_) => warn!("DHW hot-history check timed out"),
                    _ => (),
                }
            }
        }
        remember_phone_estimate(&mut s, Utc::now());
        persist_dhw_tick(&mut s, should_write, pg.as_ref()).await;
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

    impl DhwState {
        fn set_point(&mut self, m: MeterSample, litres: f64) {
            self.quantity = Quantity::Known(Balance::new(m, litres).unwrap());
        }
        fn test_litres(&mut self, litres: f64) {
            self.set_point(
                self.last_sample
                    .unwrap_or_else(|| sample(Utc::now(), 1000., 50.)),
                litres,
            );
        }
    }

    /// Build a DhwState with sensible defaults for testing
    fn test_state() -> DhwState {
        DhwState {
            full_litres: 177.0,

            quantity: Quantity::Known(Balance::new(sample(Utc::now(), 1000., 50.), 100.).unwrap()),
            last_known: None,
            last_sample: None,
            last_heat: None,
            full_candidate: None,
            charge_had_draw: false,

            pending_write: false,
            hot_reference_at: None,
            multical_stale: false,
            multical_timestamp: "2026-01-01T00:00:00Z".to_string(),
            t1_at_charge_start: 40.0,
            crossover_achieved: false,
            t1_at_charge_end: 50.0,
            hwc_at_charge_end: 48.0,
            charge_end_time: None,
            effective_t1: 50.0,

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
    }

    impl FakePg {
        fn with_query_result(self, query: &str, value: f64, timestamp: &str) -> Self {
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
                "/trial/feedback",
                axum::routing::post({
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
                axum::routing::post({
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
                "/handback",
                axum::routing::post({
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

    #[test]
    // @lat: [[tests#DHW no crossover#Partial credit uses the calibrated gap boundaries]]
    fn partial_credit_interpolates_but_never_claims_calibrated_full() {
        let cfg = test_cfg();
        for (gap, expected) in [(1., 177.), (1.5, 177.), (2.5, 128.5), (3.5, 80.), (4., 80.)] {
            assert_eq!(partial_charge_litres(80., 220., gap, &cfg), expected);
        }
        assert_eq!(partial_charge_litres(200., 220., 1., &cfg), 200.);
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
        let status = "50.0;37.5;8.0;55.0;49.0;hwc";
        assert_eq!(classify_charge_status(Some(status)), ChargeStatus::Active);
        assert_eq!(
            circuit_temps(status),
            (Some(StorageTemp(50.0)), Some(StorageTemp(37.5)))
        );
    }

    // @lat: [[tests#eBUS interface#Boost request is not delivered heat]]
    #[test]
    fn pump_off_does_not_indicate_a_charge() {
        let status = "50.0;36.0;8.0;55.0;49.0;off";
        assert_eq!(classify_charge_status(Some(status)), ChargeStatus::Idle);
        assert_eq!(
            circuit_temps(status),
            (Some(StorageTemp(50.0)), Some(StorageTemp(36.0)))
        );
    }

    // @lat: [[tests#eBUS interface#Unavailable circuit temperatures are not zero]]
    #[test]
    fn unavailable_circuit_temperatures_are_not_zero() {
        assert_eq!(circuit_temps("garbage"), (None, None));
        assert_eq!(
            circuit_temps("-;44.5;-;-;-;hwc"),
            (None, Some(StorageTemp(44.5)))
        );
        assert_eq!(
            circuit_temps("46;NaN;-;-;-;hwc"),
            (Some(StorageTemp(46.)), None)
        );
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

    // @lat: [[tests#eBUS interface#Charging helper reads physical pump mode]]
    #[tokio::test]
    async fn charging_helper_reads_physical_pump_mode() {
        let _guard = dhw_http_test_lock().lock().await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c hmu Status01".to_string(),
            "50.0;37.5;8.0;55.0;49.0;hwc".to_string(),
        )]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;

        assert_eq!(read_charge_status().await, ChargeStatus::Active);

        ebusd.await.expect("ebusd task");
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c hmu Status01".to_string(),]
        );

        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let responses = Arc::new(std::collections::HashMap::from([(
            "read -f -c hmu Status01".to_string(),
            "50.0;37.5;8.0;55.0;49.0;off".to_string(),
        )]));
        let ebusd = spawn_ebusd_test_server(responses, commands.clone()).await;

        assert_eq!(read_charge_status().await, ChargeStatus::Idle);

        ebusd.await.expect("ebusd task");
        assert_eq!(
            commands.lock().expect("recorded commands mutex").as_slice(),
            &["read -f -c hmu Status01".to_string(),]
        );
    }

    // ── PostgreSQL write-row mapping ─────────────────────────────────

    // @lat: [[tests#PostgreSQL interface#Write row maps all dhw columns from state]]
    #[test]
    fn dhw_write_row_maps_all_dhw_columns_from_state() {
        let mut s = test_state();
        s.test_litres(134.5);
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

    // @lat: [[tests#PostgreSQL interface#Bottom zone hot threshold at thirty degrees]]
    #[test]
    fn bottom_zone_hot_threshold_at_thirty_degrees() {
        let mut s = test_state();

        s.current_hwc = 30.1;
        assert_eq!(dhw_write_row(&s).bottom_zone_hot, Some(true));

        s.current_hwc = 30.0;
        assert_eq!(dhw_write_row(&s).bottom_zone_hot, Some(false));

        s.current_hwc = 20.0;
        assert_eq!(dhw_write_row(&s).bottom_zone_hot, Some(false));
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

    fn sample(time: chrono::DateTime<Utc>, volume: f64, t1: f64) -> MeterSample {
        MeterSample {
            time,
            volume: Some(volume),
            t1: Some(t1),
            flow: Some(0.0),
        }
    }

    // @lat: [[tests#DHW loop orchestration#Household draw acceptance]]
    #[tokio::test]
    async fn small_draw_during_charge_and_bus_dropout_reaches_the_phone_once() {
        let app = test_app_state(dead_test_pg());
        let cfg = test_cfg();
        let start = Utc::now() - chrono::TimeDelta::seconds(100);
        let mut s = app.dhw_state.lock().await;
        s.quantity = Quantity::Unknown;
        s.full_litres = 220.;
        let tick = |s: &mut DhwState, sec: i64, vol, flow, status, lower: Option<f64>| {
            let time = start + chrono::TimeDelta::seconds(sec);
            apply_dhw_sample(
                s,
                &cfg,
                Some(MeterSample {
                    flow: Some(flow),
                    ..sample(time, vol, 46.)
                }),
                time,
                status,
                lower.map(StorageTemp),
            )
        };
        use ChargeStatus::*;
        tick(&mut s, 0, 1000., 0., Idle, Some(42.));
        tick(&mut s, 10, 1000., 0., Active, Some(42.));
        tick(&mut s, 20, 1000., 0., Active, Some(46.));
        assert!(s.quantity.litres().is_none());
        tick(&mut s, 30, 1000., 360., Active, Some(46.));
        assert!(tick(&mut s, 40, 1000., 360., Idle, Some(46.)));
        assert_eq!(s.quantity.litres(), Some(218.)); // charge end doesn't erase draws
        for sec in [50, 60, 70, 80] {
            assert!(tick(&mut s, sec, 1000., 360., Unknown, None));
        }
        assert!(!tick(&mut s, 80, 1000., 360., Unknown, None)); // same source row
        assert_eq!(dhw_write_row(&s).hwc_storage, None);
        drop(s);
        let Json(view) = api_hot_water(State(app.clone())).await;
        assert_eq!(view["remaining_litres"], 214.);
        assert_eq!(view["charge_state"], "unknown");
        assert!(view["hwc_storage"].is_null());
        let mut s = app.dhw_state.lock().await;
        assert!(tick(&mut s, 90, 1010., 0., Idle, Some(43.5))); // meter catches up; draw ends
        assert_eq!(dhw_write_row(&s).remaining_litres, 214.);
        assert!(!tick(&mut s, 100, 1010., 0., Idle, Some(43.5))); // idle isn't a new checkpoint
        drop(s);
        let Json(view) = api_hot_water(State(app)).await;
        assert_eq!(view["remaining_litres"], 214.);
        assert!(view["last_known_estimate"].is_null());
    }

    #[test]
    fn draw_in_a_known_partial_charge_survives_until_idle_completion() {
        let cfg = test_cfg();
        let mut s = test_state();
        let at = Utc::now();
        let m = |sec, flow| MeterSample {
            flow: Some(flow),
            ..sample(at + chrono::TimeDelta::seconds(sec), 1000., 46.)
        };
        s.set_point(m(0, 0.), 120.);
        let tick = |s: &mut DhwState, sec, flow, status| {
            apply_dhw_sample(
                s,
                &cfg,
                Some(m(sec, flow)),
                m(sec, flow).time,
                status,
                Some(StorageTemp(44.8)),
            )
        };
        tick(&mut s, 0, 0., ChargeStatus::Idle);
        tick(&mut s, 10, 0., ChargeStatus::Active);
        assert!(tick(&mut s, 20, 360., ChargeStatus::Active));
        assert_eq!(s.quantity.litres(), Some(119.)); // catches charging-only debit mutation
        let window = [m(20, 360.), m(30, 360.), m(40, 0.)];
        assert!(advance_intermediate_rows(&mut s, &cfg, &window));
        tick(&mut s, 40, 0., ChargeStatus::Active);
        tick(&mut s, 50, 0., ChargeStatus::Idle);
        assert_eq!(s.quantity.litres(), Some(118.)); // a dissolved gap cannot erase the draw
    }

    #[test]
    fn missing_heat_never_refills_or_carries_a_point_across_a_long_gap() {
        let mut s = test_state();
        let cfg = test_cfg();
        let start = Utc::now();
        let m = sample(start, 1000., 45.);
        s.set_point(m, 120.);
        for i in 0..=22 {
            let time = start + chrono::TimeDelta::seconds(i * 10);
            let status = match i {
                0 | 4 | 22 => ChargeStatus::Idle,
                1 | 3 => ChargeStatus::Active,
                _ => ChargeStatus::Unknown,
            };
            apply_dhw_sample(
                &mut s,
                &cfg,
                Some(MeterSample { time, ..m }),
                time,
                status,
                Some(StorageTemp(45.)),
            );
            if i <= 21 {
                assert_eq!(s.quantity.litres(), Some(120.));
            }
        }
        // Exactly three minutes since i=4 was allowed; now a longer unobserved interval.
        for i in 23..=42 {
            let time = start + chrono::TimeDelta::seconds(i * 10);
            apply_dhw_sample(
                &mut s,
                &cfg,
                Some(MeterSample { time, ..m }),
                time,
                ChargeStatus::Unknown,
                None,
            );
        }
        assert!(s.quantity.litres().is_none());
    }

    #[test]
    // @lat: [[tests#DHW charge completion]]
    fn partial_end_with_meter_step_and_cool_crossover_cannot_invent_a_refill() {
        let cfg = test_cfg();
        for (t1, lower, step) in [(46., 42., 20.), (35., 35., 0.)] {
            let mut s = test_state();
            let at = Utc::now();
            s.set_point(sample(at, 1000., t1), 120.);
            for (i, status, vol) in [
                (0, ChargeStatus::Idle, 1000.),
                (1, ChargeStatus::Active, 1000.),
                (2, ChargeStatus::Idle, 1000. + step),
            ] {
                let time = at + chrono::TimeDelta::seconds(i * 10);
                apply_dhw_sample(
                    &mut s,
                    &cfg,
                    Some(sample(time, vol, t1)),
                    time,
                    status,
                    Some(StorageTemp(lower)),
                );
            }
            assert_eq!(s.quantity.litres(), Some(120. - step));
        }
    }

    // @lat: [[tests#DHW loop orchestration#Meter and temperature discontinuities invalidate the estimate]]
    #[test]
    fn invalid_or_discontinuous_inputs_never_resume_the_old_point() {
        let cfg = test_cfg();
        let now = Utc::now();
        let fresh = sample(now, 500.0, 45.0);
        let at = |seconds| now + chrono::TimeDelta::seconds(seconds);
        let idle = ChargeStatus::Idle;
        let full = Some(StorageTemp(45.0));
        for (sample, now, storage) in [
            (None, at(10), full),
            (
                Some(MeterSample {
                    volume: None,
                    ..fresh
                }),
                at(10),
                full,
            ),
            (
                Some(MeterSample {
                    t1: Some(0.0),
                    ..fresh
                }),
                at(10),
                full,
            ),
            (
                Some(MeterSample {
                    flow: None,
                    ..fresh
                }),
                at(10),
                full,
            ),
            (Some(fresh), at(26), full),
            (Some(self::sample(at(30), 510.0, 45.0)), at(30), full),
            (Some(self::sample(at(10), 0.0, 45.0)), at(10), full),
            (Some(self::sample(at(-1), 510.0, 45.0)), at(10), full),
        ] {
            let mut s = test_state();
            s.set_point(fresh, 100.);
            s.last_sample = Some(fresh);
            assert!(apply_dhw_sample(&mut s, &cfg, sample, now, idle, storage));
            assert!(matches!(s.quantity, Quantity::Unknown));
            s.pending_write = false;
            let recovery = self::sample(at(40), 520.0, 45.0);
            assert!(!apply_dhw_sample(
                &mut s,
                &cfg,
                Some(recovery),
                at(40),
                idle,
                full
            ));
            assert!(matches!(s.quantity, Quantity::Unknown));
        }
    }

    // @lat: [[tests#DHW loop orchestration#An invalidation survives a failed write]]
    #[tokio::test]
    async fn failed_invalidation_is_retried_even_without_telemetry() {
        let mut s = test_state();
        let should_write = apply_dhw_sample(
            &mut s,
            &test_cfg(),
            None,
            Utc::now(),
            ChargeStatus::Unknown,
            None,
        );
        persist_dhw_tick(
            &mut s,
            should_write,
            &ReconnectingPg::new(unreachable_pg_config()),
        )
        .await;
        assert!(s.pending_write && matches!(s.quantity, Quantity::Unknown));
        let should_write = apply_dhw_sample(
            &mut s,
            &test_cfg(),
            None,
            Utc::now(),
            ChargeStatus::Unknown,
            None,
        );
        assert!(should_write);
        persist_dhw_tick(&mut s, should_write, &FakePg::default()).await;
        assert!(!s.pending_write);
        assert!(!apply_dhw_sample(
            &mut s,
            &test_cfg(),
            None,
            Utc::now(),
            ChargeStatus::Unknown,
            None
        ));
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

    // @lat: [[tests#Heating proxy#Explicit heating actions only]]
    #[tokio::test]
    async fn heating_actions_call_only_trial_endpoints() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_test_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());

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
            let Json(reply) =
                api_heating_action(State(state.clone()), axum::extract::Path(action)).await;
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
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_test_server(requests.clone()).await;
        let body = serde_json::json!({"observation_id":"comfort-1","observed_at":"2026-11-29T08:00:00Z",
                "person":"Carol","room":"kitchen","sensation":"too_hot"});
        let Json(reply) =
            api_heating_feedback(State(test_app_state(dead_test_pg())), Json(body.clone())).await;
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

    // @lat: [[tests#Heating proxy#Unconfirmed actions report failure]]
    #[tokio::test]
    async fn heating_handback_invalid_json_is_not_success() {
        let _guard = heating_test_lock().lock().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = spawn_heating_invalid_json_server(requests.clone()).await;
        let state = test_app_state(dead_test_pg());
        let Json(reply) =
            api_heating_action(State(state), axum::extract::Path(HeatingAction::Handback)).await;
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].is_string());
        assert_eq!(
            *requests.lock().unwrap(),
            vec![("POST /handback".into(), None)]
        );
        server.abort();
        let _ = server.await;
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
            dhw.test_litres(91.5);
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
            dhw.test_litres(91.5);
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

    #[tokio::test]
    async fn unknown_shows_dated_phone_history_but_never_as_live_litres() {
        let state = test_app_state(dead_test_pg());
        let now = Utc::now();
        {
            let mut s = state.dhw_state.lock().await;
            s.last_sample = Some(sample(now, 1000., 46.));
            s.test_litres(210.);
            remember_phone_estimate(&mut s, now);
            break_dhw_continuity(&mut s);
            s.charge_status_unavailable = true;
            s.last_sample = Some(sample(now + chrono::TimeDelta::seconds(10), 1010., 46.));
            remember_phone_estimate(&mut s, now + chrono::TimeDelta::seconds(10));
        }
        let Json(view) = api_hot_water(State(state.clone())).await;
        assert!(view["remaining_litres"].is_null());
        assert_eq!(view["last_known_estimate"]["litres"], 210.);
        assert_eq!(view["last_known_estimate"]["sample_at"], now.to_rfc3339());
        state.dhw_state.lock().await.last_known =
            Some((now - chrono::TimeDelta::minutes(31), 210.));
        let Json(view) = api_hot_water(State(state)).await;
        assert!(view["last_known_estimate"].is_null());
    }

    #[tokio::test]
    async fn fresh_phone_after_restart_sees_dated_checkpoint_not_live_litres() {
        let at = "2026-11-29T16:13:28Z";
        let state = test_app_state(Arc::new(FakePg::default().with_query_result(
            PHONE_CHECKPOINT_QUERY,
            210.,
            at,
        )));
        state.dhw_state.lock().await.quantity = Quantity::Unknown;
        let Json(view) = api_hot_water(State(state)).await;
        assert!(view["remaining_litres"].is_null());
        assert!(view["last_known_estimate"].is_null());
        assert_eq!(
            view["last_recorded_estimate"],
            serde_json::json!({"litres":210., "recorded_at":at})
        );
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
                "dhw_circuit_active": false,
                "flow_temp": null,
                "return_temp": null,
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
                let after = partial_charge_litres(prior_remaining.min(cfg.full_litres),cfg.full_litres,t1-hwc,&cfg);
                prop_assert!((0.0..=cfg.full_litres).contains(&after));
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

                let prior=prior_remaining.min(cfg.full_litres);
                prop_assert!(partial_charge_litres(prior,cfg.full_litres,t1_base-hwc_hi,&cfg)
                    >= partial_charge_litres(prior,cfg.full_litres,t1_base-hwc_lo,&cfg));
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

            #[test]
            fn measured_draw_cannot_raise_a_balance(prior in 0.0..220.0, flow in 0.0..1500.0, step in 0.0..20.0) {
                let m=sample(Utc::now(), 1000.,46.);
                let mut b=Balance::new(m,prior).unwrap();
                let next=MeterSample{time:m.time+chrono::TimeDelta::seconds(10),volume:Some(1000.+step),flow:Some(flow),..m};
                prop_assert!(b.advance(next,Some(45.),&test_cfg()));
                prop_assert!((0.0..=prior).contains(&b.litres()));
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

    // @lat: [[tests#Real PostgreSQL integration#NULL invalidation uses the existing hypertable]]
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

    // @lat: [[tests#Real PostgreSQL integration#Newest meter row distinguishes missing volume from zero]]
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
        .await.unwrap();
        let missing = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
        assert_eq!(missing.volume, None);
        assert_eq!(missing.inputs(), None);
        pg.batch_execute("UPDATE pg_temp.multical SET dhw_volume_v1 = '0' WHERE time = now()")
            .await
            .unwrap();
        let zero = dhw_gap::latest_meter(&pg).await.unwrap().unwrap();
        assert_eq!(zero.inputs(), Some((0.0, 44.85, 0.0)));
        pg.batch_execute(
            "UPDATE pg_temp.multical SET dhw_volume_v1 = 'invalid' WHERE time = now()",
        )
        .await
        .unwrap();
        assert!(dhw_gap::latest_meter(&pg).await.is_err());
        pg.rollback().await.unwrap();
    }

    // @lat: [[tests#Real PostgreSQL integration#Dated restart gap replays]]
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
            |storage, capacity| dhw_gap::restart_range(&pg, meter, meter.time, storage, capacity);
        let range = prove_range(41.5, 220.0).await.unwrap().unwrap();
        assert_eq!(
            range.litres,
            dhw_gap::LitresRange {
                min: 147.0,
                max: 157.0
            }
        );
        assert_eq!(
            prove_range(41.5, 155.0).await.unwrap().unwrap().litres.max,
            155.0
        );
        assert!(prove_range(40.5, 220.0).await.unwrap().is_none());
        assert!(!range.still_supported(139850.0, 44.85, 41.5));
        assert!(!range.still_supported(139840.0, 39.95, 41.5));

        let state = test_app_state(dead_test_pg());
        {
            let mut s = state.dhw_state.lock().await;
            s.quantity = Quantity::Range(range);
            assert!(!apply_dhw_sample(
                &mut s,
                &test_cfg(),
                Some(meter),
                meter.time,
                ChargeStatus::Idle,
                Some(StorageTemp(41.5))
            ));
            // This is a time-shifted API fixture; restart_range already checked the dated sample.
            s.last_sample = Some(MeterSample {
                time: Utc::now(),
                ..meter
            });
        }
        let Json(view) = api_hot_water(State(state)).await;
        assert_eq!(view["remaining_litres"], serde_json::Value::Null);
        assert_eq!(
            view["remaining_litres_range"],
            serde_json::json!({"min": 147.0, "max": 157.0})
        );

        // Reject missing coverage, reset/advance, and reheat separately.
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
            pg.batch_execute("ROLLBACK TO fixture; RELEASE fixture").await.unwrap();
        }

        // The same evidence can't revive an older point after a NULL marker.
        pg.batch_execute(
            "INSERT INTO dhw (time, charge_state) VALUES ('2026-11-28 18:23:55+00', 'unknown')",
        )
        .await
        .unwrap();
        assert!(prove_range(41.5, 220.0).await.unwrap().is_none());
        pg.rollback().await.unwrap();
    }

    // @lat: [[tests#Real PostgreSQL integration#Dated restart gap replays]]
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
        let now = meter.time + chrono::TimeDelta::seconds(12);
        assert!(dhw_gap::restart_range(&pg, meter, now, 43.5, 220.0)
            .await
            .unwrap()
            .is_none());

        let mut s = test_state();
        let cfg = test_cfg();
        s.full_litres = 220.0;
        s.quantity = Quantity::Unknown;
        s.pending_write = true;
        s.charge_observation = ChargeObservation::UntrackedCharge;
        let should_write = apply_dhw_sample(
            &mut s,
            &cfg,
            Some(meter),
            now,
            ChargeStatus::Idle,
            Some(StorageTemp(43.5)),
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
            let time = meter.time + chrono::TimeDelta::seconds(seconds);
            let meter = MeterSample { time, ..meter };
            let should_write = apply_dhw_sample(
                &mut s,
                &cfg,
                Some(meter),
                time,
                charge,
                Some(StorageTemp(lower)),
            );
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
        s.test_litres(111.111); // distinctive value to find our row inside this transaction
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
        s.test_litres(122.222); // distinctive value to find our row inside this transaction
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
        assert_eq!(model_version, 4);
        assert!((t1 - s.current_t1).abs() < f64::EPSILON);
        assert!((hwc_storage - s.current_hwc).abs() < f64::EPSILON);
        assert!((effective_t1 - s.effective_t1).abs() < f64::EPSILON);
        assert_eq!(charge_state, s.charge_state.to_string());
        assert_eq!(crossover, s.crossover_achieved);
        assert_eq!(bottom_zone_hot, s.current_hwc > 30.0);

        tx.rollback().await.expect("rollback transaction");
    }

    // @lat: [[tests#Real PostgreSQL integration#Consecutive writes produce distinct rows]]
    #[tokio::test]
    #[ignore]
    async fn pg_consecutive_writes_produce_distinct_rows() {
        let mut pg = real_pg_client().await;
        let tx = pg.transaction().await.expect("start transaction");

        // Use distinctive values that no other test uses
        let mut s1 = test_state();
        s1.test_litres(133.331);
        write_dhw_to_pg(&tx, &s1).await;

        let mut s2 = test_state();
        s2.test_litres(133.332);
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
}
