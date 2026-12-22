use crate::model::{
    Achievement, Game, LogLevel, GBE_FALLBACK_ASSETS, GBE_RELEASES_LATEST_API, GBE_REPO,
};
use crate::steam::{download_achievement_images, download_bytes, fetch_achievements_schema};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

pub const CONFIGS_MAIN: &str = r#"[main::connectivity]
disable_networking=0
disable_overlay=0
disable_lan_only=0

[main::general]
unlock_all_dlc=1
enable_experimental_overlay=1
"#;

pub const CONFIGS_OVERLAY: &str = r#"[overlay::general]
enable_experimental_overlay=1
Notification_Position=top_right
"#;

pub const CONFIGS_APP: &str = r#"[app::general]
; AppID written automatically via steam_appid.txt
"#;

pub fn configs_user(name: &str, steamid: &str) -> String {
    format!(
        "[user::general]\naccount_name={}\naccount_steamid={}\nlanguage=english\n",
        name, steamid
    )
}

pub struct PatchInputs<'a> {
    pub game: &'a Game,
    pub username: &'a str,
    pub steamid: &'a str,
    pub gbe_api64: Option<&'a [u8]>,
    pub gbe_api32: Option<&'a [u8]>,
    pub gbe_client64: Option<&'a [u8]>,
}

pub struct PatchResult {
    pub did_work: bool,
    pub api64_written: bool,
    pub api32_written: bool,
    pub client64_written: bool,
    pub messages: Vec<(LogLevel, String)>,
}

impl PatchResult {
    fn new() -> Self {
        Self {
            did_work: false,
            api64_written: false,
            api32_written: false,
            client64_written: false,
            messages: Vec::new(),
        }
    }
}

fn push_msg(out: &mut PatchResult, level: LogLevel, msg: impl Into<String>) {
    out.messages.push((level, msg.into()));
}

fn write_text(path: &Path, contents: &str) -> Result<(), String> {
    fs::write(path, contents).map_err(|e| format!("write {}: {e}", path.display()))
}

fn backup_and_write(
    orig: &Path,
    bak: &Path,
    bytes: &[u8],
    label: &str,
    game_name: &str,
    out: &mut PatchResult,
) -> Result<(), String> {
    if !bak.exists() {
        fs::copy(orig, bak)
            .map_err(|e| format!("backup {} -> {} failed: {e}", orig.display(), bak.display()))?;
        push_msg(
            out,
            LogLevel::Ok,
            format!("  [{game_name}] backed up {label}"),
        );
    }
    fs::write(orig, bytes).map_err(|e| format!("write {} failed: {e}", orig.display()))?;
    push_msg(
        out,
        LogLevel::Ok,
        format!("  [{game_name}] patched {label}"),
    );
    Ok(())
}

pub fn patch_game(input: PatchInputs<'_>) -> Result<PatchResult, String> {
    let mut out = PatchResult::new();
    let game = input.game;
    // Same precondition as the original: needs steam_api64.dll or 32-bit steam_api.dll.
    if input.gbe_api64.is_none() && input.gbe_api32.is_none() {
        return Err("no DLL loaded - load steam_api64.dll first".to_string());
    }

    let dll_dir = PathBuf::from(&game.dll_dir);
    let game_root = PathBuf::from(&game.path);
    let name = &game.name;

    if game.has64 {
        if let Some(bytes) = input.gbe_api64 {
            let orig = dll_dir.join("steam_api64.dll");
            let bak = dll_dir.join("steam_api64.dll.bak");
            if orig.is_file() {
                backup_and_write(&orig, &bak, bytes, "steam_api64.dll", name, &mut out)?;
                out.did_work = true;
                out.api64_written = true;
            }
        }
    }
    if game.has32 {
        if let Some(bytes) = input.gbe_api32 {
            let orig = dll_dir.join("steam_api.dll");
            let bak = dll_dir.join("steam_api.dll.bak");
            if orig.is_file() {
                backup_and_write(&orig, &bak, bytes, "steam_api.dll", name, &mut out)?;
                out.did_work = true;
                out.api32_written = true;
            }
        }
    }
    if game.has_client {
        if let Some(bytes) = input.gbe_client64 {
            let orig = dll_dir.join("steamclient64.dll");
            let bak = dll_dir.join("steamclient64.dll.bak");
            if orig.is_file() {
                backup_and_write(&orig, &bak, bytes, "steamclient64.dll", name, &mut out)?;
                out.did_work = true;
                out.client64_written = true;
            }
        }
    }

    // Write steam_settings next to DLL
    let sd = dll_dir.join("steam_settings");
    fs::create_dir_all(&sd).map_err(|e| format!("create {}: {e}", sd.display()))?;

    let appid = game.appid.trim().to_string();
    let username = if input.username.trim().is_empty() {
        "Player".to_string()
    } else {
        input.username.trim().to_string()
    };
    let steamid = if input.steamid.trim().is_empty() {
        crate::config::random_steamid()
    } else {
        input.steamid.trim().to_string()
    };
    let user = configs_user(&username, &steamid);
    // configs
    write_text(&sd.join("configs.main.ini"), CONFIGS_MAIN)?;
    write_text(&sd.join("configs.user.ini"), &user)?;
    write_text(&sd.join("configs.app.ini"), CONFIGS_APP)?;
    write_text(&sd.join("configs.overlay.ini"), CONFIGS_OVERLAY)?;

    // DLC.txt (only if non-empty, matching Python)
    if !game.dlcs.is_empty() {
        let content = game
            .dlcs
            .iter()
            .map(|(id, name)| format!("{}={}", id, name))
            .collect::<Vec<_>>()
            .join("\n");
        write_text(&sd.join("DLC.txt"), &content)?;
        push_msg(
            &mut out,
            LogLevel::Ok,
            format!(
                "  [{}] wrote DLC.txt ({} DLC entries)",
                name,
                game.dlcs.len()
            ),
        );
    }

    // steam_appid.txt in both dll_dir and game_root (dedup)
    if !appid.is_empty() {
        let mut targets = vec![dll_dir.clone(), game_root.clone()];
        targets.sort();
        targets.dedup();
        for dest in targets {
            write_text(&dest.join("steam_appid.txt"), &appid)?;
        }
    }

    push_msg(
        &mut out,
        LogLevel::Ok,
        format!("  [{}] steam_settings -> {}", name, sd.display()),
    );
    Ok(out)
}

