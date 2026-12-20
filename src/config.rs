use crate::model::AppConfig;
use std::fs;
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

pub fn load_config() -> AppConfig {
    let path = config_path();
    let data = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => return AppConfig::default_or_random(),
    };
    match serde_json::from_str::<AppConfig>(&data) {
        Ok(mut cfg) => {
            if cfg.steamid.trim().is_empty() {
                cfg.steamid = random_steamid();
            }
            if cfg.username.trim().is_empty() {
                cfg.username = "Player".to_string();
            }
            cfg
        }
        Err(_) => AppConfig::default_or_random(),
    }
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let path = config_path();
    let data = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    fs::write(&path, data).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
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
    format!("{}", 76_561_190_000_000_000u64 + n)
}

impl AppConfig {
    pub fn default_or_random() -> Self {
        let mut c = Self::default();
        c.username = "Player".to_string();
        c.steam_api_key = DEFAULT_STEAM_KEY.to_string();
        c.steamid = random_steamid();
        c
    }
}
