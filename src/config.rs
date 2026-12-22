use crate::model::AppConfig;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

pub const DEFAULT_STEAM_KEY: &str = "67949A6CF3E5D7517358620BB74E9EFC";

pub fn config_path() -> PathBuf {
    // Store next to the executable when possible, fallback to current dir.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("patcher_config.json");
        }
    }
    PathBuf::from("patcher_config.json")
}

pub struct LoadedConfig {
    pub config: AppConfig,
    /// Non-fatal problem encountered while loading (shown in the UI log).
    pub warning: Option<String>,
}

pub fn load_config() -> LoadedConfig {
    let path = config_path();
    let data = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return LoadedConfig {
                config: AppConfig::default_or_random(),
                warning: None,
            };
        }
        Err(e) => {
            return LoadedConfig {
                config: AppConfig::default_or_random(),
                warning: Some(format!("could not read config {}: {e}", path.display())),
            };
        }
    };
    match serde_json::from_str::<AppConfig>(&data) {
        Ok(mut cfg) => {
            if cfg.steamid.trim().is_empty() {
                cfg.steamid = random_steamid();
            }
            if cfg.username.trim().is_empty() {
                cfg.username = "Player".to_string();
            }
            LoadedConfig {
                config: cfg,
                warning: None,
            }
        }
        Err(e) => {
            // Preserve the unreadable file before it gets overwritten by defaults.
            let backup = path.with_extension("json.bak");
            let backup_note = match fs::copy(&path, &backup) {
                Ok(_) => format!(" (backup saved to {})", backup.display()),
                Err(be) => format!(" (could not back up: {be})"),
            };
            LoadedConfig {
                config: AppConfig::default_or_random(),
                warning: Some(format!(
                    "invalid config {}: {e}{backup_note}; using defaults",
                    path.display()
                )),
            }
        }
    }
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let path = config_path();
    let data = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("serialize {}: {e}", path.display()))?;
    fs::write(&path, data).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

/// The key actually used for API calls: falls back to the built-in default when blank,
/// matching the original's `steam_api_key()` behavior.
pub fn active_api_key(cfg: &AppConfig) -> String {
    let k = cfg.steam_api_key.trim();
    if k.is_empty() {
        DEFAULT_STEAM_KEY.to_string()
    } else {
        k.to_string()
    }
}

pub fn random_steamid() -> String {
    // Matches the original: str(76561190000000000 + randint(10_000_000, 99_999_999))
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let n: u64 = rng.gen_range(10_000_000..=99_999_999);
    (76_561_190_000_000_000u64 + n).to_string()
}

impl AppConfig {
    pub fn default_or_random() -> Self {
        Self {
            username: "Player".to_string(),
            steam_api_key: DEFAULT_STEAM_KEY.to_string(),
            steamid: random_steamid(),
            ..Self::default()
        }
    }
}