pub fn restore_game(game: &Game) -> Result<PatchResult, String> {
    let mut out = PatchResult::new();
    let dll_dir = PathBuf::from(&game.dll_dir);
    let name = &game.name;
    let pairs = [
        ("steam_api64.dll", "steam_api64.dll.bak"),
        ("steam_api.dll", "steam_api.dll.bak"),
        ("steamclient64.dll", "steamclient64.dll.bak"),
    ];
    for (dll, bak_name) in pairs {
        let bak = dll_dir.join(bak_name);
        let dst = dll_dir.join(dll);
        if bak.is_file() {
            fs::copy(&bak, &dst).map_err(|e| {
                format!("restore {} -> {} failed: {e}", bak.display(), dst.display())
            })?;
            fs::remove_file(&bak)
                .map_err(|e| format!("remove backup {} failed: {e}", bak.display()))?;
            push_msg(&mut out, LogLevel::Ok, format!("  [{name}] restored {dll}"));
            out.did_work = true;
        }
    }
    if !out.did_work {
        push_msg(
            &mut out,
            LogLevel::Warn,
            format!("  [{name}] no backup found"),
        );
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct DownloadedGbe {
    pub api64: Option<Vec<u8>>,
    pub api32: Option<Vec<u8>>,
}

/// Rank a GitHub release asset. Lower is better; `None` means it is not a
/// Windows release build (debug build, Linux archive, migration tool, ...).
fn release_asset_rank(name: &str) -> Option<i32> {
    let n = name.to_lowercase();
    if !n.contains("emu-win-release") || n.contains("debug") || n.contains("linux") {
        return None;
    }
    if !(n.ends_with(".7z") || n.ends_with(".zip")) {
        return None;
    }
    // The VS2022 build works on the widest range of Windows installs.
    if n.contains("-vs22") {
        Some(0)
    } else if n.contains("-vs26") {
        Some(1)
    } else {
        Some(2)
    }
}

/// Discover the current Windows release asset from the GitHub API, falling
/// back to the known `releases/latest/download/<asset>` URLs.
fn release_asset_urls() -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    // API lookup is best-effort: any failure falls through to the fallback list.
    if let Ok(data) = download_bytes(GBE_RELEASES_LATEST_API) {
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&data) {
            let mut assets: Vec<(i32, String)> = Vec::new();
            if let Some(arr) = json.get("assets").and_then(|v| v.as_array()) {
                for asset in arr {
                    let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let url = asset
                        .get("browser_download_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if url.is_empty() {
                        continue;
                    }
                    if let Some(rank) = release_asset_rank(name) {
                        assets.push((rank, url.to_string()));
                    }
                }
            }
            assets.sort_by_key(|(rank, _)| *rank);
            for (_, url) in assets {
                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
    }
    for name in GBE_FALLBACK_ASSETS {
        let url = format!(
            "https://github.com/{}/releases/latest/download/{}",
            GBE_REPO, name
        );
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

pub fn download_gbe_release() -> Result<DownloadedGbe, String> {
    let urls = release_asset_urls();
    let mut errors: Vec<String> = Vec::new();
    for url in &urls {
        match download_bytes(url) {
            Ok(data) => match extract_gbe_from_archive(&data) {
                Ok(gbe) => return Ok(gbe),
                Err(e) => errors.push(format!("{url}: {e}")),
            },
            Err(e) => errors.push(format!("{url}: {e}")),
        }
    }
    if errors.is_empty() {
        Err("no gbe_fork release asset found".to_string())
    } else {
        Err(format!(
            "all release downloads failed: {}",
            errors.join(" | ")
        ))
    }
}

/// Detect the archive format by magic bytes and extract the emulator DLLs.
pub fn extract_gbe_from_archive(data: &[u8]) -> Result<DownloadedGbe, String> {
    if data.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        extract_gbe_from_7z(data)
    } else if data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06") {
        extract_gbe_from_zip(data)
    } else {
        Err(format!(
            "downloaded file is not a zip/7z archive ({} bytes)",
            data.len()
        ))
    }
}

fn is_gbe_api64(name: &str) -> bool {
    let file = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    file == "steam_api64.dll" && !name.to_lowercase().contains("experimental")
}

fn is_gbe_api32(name: &str) -> bool {
    let file = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    // Match the file name only: the archive may legitimately contain "64" in a parent folder.
    file == "steam_api.dll" && !name.to_lowercase().contains("experimental")
}

pub fn extract_gbe_from_7z(data: &[u8]) -> Result<DownloadedGbe, String> {
    use sevenz_rust::{Password, SevenZReader};

    let len = u64::try_from(data.len()).map_err(|_| "archive is too large".to_string())?;
    let mut reader = SevenZReader::new(Cursor::new(data), len, Password::empty())
        .map_err(|e| format!("7z open failed: {e}"))?;
    let mut out = DownloadedGbe::default();
    let mut extract_error: Option<String> = None;

    let result = reader.for_each_entries(|entry, entry_reader| {
        if entry.is_directory() {
            return Ok(true);
        }
        let name = entry.name().to_string();
        let want64 = out.api64.is_none() && is_gbe_api64(&name);
        let want32 = out.api32.is_none() && is_gbe_api32(&name);
        if want64 || want32 {
            let mut buf = Vec::new();
            entry_reader
                .read_to_end(&mut buf)
                .map_err(sevenz_rust::Error::io)?;
            if want64 {
                out.api64 = Some(buf);
            } else {
                out.api32 = Some(buf);
            }
        } else {
            // Drain skipped entries so the following solid-archive entries
            // stay in sync and CRC checks still run.
            std::io::copy(entry_reader, &mut std::io::sink()).map_err(sevenz_rust::Error::io)?;
        }
        Ok(true)
    });
    if let Err(e) = result {
        extract_error = Some(format!("7z extract failed: {e}"));
    }
    if let Some(err) = extract_error {
        return Err(err);
    }

    if out.api64.is_none() && out.api32.is_none() {
        return Err("steam_api64.dll not found in 7z".to_string());
    }
    Ok(out)
}

pub fn extract_gbe_from_zip(zip_bytes: &[u8]) -> Result<DownloadedGbe, String> {
    let reader = Cursor::new(zip_bytes);
    let mut zip = zip::ZipArchive::new(reader).map_err(|e| format!("zip open failed: {e}"))?;
    let mut out = DownloadedGbe::default();

    // Collect names first.
    let mut names: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        let f = zip
            .by_index(i)
            .map_err(|e| format!("zip entry {i} unreadable: {e}"))?;
        if !f.is_dir() {
            names.push(f.name().to_string());
        }
    }

    let dll64 = names.iter().find(|n| is_gbe_api64(n)).cloned();
    let dll32 = names.iter().find(|n| is_gbe_api32(n)).cloned();

    if let Some(name) = dll64 {
        let mut f = zip
            .by_name(&name)
            .map_err(|e| format!("read {name} from zip: {e}"))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)
            .map_err(|e| format!("extract {name} from zip: {e}"))?;
        out.api64 = Some(buf);
    }
    if let Some(name) = dll32 {
        let mut f = zip
            .by_name(&name)
            .map_err(|e| format!("read {name} from zip: {e}"))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)
            .map_err(|e| format!("extract {name} from zip: {e}"))?;
        out.api32 = Some(buf);
    }

    if out.api64.is_none() && out.api32.is_none() {
        return Err("steam_api64.dll not found in zip".to_string());
    }
    Ok(out)
}

