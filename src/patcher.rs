use crate::model::{
    Achievement, Game, GBE_FALLBACK_ASSETS, GBE_RELEASES_LATEST_API, GBE_REPO,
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
    pub messages: Vec<(String, String)>, // (level, msg)
}

fn push_msg(out: &mut PatchResult, level: &str, msg: impl Into<String>) {
    out.messages.push((level.to_string(), msg.into()));
}

fn backup_and_write(orig: &Path, bak: &Path, bytes: &[u8], label: &str, game_name: &str, out: &mut PatchResult) -> Result<(), String> {
    if !bak.exists() {
        fs::copy(orig, bak).map_err(|e| format!("backup {} failed: {}", label, e))?;
        push_msg(out, "ok", format!("  [{}] backed up {}", game_name, label));
    }
    fs::write(orig, bytes).map_err(|e| format!("write {} failed: {}", label, e))?;
    push_msg(out, "ok", format!("  [{}] patched {}", game_name, label));
    Ok(())
}

pub fn patch_game(input: PatchInputs<'_>) -> Result<PatchResult, String> {
    let mut out = PatchResult { did_work: false, messages: Vec::new() };
    let game = input.game;
    // Same precondition as the original: needs steam_api64.dll or 32-bit steam_api.dll.
    if input.gbe_api64.is_none() && input.gbe_api32.is_none() {
        return Err("No DLL loaded - load steam_api64.dll first.".to_string());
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
            }
        }
    }

    // Write steam_settings next to DLL
    let sd = dll_dir.join("steam_settings");
    fs::create_dir_all(&sd).map_err(|e| format!("create steam_settings failed: {}", e))?;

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
    fs::write(sd.join("configs.main.ini"), CONFIGS_MAIN).map_err(|e| e.to_string())?;
    fs::write(sd.join("configs.user.ini"), user).map_err(|e| e.to_string())?;
    fs::write(sd.join("configs.app.ini"), CONFIGS_APP).map_err(|e| e.to_string())?;
    fs::write(sd.join("configs.overlay.ini"), CONFIGS_OVERLAY).map_err(|e| e.to_string())?;

    // DLC.txt (only if non-empty, matching Python)
    if !game.dlcs.is_empty() {
        let content = game
            .dlcs
            .iter()
            .map(|(id, name)| format!("{}={}", id, name))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(sd.join("DLC.txt"), &content).map_err(|e| e.to_string())?;
        push_msg(&mut out, "ok", format!("  [{}] wrote DLC.txt ({} DLC entries)", name, game.dlcs.len()));
    }

    // steam_appid.txt in both dll_dir and game_root (dedup)
    if !appid.is_empty() {
        let mut targets = vec![dll_dir.clone(), game_root.clone()];
        targets.sort();
        targets.dedup();
        for dest in targets {
            fs::write(dest.join("steam_appid.txt"), &appid).map_err(|e| e.to_string())?;
        }
    }

    push_msg(&mut out, "ok", format!("  [{}] steam_settings -> {}", name, sd.display()));
    Ok(out)
}

pub fn restore_game(game: &Game) -> Result<PatchResult, String> {
    let mut out = PatchResult { did_work: false, messages: Vec::new() };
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
            fs::copy(&bak, &dst).map_err(|e| format!("restore {} failed: {}", dll, e))?;
            fs::remove_file(&bak).map_err(|e| format!("remove backup {} failed: {}", bak_name, e))?;
            push_msg(&mut out, "ok", format!("  [{}] restored {}", name, dll));
            out.did_work = true;
        }
    }
    if !out.did_work {
        push_msg(&mut out, "warn", format!("  [{}] no backup found", name));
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
                Err(e) => errors.push(format!("{}: {}", url, e)),
            },
            Err(e) => errors.push(format!("{}: {}", url, e)),
        }
    }
    if errors.is_empty() {
        Err("no gbe_fork release asset found.".to_string())
    } else {
        Err(format!("all release downloads failed: {}", errors.join(" | ")))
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
    let n = name.to_lowercase();
    n.ends_with("steam_api64.dll") && !n.contains("experimental")
}

fn is_gbe_api32(name: &str) -> bool {
    let n = name.to_lowercase();
    n.ends_with("steam_api.dll") && !n.contains("64") && !n.contains("experimental")
}

pub fn extract_gbe_from_7z(data: &[u8]) -> Result<DownloadedGbe, String> {
    use sevenz_rust::{Password, SevenZReader};

    let len = data.len() as u64;
    let mut reader = SevenZReader::new(Cursor::new(data), len, Password::empty())
        .map_err(|e| format!("7z open failed: {}", e))?;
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
            std::io::copy(entry_reader, &mut std::io::sink())
                .map_err(sevenz_rust::Error::io)?;
        }
        Ok(true)
    });
    if let Err(e) = result {
        extract_error = Some(format!("7z extract failed: {}", e));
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
    let mut zip = zip::ZipArchive::new(reader).map_err(|e| format!("zip open failed: {}", e))?;
    let mut out = DownloadedGbe::default();

    // Collect names first
    let mut names: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        if let Ok(f) = zip.by_index(i) {
            if !f.is_dir() {
                names.push(f.name().to_string());
            }
        }
    }

    let pick = |predicate: &dyn Fn(&str) -> bool| -> Option<String> {
        names.iter().find(|n| predicate(&n.to_lowercase())).cloned()
    };

    let dll64 = pick(&|n| n.ends_with("steam_api64.dll") && !n.contains("experimental"));
    let dll32 = pick(&|n| n.ends_with("steam_api.dll") && !n.contains("64") && !n.contains("experimental"));

    if let Some(name) = dll64 {
        let mut f = zip.by_name(&name).map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        out.api64 = Some(buf);
    }
    if let Some(name) = dll32 {
        let mut f = zip.by_name(&name).map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        out.api32 = Some(buf);
    }

    if out.api64.is_none() && out.api32.is_none() {
        return Err("steam_api64.dll not found in zip".to_string());
    }
    Ok(out)
}

pub fn cache_downloaded_api64(bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let path = dir.join("gbe_steam_api64.dll");
    fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

pub fn ensure_achievements_json(game: &Game, api_key: &str, log: &mut dyn FnMut(String)) -> Result<usize, String> {
    let appid = game.appid.trim();
    if appid.is_empty() {
        return Err("no appid".to_string());
    }
    let settings_dir = PathBuf::from(&game.dll_dir).join("steam_settings");
    let ach_path = settings_dir.join("achievements.json");
    if ach_path.exists() {
        // still return count if possible
        if let Ok(data) = fs::read_to_string(&ach_path) {
            if let Ok(v) = serde_json::from_str::<Vec<Achievement>>(&data) {
                return Ok(v.len());
            }
        }
        return Ok(0);
    }
    fs::create_dir_all(&settings_dir).map_err(|e| e.to_string())?;
    let mut schema = fetch_achievements_schema(appid, api_key);
    if schema.is_empty() {
        return Ok(0);
    }
    let images_dir = settings_dir.join("images");
    download_achievement_images(&mut schema, &images_dir, &mut |m| log(m));
    let data = serde_json::to_string_pretty(&schema).map_err(|e| e.to_string())?;
    fs::write(&ach_path, data).map_err(|e| e.to_string())?;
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
        let sample = PathBuf::from(
            r"C:\Users\lzzed\AppData\Local\Temp\opencode\gbe-win-release.7z",
        );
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
