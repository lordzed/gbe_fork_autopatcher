use crate::model::Game;
use crate::steam::{build_acf_map, clean_game_name, normalize_library_path, parse_acf};
use std::fs;
use std::path::{Path, PathBuf};

fn should_skip(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "__pycache__"
            | "redist"
            | "redistributables"
            | "directx"
            | "vcredist"
            | "dotnet"
            | "physx"
            | "_commonredist"
    )
}

#[derive(Debug, Clone, Default)]
struct DllScan {
    dll_dir: PathBuf,
    has64: bool,
    has32: bool,
    has_client: bool,
    has_bak64: bool,
    has_bak32: bool,
    has_bak_client: bool,
}

fn find_dll_in_tree(game_folder: &Path) -> Option<DllScan> {
    // Manual recursive walk so we can skip directories.
    fn walk(dir: &Path) -> Option<DllScan> {
        let entries = fs::read_dir(dir).ok()?;
        let mut subdirs: Vec<PathBuf> = Vec::new();
        let mut has64 = false;
        let mut has32 = false;
        let mut has_client = false;
        let mut has_bak64 = false;
        let mut has_bak32 = false;
        let mut has_bak_client = false;

        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if !should_skip(&file_name) {
                    subdirs.push(path);
                }
                continue;
            }
            let lower = file_name.to_ascii_lowercase();
            match lower.as_str() {
                "steam_api64.dll" => has64 = true,
                "steam_api.dll" => has32 = true,
                "steamclient64.dll" => has_client = true,
                "steam_api64.dll.bak" => has_bak64 = true,
                "steam_api.dll.bak" => has_bak32 = true,
                "steamclient64.dll.bak" => has_bak_client = true,
                _ => {}
            }
        }

        if has64 || has32 || has_client || has_bak64 || has_bak32 || has_bak_client {
            return Some(DllScan {
                dll_dir: dir.to_path_buf(),
                has64,
                has32,
                has_client,
                has_bak64,
                has_bak32,
                has_bak_client,
            });
        }

        // deterministic-ish order
        subdirs.sort();
        for sub in subdirs {
            if let Some(found) = walk(&sub) {
                return Some(found);
            }
        }
        None
    }
    walk(game_folder)
}

fn read_steam_appid_txt(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn scan_games(library_path: &Path) -> Vec<Game> {
    let normalized = normalize_library_path(library_path);
    let library_path = normalized.as_path();
    let mut games = Vec::new();
    let acf_map = build_acf_map(library_path);
    let entries = match fs::read_dir(library_path) {
        Ok(e) => e,
        Err(_) => return games,
    };

    for entry in entries.flatten() {
        let game_folder = entry.path();
        if !game_folder.is_dir() {
            continue;
        }
        let folder_name = entry.file_name().to_string_lossy().to_string();
        let Some(scan) = find_dll_in_tree(&game_folder) else { continue };

        let key = folder_name.to_lowercase();
        let (appid_from_acf, acf_name) = acf_map
            .get(&key)
            .cloned()
            .unwrap_or_else(|| (String::new(), String::new()));

        let mut appid = appid_from_acf;
        if appid.is_empty() {
            for check in [&game_folder, &scan.dll_dir] {
                let fp = check.join("steam_appid.txt");
                if fp.is_file() {
                    if let Some(v) = read_steam_appid_txt(&fp) {
                        appid = v;
                        break;
                    }
                }
            }
        }

        let clean_name = clean_game_name(&folder_name);
        // The original marks a game as patched only when a 64/32-bit backup exists.
        let patched = scan.has_bak64 || scan.has_bak32;
        games.push(Game {
            name: folder_name,
            clean_name,
            acf_name,
            path: game_folder.to_string_lossy().to_string(),
            dll_dir: scan.dll_dir.to_string_lossy().to_string(),
            has64: scan.has64,
            has32: scan.has32,
            has_client: scan.has_client,
            has_bak64: scan.has_bak64,
            has_bak32: scan.has_bak32,
            has_bak_client: scan.has_bak_client,
            appid,
            patched,
            dlcs: Vec::new(),
            steam_fetched: false,
        });
    }

    games
}

// Used by some callers that may want to read appid from ACF directly.
#[allow(dead_code)]
pub fn read_acf_appid(acf_path: &Path) -> Option<String> {
    let map = parse_acf(acf_path);
    map.get("appid").cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_library_scan_resolves_manifest_ids() {
        let steamapps = Path::new(r"F:\SteamLibrary\steamapps");
        if !steamapps.join("common").is_dir() {
            return; // machine-specific check, skipped when library is absent
        }
        // Passing `...\steamapps` or `...\steamapps\common` must both work.
        let games = scan_games(steamapps);
        assert!(!games.is_empty());
        let get = |name: &str| games.iter().find(|g| g.name == name).cloned();
        assert_eq!(get("The Witcher 3").map(|g| g.appid), Some("292030".into()));
        assert_eq!(
            get("Horizon Zero Dawn").map(|g| g.appid),
            Some("1151640".into())
        );
        assert_eq!(get("dota 2 beta").map(|g| g.appid), Some("570".into()));
        assert_eq!(get("AION2").map(|g| g.appid), Some("3393110".into()));
        // Games without any manifest / steam_appid.txt remain for the automatic
        // name search, but the manifest-backed ones above must all resolve.
        let missing: Vec<&str> = games
            .iter()
            .filter(|g| g.appid.trim().is_empty())
            .map(|g| g.name.as_str())
            .collect();
        eprintln!("scanned {} games; missing ids: {:?}", games.len(), missing);
        assert_eq!(scan_games(&steamapps.join("common")).len(), games.len());
    }

    #[test]
    fn library_path_normalization() {
        let steamapps = Path::new(r"F:\SteamLibrary\steamapps");
        if steamapps.join("common").is_dir() {
            assert_eq!(
                normalize_library_path(steamapps),
                steamapps.join("common")
            );
            assert_eq!(
                normalize_library_path(Path::new(r"F:\SteamLibrary")),
                steamapps.join("common")
            );
            let roots = crate::steam::resolve_library_paths(
                r"F:\SteamLibrary\steamapps; F:\SteamLibrary\steamapps\common",
            );
            assert_eq!(roots.len(), 1);
        }
    }
}
