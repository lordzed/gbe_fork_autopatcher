#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod model;
mod patcher;
mod scanner;
mod steam;

use crate::config::{load_config, random_steamid, save_config};
use crate::model::{AppConfig, Game};
use crate::patcher::{
    download_gbe_release, ensure_achievements_json, patch_game, restore_game, PatchInputs,
};
use crate::scanner::scan_games;
use crate::steam::{
    fetch_dlc_names, fetch_steam_info, read_unlocked_achievements, search_steam_appid,
    write_unlocked_achievements,
};
use chrono::TimeZone;
use eframe::egui;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const GREEN: egui::Color32 = egui::Color32::from_rgb(90, 184, 122);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(90, 128, 192);
const YELLOW: egui::Color32 = egui::Color32::from_rgb(196, 152, 42);
const RED: egui::Color32 = egui::Color32::from_rgb(192, 80, 80);
const GRAY: egui::Color32 = egui::Color32::from_rgb(150, 150, 160);
const GREEN_BG: egui::Color32 = egui::Color32::from_rgb(14, 26, 19);

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 780.0])
            .with_min_inner_size([900.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        "gbe_fork Patcher",
        options,
        Box::new(|cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            cc.egui_ctx.style_mut(|s| {
                s.spacing.item_spacing = egui::vec2(8.0, 6.0);
            });
            Box::new(PatcherApp::new())
        }),
    )
}

