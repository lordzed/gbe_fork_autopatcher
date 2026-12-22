use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Game {
    pub name: String,
    pub clean_name: String,
    pub acf_name: String,
    pub path: String,
    pub dll_dir: String,
    pub has64: bool,
    pub has32: bool,
    pub has_client: bool,
    pub has_bak64: bool,
    pub has_bak32: bool,
    pub has_bak_client: bool,
    pub appid: String,
    pub patched: bool,
    pub dlcs: Vec<(String, String)>,
    pub steam_fetched: bool,
}

/// Severity/category of a line in the UI log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Ok,
    Err,
    Warn,
    Act,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Achievement {
    // Kept defaulted so one entry without a name cannot fail the whole file.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    /// gbe_fork stores this as "0"/"1"; keep the wire format as a string.
    #[serde(default)]
    pub hidden: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub icongray: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub library_path: String,
    #[serde(default = "default_username")]
    pub username: String,
    #[serde(default)]
    pub steamid: String,
    #[serde(default)]
    pub dll_api64_path: String,
    #[serde(default)]
    pub dll_client64_path: String,
    #[serde(default = "default_api_key")]
    pub steam_api_key: String,
}

fn default_username() -> String {
    "Player".to_string()
}

fn default_api_key() -> String {
    // Same default key used by the original tool (user-configurable).
    crate::config::DEFAULT_STEAM_KEY.to_string()
}

pub const GBE_REPO: &str = "Detanup01/gbe_fork";
pub const GBE_RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/Detanup01/gbe_fork/releases/latest";
/// Asset names to try (in order) when the GitHub API is unavailable. The
/// current release ships `.7z` archives (`-vs22` / `-vs26` built with Visual
/// Studio 2022 / 2026); older releases used `emu-win-release.zip`.
pub const GBE_FALLBACK_ASSETS: &[&str] = &[
    "emu-win-release-vs22.7z",
    "emu-win-release-vs26.7z",
    "emu-win-release.zip",
];