pub fn cache_downloaded_api64(bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = std::env::current_exe()
        .map_err(|e| format!("locate current executable: {e}"))?
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let path = dir.join("gbe_steam_api64.dll");
    fs::write(&path, bytes).map_err(|e| format!("cache {}: {e}", path.display()))?;
    Ok(path)
}

pub fn ensure_achievements_json(
    game: &Game,
    api_key: &str,
    log: &mut dyn FnMut(String),
) -> Result<usize, String> {
    let appid = game.appid.trim();
    if appid.is_empty() {
        return Err("no appid".to_string());
    }
    let settings_dir = PathBuf::from(&game.dll_dir).join("steam_settings");
    let ach_path = settings_dir.join("achievements.json");
    if ach_path.exists() {
        // Keep a valid existing file; regenerate one that cannot be parsed.
        match fs::read_to_string(&ach_path) {
            Ok(data) => match serde_json::from_str::<Vec<Achievement>>(&data) {
                Ok(v) => return Ok(v.len()),
                Err(e) => log(format!(
                    "  [{}] existing {} is invalid ({e}); regenerating",
                    game.name,
                    ach_path.display()
                )),
            },
            Err(e) => {
                return Err(format!("read {}: {e}", ach_path.display()));
            }
        }
    }
    fs::create_dir_all(&settings_dir)
        .map_err(|e| format!("create {}: {e}", settings_dir.display()))?;
    let mut schema = fetch_achievements_schema(appid, api_key);
    if schema.is_empty() {
        return Ok(0);
    }
    let images_dir = settings_dir.join("images");
    download_achievement_images(&mut schema, &images_dir, &mut |m| log(m));
    let data = serde_json::to_string_pretty(&schema)
        .map_err(|e| format!("serialize achievements: {e}"))?;
    write_text(&ach_path, &data)?;
    Ok(schema.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_asset_ranking_prefers_windows_release_builds() {
        assert_eq!(release_asset_rank("emu-win-release-vs22.7z"), Some(0));
        assert_eq!(release_asset_rank("emu-win-release-vs26.7z"), Some(1));
        assert_eq!(release_asset_rank("emu-win-release.zip"), Some(2));
        assert_eq!(release_asset_rank("emu-win-debug-vs22.7z"), None);
        assert_eq!(release_asset_rank("emu-linux-release.tar.bz2"), None);
        assert_eq!(release_asset_rank("migrate_gse-win.7z"), None);
    }

    #[test]
    fn dll_name_matching_uses_only_the_file_name() {
        assert!(is_gbe_api64("release/steam_api64.dll"));
        assert!(!is_gbe_api64("release/experimental/steam_api64.dll"));
        // A "64" in a parent folder must not hide the 32-bit DLL.
        assert!(is_gbe_api32("win64/steam_api.dll"));
        assert!(!is_gbe_api32("release/steam_api64.dll"));
        assert!(!is_gbe_api32("release/experimental/steam_api.dll"));
    }

    #[test]
    fn unknown_archive_format_is_rejected() {
        let err = extract_gbe_from_archive(b"<html>not an archive</html>").unwrap_err();
        assert!(err.contains("not a zip/7z archive"));
    }

    #[test]
    #[ignore = "downloads the live gbe_fork release"]
    fn network_download_gbe_release_extracts_dlls() {
        let got = download_gbe_release().expect("download gbe_fork release");
        let api64 = got.api64.expect("steam_api64.dll extracted");
        assert!(api64.len() > 100_000, "unexpectedly small steam_api64.dll");
        assert!(api64.starts_with(b"MZ"), "steam_api64.dll is not a PE file");
        let api32 = got.api32.expect("steam_api.dll extracted");
        assert!(api32.len() > 50_000, "unexpectedly small steam_api.dll");
        assert!(api32.starts_with(b"MZ"), "steam_api.dll is not a PE file");
        eprintln!(
            "downloaded gbe_fork release: api64={} bytes, api32={} bytes",
            api64.len(),
            api32.len()
        );
    }

    #[test]
    #[ignore = "reads a previously downloaded archive from the temp folder"]
    fn local_7z_archive_extracts_dlls() {
        let sample =
            PathBuf::from(r"C:\Users\lzzed\AppData\Local\Temp\opencode\gbe-win-release.7z");
        if !sample.is_file() {
            return;
        }
        let data = fs::read(&sample).unwrap();
        let got = extract_gbe_from_archive(&data).expect("extract local release 7z");
        let api64 = got.api64.expect("steam_api64.dll");
        let api32 = got.api32.expect("steam_api.dll");
        assert!(api64.starts_with(b"MZ"));
        assert!(api32.starts_with(b"MZ"));
        eprintln!(
            "local 7z: api64={} bytes, api32={} bytes",
            api64.len(),
            api32.len()
        );
    }
}