#[derive(Debug)]
enum WorkerMsg {
    Log(String, String), // level, message
    ScanDone {
        scan_id: u64,
        games: Vec<Game>,
    },
    AppIdFound {
        scan_id: u64,
        index: usize,
        appid: String,
        name: String,
    },
    GameUpdated(usize, Game),
    DllLoaded {
        kind: String,
        bytes: Vec<u8>,
        path: String,
    },
    DownloadStatus(String),
    AchSchemaLoaded {
        game_index: usize,
        schema: Vec<crate::model::Achievement>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Games,
    Achievements,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AchFilter {
    All,
    Unlocked,
    Locked,
}

struct PatcherApp {
    cfg: AppConfig,
    games: Vec<Game>,
    log: Vec<(String, String)>,

    gbe_api64: Option<Vec<u8>>,
    gbe_api32: Option<Vec<u8>>,
    gbe_client64: Option<Vec<u8>>,
    dl_api_status: String,
    dl_client_status: String,

    tab: Tab,
    ach_game: Option<usize>,
    ach_schema: Vec<crate::model::Achievement>,
    ach_state: HashMap<String, Value>,
    ach_filter: AchFilter,
    ach_search: String,

    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    scan_seq: u64,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn state_earned(state: &HashMap<String, Value>, name: &str) -> bool {
    state
        .get(name)
        .and_then(|v| v.get("earned"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn state_time(state: &HashMap<String, Value>, name: &str) -> i64 {
    state
        .get(name)
        .and_then(|v| v.get("earned_time"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

fn set_state(state: &mut HashMap<String, Value>, name: &str, earned: bool, when: i64) {
    state.insert(
        name.to_string(),
        serde_json::json!({ "earned": earned, "earned_time": when }),
    );
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

impl PatcherApp {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let cfg = load_config();
        let mut app = Self {
            cfg,
            games: Vec::new(),
            log: Vec::new(),
            gbe_api64: None,
            gbe_api32: None,
            gbe_client64: None,
            dl_api_status: String::new(),
            dl_client_status: String::new(),
            tab: Tab::Games,
            ach_game: None,
            ach_schema: Vec::new(),
            ach_state: HashMap::new(),
            ach_filter: AchFilter::All,
            ach_search: String::new(),
            tx,
            rx,
            scan_seq: 0,
        };
        app.bootstrap();
        app
    }

    fn bootstrap(&mut self) {
        self.log("info", "gbe_fork Patcher started.");
        self.try_load_saved_dll("api64", self.cfg.dll_api64_path.clone());
        self.try_load_saved_dll("client64", self.cfg.dll_client64_path.clone());

        let libs = steam::find_steam_libraries();
        if !libs.is_empty() {
            let joined = libs
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(";");
            self.cfg.library_path = joined;
            for lib in &libs {
                self.log("act", &format!("Steam library: {}", lib.display()));
            }
            self.scan_async();
        } else {
            self.log("warn", "Steam not found - browse manually.");
        }
    }

    fn log(&mut self, level: &str, msg: &str) {
        self.log.push((level.to_string(), msg.to_string()));
        if self.log.len() > 2000 {
            let drain = self.log.len() - 1500;
            self.log.drain(0..drain);
        }
    }

    fn save_cfg(&mut self) {
        if let Err(e) = save_config(&self.cfg) {
            self.log("err", &format!("Config save failed: {}", e));
        } else {
            self.log("ok", "Config saved.");
        }
    }

    fn try_load_saved_dll(&mut self, kind: &str, path: String) {
        if path.trim().is_empty() {
            return;
        }
        let p = PathBuf::from(&path);
        if !p.is_file() {
            self.log("warn", &format!("Could not reload {}: file missing", path));
            return;
        }
        match std::fs::read(&p) {
            Ok(bytes) => match kind {
                "api64" => {
                    self.gbe_api64 = Some(bytes);
                    self.dl_api_status = format!("Loaded: {}", basename(&path));
                    self.log("ok", &format!("Reloaded {} from config", basename(&path)));
                }
                "client64" => {
                    self.gbe_client64 = Some(bytes);
                    self.dl_client_status = format!("Loaded: {}", basename(&path));
                    self.log("ok", &format!("Reloaded {} from config", basename(&path)));
                }
                _ => {}
            },
            Err(e) => self.log("warn", &format!("Could not reload {}: {}", path, e)),
        }
    }

    fn scan_async(&mut self) {
        let raw = self.cfg.library_path.clone();
        let roots: Vec<PathBuf> = steam::resolve_library_paths(&raw)
            .into_iter()
            .filter(|p| p.is_dir())
            .collect();
        if roots.is_empty() {
            self.log("err", "Invalid library path.");
            return;
        }
        // Keep the normalized path list in the config field.
        self.cfg.library_path = roots
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(";");
        for root in &roots {
            self.log("act", &format!("Scanning {} ...", root.display()));
        }
        self.scan_seq += 1;
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut games: Vec<Game> = Vec::new();
            let mut seen: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for root in &roots {
                for g in scan_games(root) {
                    let key = g.dll_dir.to_lowercase();
                    if seen.insert(key) {
                        games.push(g);
                    }
                }
            }
            let with_id = games
                .iter()
                .filter(|g| !g.appid.trim().is_empty())
                .count();
            let _ = tx.send(WorkerMsg::Log(
                "ok".into(),
                format!(
                    "Found {} game(s), {} with AppID from manifest.",
                    games.len(),
                    with_id
                ),
            ));
            let _ = tx.send(WorkerMsg::ScanDone {
                scan_id,
                games: games.clone(),
            });

            // Automatically resolve AppIDs for games that had no manifest / txt.
            let missing: Vec<usize> = games
                .iter()
                .enumerate()
                .filter(|(_, g)| g.appid.trim().is_empty())
                .map(|(i, _)| i)
                .collect();
            if !missing.is_empty() {
                let _ = tx.send(WorkerMsg::Log(
                    "act".into(),
                    format!(
                        "Searching AppIDs for {} game(s) without one...",
                        missing.len()
                    ),
                ));
                for idx in missing {
                    let game = &games[idx];
                    let clean = if game.clean_name.trim().is_empty() {
                        steam::clean_game_name(&game.name)
                    } else {
                        game.clean_name.clone()
                    };
                    let _ = tx.send(WorkerMsg::Log(
                        "act".into(),
                        format!("  [{}] searching: \"{}\" ...", game.name, clean),
                    ));
                    match search_steam_appid(&clean) {
                        Ok((appid, name)) => {
                            let _ = tx.send(WorkerMsg::Log(
                                "ok".into(),
                                format!("  [{}] -> {} ({})", game.name, name, appid),
                            ));
                            let _ = tx.send(WorkerMsg::AppIdFound {
                                scan_id,
                                index: idx,
                                appid,
                                name,
                            });
                        }
                        Err(_) => {
                            let _ = tx.send(WorkerMsg::Log(
                                "warn".into(),
                                format!("  [{}] no match for \"{}\"", game.name, clean),
                            ));
                        }
                    }
                    thread::sleep(Duration::from_millis(400));
                }
                let _ =
                    tx.send(WorkerMsg::Log("ok".into(), "AppID search done.".into()));
            }
        });
    }

    fn download_gbe_async(&mut self) {
        self.dl_api_status = "Downloading...".to_string();
        self.log("act", "Downloading latest gbe_fork release...");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerMsg::DownloadStatus(
                "Connecting to GitHub...".into(),
            ));
            match download_gbe_release() {
                Ok(d) => {
                    if let Some(bytes) = d.api64.clone() {
                        match patcher::cache_downloaded_api64(&bytes) {
                            Ok(path) => {
                                let p = path.to_string_lossy().to_string();
                                let _ = tx.send(WorkerMsg::DllLoaded {
                                    kind: "api64".into(),
                                    bytes,
                                    path: p.clone(),
                                });
                                let _ = tx.send(WorkerMsg::Log(
                                    "ok".into(),
                                    format!("steam_api64.dll extracted: {}", p),
                                ));
                            }
                            Err(e) => {
                                let _ = tx.send(WorkerMsg::DllLoaded {
                                    kind: "api64".into(),
                                    bytes,
                                    path: String::new(),
                                });
                                let _ = tx.send(WorkerMsg::Log(
                                    "warn".into(),
                                    format!("Downloaded steam_api64.dll but failed to cache: {}", e),
                                ));
                            }
                        }
                    }
                    if let Some(bytes) = d.api32 {
                        let _ = tx.send(WorkerMsg::DllLoaded {
                            kind: "api32".into(),
                            bytes,
                            path: String::new(),
                        });
                        let _ = tx.send(WorkerMsg::Log(
                            "ok".into(),
                            "steam_api.dll extracted".into(),
                        ));
                    }
                    let _ = tx.send(WorkerMsg::DownloadStatus("Downloaded!".into()));
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::Log(
                        "err".into(),
                        format!("Download failed: {}", e),
                    ));
                    let _ = tx.send(WorkerMsg::DownloadStatus(format!("Error: {}", e)));
                }
            }
        });
    }

    fn load_dll_dialog(&mut self, kind: &str) {
        let title = match kind {
            "api64" => "Select gbe_fork steam_api64.dll",
            "client64" => "Select gbe_fork steamclient64.dll",
            _ => "Select DLL",
        };
        if let Some(path) = rfd::FileDialog::new()
            .set_title(title)
            .add_filter("DLL", &["dll"])
            .pick_file()
        {
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let p = path.to_string_lossy().to_string();
                    match kind {
                        "api64" => {
                            self.gbe_api64 = Some(bytes);
                            self.cfg.dll_api64_path = p.clone();
                            self.dl_api_status = format!("Loaded: {}", basename(&p));
                            self.log("ok", &format!("steam_api64.dll loaded: {}", p));
                        }
                        "client64" => {
                            self.gbe_client64 = Some(bytes);
                            self.cfg.dll_client64_path = p.clone();
                            self.dl_client_status = format!("Loaded: {}", basename(&p));
                            self.log("ok", &format!("steamclient64.dll loaded: {}", p));
                        }
                        _ => {}
                    }
                    self.save_cfg();
                }
                Err(e) => self.log("err", &format!("Failed to read {}: {}", path.display(), e)),
            }
        }
    }

    fn patch_one_async(&mut self, index: usize) {
        let Some(game) = self.games.get(index).cloned() else {
            return;
        };
        let username = self.cfg.username.clone();
        let steamid = self.cfg.steamid.clone();
        let api64 = self.gbe_api64.clone();
        let api32 = self.gbe_api32.clone();
        let client64 = self.gbe_client64.clone();
        let api_key = config::active_api_key(&self.cfg);
        let tx = self.tx.clone();
        thread::spawn(move || {
            match patch_game(PatchInputs {
                game: &game,
                username: &username,
                steamid: &steamid,
                gbe_api64: api64.as_deref(),
                gbe_api32: api32.as_deref(),
                gbe_client64: client64.as_deref(),
            }) {
                Ok(r) => {
                    for (lvl, msg) in r.messages {
                        let _ = tx.send(WorkerMsg::Log(lvl, msg));
                    }
                    let mut g = game.clone();
                    g.patched = true;
                    g.has_bak64 = true;
                    if g.has_client {
                        g.has_bak_client = true;
                    }
                    if !g.appid.trim().is_empty() {
                        let mut log_cb =
                            |m: String| {
                                let _ = tx.send(WorkerMsg::Log("act".into(), m));
                            };
                        if let Ok(n) = ensure_achievements_json(&g, &api_key, &mut log_cb) {
                            if n > 0 {
                                let _ = tx.send(WorkerMsg::Log(
                                    "ok".into(),
                                    format!(
                                        "  [{}] achievements.json written ({} entries)",
                                        g.name, n
                                    ),
                                ));
                            }
                        }
                    }
                    let _ = tx.send(WorkerMsg::GameUpdated(index, g));
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::Log("err".into(), e));
                }
            }
        });
    }

