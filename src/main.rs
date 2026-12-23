mod config;
mod dhw;
mod dhw_draw;
mod dhw_gap;
mod dhw_history;
mod dhw_hot;
mod dhw_types;
mod ebus;
mod http;
mod lighting;
mod pg;
mod z2m;

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{broadcast, Mutex};
use tracing::{error, info};

use config::{HubConfig, CONFIG_PATH};
use dhw::{dhw_tracking_loop, DhwState};
use http::{router, AppState, HTTP_PORT};
use lighting::AutomationState;
use pg::ReconnectingPg;
use z2m::{timer_loop, z2m_connection_loop, Z2mMessage, Z2M_WS_URL};

const EBUSD_ADDR: &str = "127.0.0.1:8888";
const HEATING_MVP_URL: &str = "http://127.0.0.1:3031";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "z2m_hub=info".into()),
        )
        .init();

    info!("z2m-hub starting");

    let automation_state = Arc::new(Mutex::new(AutomationState::default()));
    let (cmd_tx, _) = broadcast::channel::<Z2mMessage>(64);
    let z2m_state = Arc::new(Mutex::new(HashMap::<String, serde_json::Value>::new()));

    let config = Arc::new(HubConfig::load(CONFIG_PATH));
    info!("DHW config: full_litres={}", config.dhw.full_litres);

    let pg = Arc::new(ReconnectingPg::new(config.database.clone()));
    info!(
        "Configured PostgreSQL target at {}:{} (connect on demand)",
        config.database.host, config.database.port
    );

    let dhw_state = Arc::new(Mutex::new(DhwState::new(config.dhw.full_litres)));

    let app_state = AppState {
        ebusd_addr: EBUSD_ADDR.into(),
        heating_url: HEATING_MVP_URL.into(),
        http_client: reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("local heating client"),
        pg: pg.clone(),
        cmd_tx: cmd_tx.clone(),
        automation: automation_state.clone(),
        z2m_state: z2m_state.clone(),
        dhw_state: dhw_state.clone(),
    };

    let app = router(app_state, pg.clone());

    tokio::select! {
        _ = timer_loop(automation_state.clone(), cmd_tx.clone()) => {
            error!("Timer loop exited unexpectedly");
        }
        _ = z2m_connection_loop(Z2M_WS_URL, automation_state, cmd_tx, z2m_state) => {
            error!("Z2M connection loop exited unexpectedly");
        }
        _ = dhw_tracking_loop(dhw_state, pg, config.clone(), EBUSD_ADDR) => {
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

#[cfg(test)]
mod tests {
    #[test]
    fn every_leaf_test_spec_names_a_registered_test() {
        let list = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--list", "--format", "terse"])
            .output()
            .unwrap();
        assert!(list.status.success());
        let stdout = String::from_utf8(list.stdout).unwrap();
        let registered: std::collections::HashSet<_> = stdout
            .lines()
            .filter_map(|line| line.strip_suffix(": test"))
            .collect();

        let mut mapped = std::collections::HashSet::new();
        let mut heading = "";
        let mut depth = 0;
        let mut linked = false;
        for line in include_str!("../tests/specs.md").lines() {
            if let Some((hashes, _)) = line.split_once(' ') {
                if !hashes.is_empty() && hashes.bytes().all(|c| c == b'#') {
                    if hashes.len() <= depth {
                        assert!(linked, "{heading} has no test mapping");
                    }
                    heading = line;
                    depth = hashes.len();
                    linked = false;
                }
            }
            if let Some(names) = line.strip_prefix("Tests: ") {
                for name in names.split(", ") {
                    let name = name.trim_matches('`');
                    mapped.insert(name);
                    assert!(registered.contains(name), "{heading}: unknown test {name}");
                }
                linked = true;
            }
        }
        assert!(linked, "{heading} has no test mapping");
        let unmapped: Vec<_> = registered.difference(&mapped).collect();
        assert!(
            unmapped.is_empty(),
            "tests missing from tests/specs.md: {unmapped:?}"
        );
    }
}
