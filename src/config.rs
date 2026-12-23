use serde::Deserialize;
use tracing::{error, info, warn};

pub(crate) const CONFIG_PATH: &str = "/etc/z2m-hub.toml";
const PG_CREDENTIAL_NAME: &str = "pgpassword";

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DhwConfig {
    pub full_litres: f64,
    pub t1_decay_rate: f64,
    pub reduced_t1: f64,
    pub hwc_crash_threshold: f64,
    pub vol_above_hwc: f64,
    pub draw_flow_min: f64,
    pub gap_sharp: f64,
    pub gap_dissolved: f64,
    #[serde(default = "default_full_litres_min")]
    pub full_litres_min: f64,
    #[serde(default = "default_full_litres_max")]
    pub full_litres_max: f64,
}

impl DhwConfig {
    pub(crate) fn has_valid_draw_params(&self) -> bool {
        [
            self.draw_flow_min,
            self.hwc_crash_threshold,
            self.vol_above_hwc,
        ]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
    }
}

fn default_full_litres_min() -> f64 {
    160.0
}
fn default_full_litres_max() -> f64 {
    220.0
}

fn default_db_host() -> String {
    "127.0.0.1".to_string()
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

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DatabaseConfig {
    #[serde(default = "default_db_host")]
    pub host: String,
    #[serde(default = "default_db_port")]
    pub port: u16,
    #[serde(default = "default_db_dbname")]
    pub dbname: String,
    #[serde(default = "default_db_user")]
    pub user: String,
}

impl DatabaseConfig {
    pub(crate) fn resolve_password(&self) -> Option<String> {
        if let Ok(creds_dir) = std::env::var("CREDENTIALS_DIRECTORY") {
            let path = format!("{creds_dir}/{PG_CREDENTIAL_NAME}");
            if let Ok(pw) = std::fs::read_to_string(&path) {
                let pw = pw.trim().to_string();
                if !pw.is_empty() {
                    return Some(pw);
                }
            }
        }
        std::env::var("PGPASSWORD").ok()
    }

    pub(crate) fn to_connection_string(&self) -> String {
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
pub(crate) struct HubConfig {
    pub dhw: DhwConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
}

impl HubConfig {
    pub(crate) fn parse(contents: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(contents)
    }

    pub(crate) fn load(path: &str) -> Self {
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
}

impl Default for HubConfig {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Mutex as StdMutex, OnceLock},
        time::Instant,
    };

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

    #[test]
    fn missing_config_file_falls_back_to_built_in_defaults() {
        let missing = format!(
            "/tmp/z2m-hub-missing-{}-{}.toml",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );

        let cfg = HubConfig::load(&missing);

        assert_eq!(cfg.database.host, "127.0.0.1");
        assert_eq!(cfg.dhw.full_litres, 220.0);
        assert_eq!(cfg.dhw.t1_decay_rate, 0.25);
        assert_eq!(cfg.dhw.full_litres_min, 160.0);
        assert_eq!(cfg.dhw.full_litres_max, 220.0);
    }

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

        assert_eq!(cfg.database.host, "127.0.0.1");
        assert_eq!(cfg.dhw.full_litres, 190.0);
        assert_eq!(cfg.dhw.full_litres_min, 160.0);
        assert_eq!(cfg.dhw.full_litres_max, 220.0);
    }

    #[test]
    fn local_example_and_explicit_remote_database_targets() {
        let example = include_str!("../z2m-hub.toml");
        let local = HubConfig::parse(example).unwrap().database;
        assert_eq!(local.host, DatabaseConfig::default().host);
        let remote = HubConfig::parse(
            &example
                .replace("127.0.0.1", "db.example.org")
                .replace("port = 5432", "port = 6543"),
        )
        .unwrap()
        .database;
        assert_eq!(remote.host, "db.example.org");
        assert_eq!(remote.port, 6543);
        assert_eq!(remote.user, local.user);
        assert_eq!(remote.dbname, local.dbname);
    }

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
}