    fn restore_one_async(&mut self, index: usize) {
        let Some(game) = self.games.get(index).cloned() else {
            return;
        };
        let tx = self.tx.clone();
        thread::spawn(move || {
            match restore_game(&game) {
                Ok(r) => {
                    for (lvl, msg) in r.messages {
                        let _ = tx.send(WorkerMsg::Log(lvl, msg));
                    }
                    let mut g = game.clone();
                    g.patched = false;
                    g.has_bak64 = false;
                    g.has_bak32 = false;
                    g.has_bak_client = false;
                    let _ = tx.send(WorkerMsg::GameUpdated(index, g));
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::Log(
                        "err".into(),
                        format!("[{}] restore failed: {}", game.name, e),
                    ));
                }
            }
        });
    }

    fn patch_all_async(&mut self) {
        let targets: Vec<usize> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| !g.patched)
            .map(|(i, _)| i)
            .collect();
        self.log(
            "act",
            &format!("Patching {} game(s)...", targets.len()),
        );
        let games = self.games.clone();
        let username = self.cfg.username.clone();
        let steamid = self.cfg.steamid.clone();
        let api64 = self.gbe_api64.clone();
        let api32 = self.gbe_api32.clone();
        let client64 = self.gbe_client64.clone();
        let api_key = config::active_api_key(&self.cfg);
        let tx = self.tx.clone();
        thread::spawn(move || {
            for idx in targets {
                let Some(game) = games.get(idx).cloned() else {
                    continue;
                };
                match patch_game(PatchInputs {
                    game: &game,
                    username: &username,
                    steamid: &steamid,
                    gbe_api64: api64.as_deref(),
                    gbe_api32: api32.as_deref(),
                    gbe_client64: client64.as_deref(),
                }) {
                    Ok(r) => {
                        for (lvl, msg) in r.messages {
                            let _ = tx.send(WorkerMsg::Log(lvl, msg));
                        }
                        let mut g = game.clone();
                        g.patched = true;
                        g.has_bak64 = true;
                        if g.has_client {
                            g.has_bak_client = true;
                        }
                        if !g.appid.trim().is_empty() {
                            let mut log_cb = |m: String| {
                                let _ = tx.send(WorkerMsg::Log("act".into(), m));
                            };
                            if let Ok(n) = ensure_achievements_json(&g, &api_key, &mut log_cb) {
                                if n > 0 {
                                    let _ = tx.send(WorkerMsg::Log(
                                        "ok".into(),
                                        format!(
                                            "  [{}] achievements.json written ({} entries)",
                                            g.name, n
                                        ),
                                    ));
                                }
                            }
                        }
                        let _ = tx.send(WorkerMsg::GameUpdated(idx, g));
                    }
                    Err(e) => {
                        let _ = tx.send(WorkerMsg::Log("err".into(), e));
                    }
                }
            }
            let _ = tx.send(WorkerMsg::Log("ok".into(), "Patch all done.".into()));
        });
    }

    fn restore_all_async(&mut self) {
        let targets: Vec<usize> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.patched)
            .map(|(i, _)| i)
            .collect();
        self.log(
            "act",
            &format!("Restoring {} game(s)...", targets.len()),
        );
        let games = self.games.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            for idx in targets {
                let Some(game) = games.get(idx).cloned() else {
                    continue;
                };
                match restore_game(&game) {
                    Ok(r) => {
                        for (lvl, msg) in r.messages {
                            let _ = tx.send(WorkerMsg::Log(lvl, msg));
                        }
                        let mut g = game.clone();
                        g.patched = false;
                        g.has_bak64 = false;
                        g.has_bak32 = false;
                        g.has_bak_client = false;
                        let _ = tx.send(WorkerMsg::GameUpdated(idx, g));
                    }
                    Err(e) => {
                        let _ = tx.send(WorkerMsg::Log(
                            "err".into(),
                            format!("[{}] restore failed: {}", game.name, e),
                        ));
                    }
                }
            }
            let _ = tx.send(WorkerMsg::Log("ok".into(), "Restore all done.".into()));
        });
    }

    fn fetch_one_async(&mut self, index: usize) {
        let Some(game) = self.games.get(index).cloned() else {
            return;
        };
        let appid = game.appid.trim().to_string();
        if appid.is_empty() {
            self.log(
                "warn",
                &format!("  [{}] no AppID - enter one manually.", game.name),
            );
            return;
        }
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerMsg::Log(
                "act".into(),
                format!(
                    "  [{}] fetching Steam info for AppID {}...",
                    game.name, appid
                ),
            ));
            match fetch_steam_info(&appid) {
                Ok((name, dlcs)) => {
                    let mut g = game.clone();
                    if !name.trim().is_empty() {
                        g.acf_name = name.clone();
                    }
                    let ids: Vec<String> = dlcs.iter().map(|(id, _)| id.clone()).collect();
                    if !ids.is_empty() {
                        let _ = tx.send(WorkerMsg::Log(
                            "act".into(),
                            format!(
                                "  [{}] found {} DLC(s), fetching names...",
                                g.name,
                                ids.len()
                            ),
                        ));
                        let names = fetch_dlc_names(&ids);
                        g.dlcs = ids
                            .iter()
                            .map(|did| {
                                (
                                    did.clone(),
                                    names.get(did).cloned().unwrap_or_else(|| format!("DLC_{}", did)),
                                )
                            })
                            .collect();
                    } else {
                        g.dlcs = Vec::new();
                    }
                    g.steam_fetched = true;
                    g.appid = appid;
                    let _ = tx.send(WorkerMsg::Log(
                        "ok".into(),
                        format!("  [{}] OK - {} | {} DLC(s)", g.name, name, g.dlcs.len()),
                    ));
                    let _ = tx.send(WorkerMsg::GameUpdated(index, g));
                }
                Err(e) => {
                    let (lvl, text) = if e == "Steam API returned no data." {
                        ("warn", format!("  [{}] Steam API returned no data.", game.name))
                    } else {
                        ("err", format!("  [{}] fetch failed: {}", game.name, e))
                    };
                    let _ = tx.send(WorkerMsg::Log(lvl.into(), text));
                }
            }
        });
    }

    fn fetch_all_async(&mut self) {
        self.log(
            "act",
            &format!("Fetching Steam info for {} game(s)...", self.games.len()),
        );
        let games = self.games.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            for (i, game) in games.iter().enumerate() {
                let appid = game.appid.trim().to_string();
                if appid.is_empty() {
                    let _ = tx.send(WorkerMsg::Log(
                        "warn".into(),
                        format!("  [{}] skipped - no AppID", game.name),
                    ));
                    continue;
                }
                match fetch_steam_info(&appid) {
                    Ok((name, dlcs)) => {
                        let mut g = game.clone();
                        if !name.trim().is_empty() {
                            g.acf_name = name.clone();
                        }
                        let ids: Vec<String> = dlcs.iter().map(|(id, _)| id.clone()).collect();
                        if !ids.is_empty() {
                            let names = fetch_dlc_names(&ids);
                            g.dlcs = ids
                                .iter()
                                .map(|did| {
                                    (
                                        did.clone(),
                                        names
                                            .get(did)
                                            .cloned()
                                            .unwrap_or_else(|| format!("DLC_{}", did)),
                                    )
                                })
                                .collect();
                        } else {
                            g.dlcs = Vec::new();
                        }
                        g.steam_fetched = true;
                        g.appid = appid;
                        let _ = tx.send(WorkerMsg::Log(
                            "ok".into(),
                            format!("  [{}] {} | {} DLC(s)", g.name, name, g.dlcs.len()),
                        ));
                        let _ = tx.send(WorkerMsg::GameUpdated(i, g));
                        thread::sleep(Duration::from_millis(500));
                    }
                    Err(e) => {
                        let _ = tx.send(WorkerMsg::Log(
                            "err".into(),
                            format!("  [{}] {}", game.name, e),
                        ));
                    }
                }
            }
            let _ = tx.send(WorkerMsg::Log("ok".into(), "Steam fetch complete.".into()));
        });
    }

    fn search_one_async(&mut self, index: usize) {
        let Some(game) = self.games.get(index).cloned() else {
            return;
        };
        let clean = if game.clean_name.trim().is_empty() {
            steam::clean_game_name(&game.name)
        } else {
            game.clean_name.clone()
        };
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerMsg::Log(
                "act".into(),
                format!("  [{}] searching: \"{}\" ...", game.name, clean),
            ));
            match search_steam_appid(&clean) {
                Ok((appid, name)) => {
                    let _ = tx.send(WorkerMsg::Log(
                        "ok".into(),
                        format!("  [{}] -> {} ({})", game.name, name, appid),
                    ));
                    let _ = tx.send(WorkerMsg::AppIdFound {
                        scan_id,
                        index,
                        appid,
                        name,
                    });
                }
                Err(_) => {
                    let _ = tx.send(WorkerMsg::Log(
                        "warn".into(),
                        format!("  [{}] no match for \"{}\"", game.name, clean),
                    ));
                }
            }
        });
    }

    fn search_all_async(&mut self) {
        let missing: Vec<usize> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.appid.trim().is_empty())
            .map(|(i, _)| i)
            .collect();
        self.log(
            "act",
            &format!(
                "Searching AppIDs for {} game(s) without one...",
                missing.len()
            ),
        );
        let scan_id = self.scan_seq;
        let games = self.games.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            for idx in missing {
                let Some(game) = games.get(idx).cloned() else {
                    continue;
                };
                let clean = if game.clean_name.trim().is_empty() {
                    steam::clean_game_name(&game.name)
                } else {
                    game.clean_name.clone()
                };
                match search_steam_appid(&clean) {
                    Ok((appid, name)) => {
                        let _ = tx.send(WorkerMsg::Log(
                            "ok".into(),
                            format!("  [{}] -> {} ({})", game.name, name, appid),
                        ));
                        let _ = tx.send(WorkerMsg::AppIdFound {
                            scan_id,
                            index: idx,
                            appid,
                            name,
                        });
                    }
                    Err(_) => {
                        let _ = tx.send(WorkerMsg::Log(
                            "warn".into(),
                            format!("  [{}] no match for \"{}\"", game.name, clean),
                        ));
                    }
                }
                thread::sleep(Duration::from_millis(400));
            }
            let _ = tx.send(WorkerMsg::Log("ok".into(), "AppID search done.".into()));
        });
    }

    fn ach_load_game(&mut self, index: usize) {
        let Some(g) = self.games.get(index).cloned() else {
            return;
        };
        self.ach_game = Some(index);
        let schema_path = PathBuf::from(&g.dll_dir)
            .join("steam_settings")
            .join("achievements.json");
        if schema_path.is_file() {
            let parsed = std::fs::read_to_string(&schema_path)
                .ok()
                .and_then(|d| serde_json::from_str::<Vec<crate::model::Achievement>>(&d).ok());
            match parsed {
                Some(schema) => {
                    self.ach_schema = schema;
                    self.log(
                        "ok",
                        &format!(
                            "[ach] loaded schema from steam_settings ({} achievements)",
                            self.ach_schema.len()
                        ),
                    );
                }
                None => self.ach_schema = Vec::new(),
            }
        } else {
            self.ach_schema = Vec::new();
        }
        self.ach_state = if g.appid.trim().is_empty() {
            HashMap::new()
        } else {
            read_unlocked_achievements(g.appid.trim())
        };
    }

    fn ach_fetch_schema_async(&mut self, index: usize) {
        let Some(g) = self.games.get(index).cloned() else {
            return;
        };
        let appid = g.appid.trim().to_string();
        if appid.is_empty() {
            self.log(
                "warn",
                "[ach] game has no AppID - fetch info or enter it manually",
            );
            return;
        }
        let api_key = config::active_api_key(&self.cfg);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerMsg::Log(
                "act".into(),
                format!("[ach] fetching schema for AppID {}...", appid),
            ));
            let mut schema = steam::fetch_achievements_schema(&appid, &api_key);
            if schema.is_empty() {
                let _ = tx.send(WorkerMsg::Log(
                    "warn".into(),
                    "[ach] no achievements found (game may have no achievements or API unavailable)"
                        .into(),
                ));
                return;
            }
            let sd_dir = PathBuf::from(&g.dll_dir).join("steam_settings");
            let images_dir = sd_dir.join("images");
            let _ = tx.send(WorkerMsg::Log(
                "act".into(),
                format!("[ach] downloading {} achievement icons...", schema.len()),
            ));
            steam::download_achievement_images(&mut schema, &images_dir, |m| {
                let _ = tx.send(WorkerMsg::Log("act".into(), m));
            });
            let _ = std::fs::create_dir_all(&sd_dir);
            let sd_path = sd_dir.join("achievements.json");
            if let Ok(data) = serde_json::to_string_pretty(&schema) {
                let _ = std::fs::write(&sd_path, data);
            }
            let _ = tx.send(WorkerMsg::Log(
                "ok".into(),
                format!(
                    "[ach] wrote {} achievements -> {}",
                    schema.len(),
                    sd_path.display()
                ),
            ));
            let _ = tx.send(WorkerMsg::AchSchemaLoaded {
                game_index: index,
                schema,
            });
        });
    }

    fn ach_reload_saves(&mut self) {
        let Some(idx) = self.ach_game else {
            return;
        };
        let appid = match self.games.get(idx) {
            Some(g) => g.appid.trim().to_string(),
            None => return,
        };
        if !appid.is_empty() {
            self.ach_state = read_unlocked_achievements(&appid);
        }
    }

    fn ach_set(&mut self, name: String, unlock: bool) {
        let Some(idx) = self.ach_game else {
            return;
        };
        let appid = match self.games.get(idx) {
            Some(g) => g.appid.trim().to_string(),
            None => return,
        };
        if appid.is_empty() {
            self.log("warn", "[ach] no AppID for this game");
            return;
        }
        let when = if unlock { now_secs() } else { 0 };
        set_state(&mut self.ach_state, &name, unlock, when);
        if unlock {
            self.log("ok", &format!("[ach] unlocked: {}", name));
        } else {
            self.log("warn", &format!("[ach] locked: {}", name));
        }
        if let Err(e) = write_unlocked_achievements(&appid, &self.ach_state) {
            self.log("err", &format!("[ach] could not write save: {}", e));
        }
    }

    fn ach_unlock_all(&mut self) {
        let Some(idx) = self.ach_game else {
            return;
        };
        let appid = match self.games.get(idx) {
            Some(g) => g.appid.trim().to_string(),
            None => return,
        };
        if appid.is_empty() || self.ach_schema.is_empty() {
            self.log("warn", "[ach] no schema or AppID");
            return;
        }
        let now = now_secs();
        let names: Vec<String> = self.ach_schema.iter().map(|a| a.name.clone()).collect();
        for n in &names {
            set_state(&mut self.ach_state, n, true, now);
        }
        if let Err(e) = write_unlocked_achievements(&appid, &self.ach_state) {
            self.log("err", &format!("[ach] could not write save: {}", e));
        }
        self.log(
            "ok",
            &format!("[ach] unlocked all {} achievements", names.len()),
        );
    }

    fn ach_lock_all(&mut self) {
        let Some(idx) = self.ach_game else {
            return;
        };
        let appid = match self.games.get(idx) {
            Some(g) => g.appid.trim().to_string(),
            None => return,
        };
        if appid.is_empty() || self.ach_schema.is_empty() {
            self.log("warn", "[ach] no schema or AppID");
            return;
        }
        let names: Vec<String> = self.ach_schema.iter().map(|a| a.name.clone()).collect();
        for n in &names {
            set_state(&mut self.ach_state, n, false, 0);
        }
        if let Err(e) = write_unlocked_achievements(&appid, &self.ach_state) {
            self.log("err", &format!("[ach] could not write save: {}", e));
        }
        self.log(
            "warn",
            &format!("[ach] locked all {} achievements", names.len()),
        );
    }

    fn drain_worker_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Log(level, m) => self.log(&level, &m),
                WorkerMsg::ScanDone { scan_id, games } => {
                    if scan_id != self.scan_seq {
                        continue;
                    }
                    self.games = games;
                    self.ach_game = None;
                    self.ach_schema.clear();
                    self.ach_state.clear();
                    if !self.games.is_empty() {
                        self.ach_load_game(0);
                    }
                }
                WorkerMsg::AppIdFound {
                    scan_id,
                    index,
                    appid,
                    name,
                } => {
                    if scan_id != self.scan_seq {
                        continue;
                    }
                    let mut newly_set: Option<String> = None;
                    if let Some(g) = self.games.get_mut(index) {
                        if g.appid.trim().is_empty() {
                            g.appid = appid;
                            if !name.trim().is_empty() {
                                g.acf_name = name;
                            }
                            newly_set = Some(g.appid.clone());
                        }
                    }
                    if self.ach_game == Some(index) {
                        if let Some(appid_now) = newly_set {
                            self.ach_state = read_unlocked_achievements(&appid_now);
                        }
                    }
                }
                WorkerMsg::GameUpdated(i, g) => {
                    if i < self.games.len() {
                        self.games[i] = g;
                    }
                }
                WorkerMsg::DllLoaded { kind, bytes, path } => match kind.as_str() {
                    "api64" => {
                        self.gbe_api64 = Some(bytes);
                        if !path.is_empty() {
                            self.cfg.dll_api64_path = path;
                            let _ = save_config(&self.cfg);
                            self.log("ok", "Config saved.");
                            self.dl_api_status = "Downloaded!".to_string();
                        }
                    }
                    "api32" => {
                        self.gbe_api32 = Some(bytes);
                    }
                    "client64" => {
                        self.gbe_client64 = Some(bytes);
                        if !path.is_empty() {
                            self.cfg.dll_client64_path = path;
                            let _ = save_config(&self.cfg);
                        }
                    }
                    _ => {}
                },
                WorkerMsg::DownloadStatus(s) => self.dl_api_status = s,
                WorkerMsg::AchSchemaLoaded { game_index, schema } => {
                    if self.ach_game == Some(game_index) {
                        self.ach_schema = schema;
                        if let Some(g) = self.games.get(game_index) {
                            let appid = g.appid.trim().to_string();
                            if !appid.is_empty() {
                                self.ach_state = read_unlocked_achievements(&appid);
                            }
                        }
                    }
                }
            }
        }
    }

    fn ui_games(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let n = self.games.len();
            ui.label(format!("{} game{} found", n, if n == 1 { "" } else { "s" }));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("restore ALL").clicked() {
                    self.restore_all_async();
                }
                if ui.button("patch ALL").clicked() {
                    self.patch_all_async();
                }
            });
        });
        ui.separator();

        if self.games.is_empty() {
            ui.label("No games found. Select a Steam library and scan.");
            return;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            let mut action_patch: Option<usize> = None;
            let mut action_restore: Option<usize> = None;
            let mut action_fetch: Option<usize> = None;
            let mut action_search: Option<usize> = None;

            for i in 0..self.games.len() {
                let (
                    name,
                    display_name,
                    appid,
                    dll_dir,
                    game_path,
                    has64,
                    has32,
                    has_client,
                    has_bak,
                    patched,
                    clean,
                    steam_fetched,
                    dlc_count,
                ) = {
                    let g = &self.games[i];
                    (
                        g.name.clone(),
                        if g.acf_name.trim().is_empty() {
                            g.name.clone()
                        } else {
                            g.acf_name.clone()
                        },
                        g.appid.clone(),
                        g.dll_dir.clone(),
                        g.path.clone(),
                        g.has64,
                        g.has32,
                        g.has_client,
                        g.has_bak64 || g.has_bak32 || g.has_bak_client,
                        g.patched,
                        g.clean_name.clone(),
                        g.steam_fetched,
                        g.dlcs.len(),
                    )
                };

                let rel = Path::new(&dll_dir)
                    .strip_prefix(Path::new(&game_path))
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let dll_info = if rel.is_empty() || rel == "." {
                    "dll in: root".to_string()
                } else {
                    format!("dll in: {}", rel)
                };
                let mut bits: Vec<&str> = Vec::new();
                if has64 {
                    bits.push("steam_api64");
                }
                if has32 {
                    bits.push("steam_api");
                }
                if has_client {
                    bits.push("steamclient64");
                }
                if has_bak {
                    bits.push(".bak");
                }

                egui::Frame::group(ui.style())
                    .fill(if patched {
                        GREEN_BG
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let letter = name
                                .chars()
                                .next()
                                .map(|c| c.to_uppercase().to_string())
                                .unwrap_or_else(|| "?".to_string());
                            ui.label(egui::RichText::new(letter).strong().color(ACCENT));
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(&display_name)
                                        .strong()
                                        .color(if patched { GREEN } else { GRAY }),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}  |  {}",
                                        dll_info,
                                        bits.join(" ")
                                    ))
                                    .small()
                                    .weak(),
                                );
                                if !clean.is_empty()
                                    && clean.to_lowercase() != name.to_lowercase()
                                {
                                    ui.label(
                                        egui::RichText::new(format!("search: {}", clean))
                                            .small()
                                            .color(YELLOW),
                                    );
                                }
                                ui.horizontal(|ui| {
                                    ui.label("AppID:");
                                    let mut a = appid.clone();
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut a)
                                                .desired_width(90.0),
                                        )
                                        .changed()
                                    {
                                        if let Some(gm) = self.games.get_mut(i) {
                                            gm.appid = a.clone();
                                        }
                                    }
                                    let dlc_text = if steam_fetched {
                                        format!("{} DLCs", dlc_count)
                                    } else {
                                        "not fetched".to_string()
                                    };
                                    ui.label(
                                        egui::RichText::new(dlc_text).small().color(if dlc_count
                                            > 0
                                        {
                                            GREEN
                                        } else {
                                            GRAY
                                        }),
                                    );
                                });
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let (s_txt, s_col) = if patched {
                                        ("patched", GREEN)
                                    } else {
                                        ("stock", ACCENT)
                                    };
                                    ui.label(egui::RichText::new(s_txt).small().color(s_col));
                                    if ui.button("fetch").clicked() {
                                        action_fetch = Some(i);
                                    }
                                    if appid.trim().is_empty() && ui.button("find ID").clicked() {
                                        action_search = Some(i);
                                    }
                                    if patched {
                                        if ui.button("restore").clicked() {
                                            action_restore = Some(i);
                                        }
                                    } else if ui.button("patch").clicked() {
                                        action_patch = Some(i);
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(4.0);
            }

            if let Some(i) = action_patch {
                self.patch_one_async(i);
            }
            if let Some(i) = action_restore {
                self.restore_one_async(i);
            }
            if let Some(i) = action_fetch {
                self.fetch_one_async(i);
            }
            if let Some(i) = action_search {
                self.search_one_async(i);
            }
        });
    }

    fn ui_achievements(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Game:");
            let labels: Vec<String> = self
                .games
                .iter()
                .map(|g| {
                    let n = if g.acf_name.trim().is_empty() {
                        g.name.clone()
                    } else {
                        g.acf_name.clone()
                    };
                    let a = if g.appid.trim().is_empty() {
                        "?"
                    } else {
                        g.appid.as_str()
                    };
                    format!("{}  [{}]", n, a)
                })
                .collect();
            let selected = self.ach_game;
            let current = selected
                .and_then(|i| labels.get(i).cloned())
                .unwrap_or_else(|| "- select a game -".to_string());
            let mut changed = None;
            egui::ComboBox::from_id_source("ach_game_combo")
                .selected_text(current)
                .width(320.0)
                .show_ui(ui, |ui| {
                    for (i, label) in labels.iter().enumerate() {
                        if ui.selectable_label(selected == Some(i), label).clicked() {
                            changed = Some(i);
                        }
                    }
                });
            if let Some(i) = changed {
                self.ach_load_game(i);
            }

            if ui.button("fetch schema").clicked() {
                if let Some(i) = self.ach_game {
                    self.ach_fetch_schema_async(i);
                }
            }
            if ui.button("reload saves").clicked() {
                self.ach_reload_saves();
            }
        });

        ui.horizontal(|ui| {
            ui.label("search:");
            ui.text_edit_singleline(&mut self.ach_search);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut do_lock_all = false;
                let mut do_unlock_all = false;
                if ui.button("lock ALL").clicked() {
                    do_lock_all = true;
                }
                if ui.button("unlock ALL").clicked() {
                    do_unlock_all = true;
                }
                ui.selectable_value(&mut self.ach_filter, AchFilter::Locked, "locked");
                ui.selectable_value(&mut self.ach_filter, AchFilter::Unlocked, "unlocked");
                ui.selectable_value(&mut self.ach_filter, AchFilter::All, "all");
                if do_unlock_all {
                    self.ach_unlock_all();
                }
                if do_lock_all {
                    self.ach_lock_all();
                }
            });
        });

        if self.ach_schema.is_empty() {
            ui.separator();
            ui.label(
                "Select a game and click \"fetch schema\" to load achievements.",
            );
            return;
        }

        let total = self.ach_schema.len();
        let unlocked = self
            .ach_schema
            .iter()
            .filter(|a| state_earned(&self.ach_state, &a.name))
            .count();

        let schema = self.ach_schema.clone();
        let state = self.ach_state.clone();
        let query = self.ach_search.to_lowercase();
        let filt = self.ach_filter;
        let settings_dir = self
            .ach_game
            .and_then(|i| self.games.get(i))
            .map(|g| PathBuf::from(&g.dll_dir).join("steam_settings"));
        let mut visible = Vec::new();
        for a in &schema {
            let earned = state_earned(&state, &a.name);
            if filt == AchFilter::Unlocked && !earned {
                continue;
            }
            if filt == AchFilter::Locked && earned {
                continue;
            }
            if !query.is_empty() {
                let hay = format!(
                    "{} {} {}",
                    a.display_name.to_lowercase(),
                    a.description.to_lowercase(),
                    a.name.to_lowercase()
                );
                if !hay.contains(&query) {
                    continue;
                }
            }
            visible.push(a.clone());
        }

        ui.label(
            egui::RichText::new(format!(
                "  {}/{} unlocked  |  showing {}",
                unlocked,
                total,
                visible.len()
            ))
            .small()
            .weak(),
        );
        ui.separator();

        egui::ScrollArea::vertical().show(ui, |ui| {
            let mut action: Option<(String, bool)> = None;
            for a in &visible {
                let earned = state_earned(&state, &a.name);
                let e_time = state_time(&state, &a.name);
                let hidden = a.hidden == "1";
                let mut desc = a.description.clone();
                if hidden && desc.is_empty() {
                    desc = "(hidden achievement)".to_string();
                }
                egui::Frame::group(ui.style())
                    .fill(if earned {
                        GREEN_BG
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let icon_rel = if earned {
                                a.icon.as_str()
                            } else if a.icongray.is_empty() {
                                a.icon.as_str()
                            } else {
                                a.icongray.as_str()
                            };
                            let mut drew_icon = false;
                            if !icon_rel.is_empty() && !icon_rel.starts_with("http") {
                                if let Some(dir) = &settings_dir {
                                    let p = dir.join(icon_rel.replace('/', "\\"));
                                    if p.is_file() {
                                        let uri = format!(
                                            "file://{}",
                                            p.to_string_lossy().replace('\\', "/")
                                        );
                                        ui.add(
                                            egui::Image::new(uri)
                                                .max_size(egui::vec2(36.0, 36.0)),
                                        );
                                        drew_icon = true;
                                    }
                                }
                            }
                            if !drew_icon {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(36.0, 36.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(
                                    rect,
                                    2.0,
                                    if earned { GREEN } else { GRAY },
                                );
                            }
                            ui.vertical(|ui| {
                                let title = if a.display_name.trim().is_empty() {
                                    a.name.clone()
                                } else {
                                    a.display_name.clone()
                                };
                                ui.label(
                                    egui::RichText::new(title)
                                        .strong()
                                        .color(if earned { GREEN } else { GRAY }),
                                );
                                if !desc.is_empty() {
                                    ui.label(egui::RichText::new(desc).small().weak());
                                }
                                if earned && e_time > 0 {
                                    if let Some(dt) =
                                        chrono::Local.timestamp_opt(e_time, 0).single()
                                    {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "unlocked: {}",
                                                dt.format("%Y-%m-%d %H:%M")
                                            ))
                                            .small()
                                            .color(ACCENT),
                                        );
                                    }
                                }
                                ui.label(egui::RichText::new(&a.name).small().weak());
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if earned {
                                        if ui.button("lock").clicked() {
                                            action = Some((a.name.clone(), false));
                                        }
                                    } else if ui.button("unlock").clicked() {
                                        action = Some((a.name.clone(), true));
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(2.0);
            }
            if let Some((name, unlock)) = action {
                self.ach_set(name, unlock);
            }
        });
    }
}

impl eframe::App for PatcherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_worker_messages();

        egui::TopBottomPanel::top("hdr").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("gbe_fork")
                        .heading()
                        .color(ACCENT),
                );
                ui.label(egui::RichText::new("// auto patcher").weak());
            });
        });

        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .default_height(150.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("LOG").small().weak());
                    if ui.small_button("clear").clicked() {
                        self.log.clear();
                    }
                });
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for (lvl, msg) in &self.log {
                            let color = match lvl.as_str() {
                                "ok" => GREEN,
                                "err" => RED,
                                "warn" => YELLOW,
                                "act" => ACCENT,
                                _ => GRAY,
                            };
                            ui.colored_label(color, msg);
                        }
                    });
            });

        egui::SidePanel::left("left")
            .default_width(285.0)
            .resizable(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.label(egui::RichText::new("PROFILE").small().weak());
                    ui.label("Username");
                    ui.text_edit_singleline(&mut self.cfg.username);
                    ui.label("Steam ID 64");
                    ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut self.cfg.steamid);
                        if ui.button("random ID").clicked() {
                            self.cfg.steamid = random_steamid();
                        }
                    });

                    ui.separator();
                    ui.label(
                        egui::RichText::new("steam_api64.dll  (gbe_fork)")
                            .small()
                            .weak(),
                    );
                    let api_loaded = self.gbe_api64.is_some();
                    ui.colored_label(
                        if api_loaded { GREEN } else { RED },
                        if api_loaded { "loaded" } else { "not loaded" },
                    );
                    if ui.button("download latest").clicked() {
                        self.download_gbe_async();
                    }
                    if ui.button("load steam_api64.dll").clicked() {
                        self.load_dll_dialog("api64");
                    }
                    if !self.dl_api_status.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.dl_api_status)
                                .small()
                                .color(YELLOW),
                        );
                    }

                    ui.separator();
                    ui.label(
                        egui::RichText::new("steamclient64.dll  (gbe_fork)")
                            .small()
                            .weak(),
                    );
                    let client_loaded = self.gbe_client64.is_some();
                    ui.colored_label(
                        if client_loaded { GREEN } else { RED },
                        if client_loaded { "loaded" } else { "not loaded" },
                    );
                    if ui.button("load steamclient64.dll").clicked() {
                        self.load_dll_dialog("client64");
                    }
                    if !self.dl_client_status.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.dl_client_status)
                                .small()
                                .color(YELLOW),
                        );
                    }

                    ui.separator();
                    ui.label(egui::RichText::new("STEAM API KEY").small().weak());
                    ui.text_edit_singleline(&mut self.cfg.steam_api_key);
                    ui.label(
                        egui::RichText::new("used for achievement schema fetching")
                            .small()
                            .weak(),
                    );

                    ui.separator();
                    ui.label(egui::RichText::new("STEAM LIBRARY").small().weak());
                    ui.text_edit_singleline(&mut self.cfg.library_path);
                    ui.label(
                        egui::RichText::new("separate multiple libraries with ;")
                            .small()
                            .weak(),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("browse").clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .set_title("Select Steam steamapps/common folder")
                                .pick_folder()
                            {
                                self.cfg.library_path = p.to_string_lossy().to_string();
                                self.save_cfg();
                                self.scan_async();
                            }
                        }
                        if ui.button("scan games").clicked() {
                            self.scan_async();
                        }
                    });

                    ui.separator();
                    ui.label(egui::RichText::new("STEAM DB AUTO-FETCH").small().weak());
                    ui.label(
                        egui::RichText::new(
                            "Reads AppID from .acf manifests,\nthen fetches name + DLC list\nfrom store.steampowered.com",
                        )
                        .small()
                        .weak(),
                    );
                    if ui.button("fetch ALL from Steam").clicked() {
                        self.fetch_all_async();
                    }
                    if ui.button("search AppIDs by name").clicked() {
                        self.search_all_async();
                    }
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Games, " games ");
                ui.selectable_value(&mut self.tab, Tab::Achievements, " achievements ");
            });
            ui.separator();
            match self.tab {
                Tab::Games => self.ui_games(ui),
                Tab::Achievements => self.ui_achievements(ui),
            }
        });

        ctx.request_repaint_after(Duration::from_millis(300));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = save_config(&self.cfg);
    }
}
