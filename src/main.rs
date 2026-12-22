#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use chrono::TimeZone;
use eframe::egui;
use gbe_fork_autopatcher::config::{self, load_config, random_steamid, save_config};
use gbe_fork_autopatcher::model::{Achievement, AppConfig, Game, LogLevel};
use gbe_fork_autopatcher::patcher::{
    self, download_gbe_release, ensure_achievements_json, patch_game, restore_game, PatchInputs,
    PatchResult,
};
use gbe_fork_autopatcher::scanner::scan_games;
use gbe_fork_autopatcher::steam::{
    self, fetch_dlc_names, fetch_steam_info, read_unlocked_achievements, search_steam_appid,
    write_unlocked_achievements, SteamInfoError,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DllKind {
    Api64,
    Api32,
    Client64,
}

#[derive(Debug)]
enum WorkerMsg {
    Log(LogLevel, String),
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
    /// `scan_id` lets the UI drop updates produced for an outdated scan.
    GameUpdated {
        scan_id: u64,
        index: usize,
        game: Game,
    },
    DllLoaded {
        kind: DllKind,
        bytes: Vec<u8>,
        path: String,
    },
    DownloadStatus(String),
    AchSchemaLoaded {
        scan_id: u64,
        game_index: usize,
        schema: Vec<Achievement>,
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
    log: Vec<(LogLevel, String)>,

    gbe_api64: Option<Arc<[u8]>>,
    gbe_api32: Option<Arc<[u8]>>,
    gbe_client64: Option<Arc<[u8]>>,
    dl_api_status: String,
    dl_client_status: String,

    tab: Tab,
    ach_game: Option<usize>,
    ach_schema: Vec<Achievement>,
    ach_state: HashMap<String, Value>,
    ach_filter: AchFilter,
    ach_search: String,

    // Worker threads intentionally ignore `send` failures: the only cause is
    // the UI having dropped its receiver (app exit), so there is nobody left
    // to report the error to.
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    scan_seq: u64,
}

/// Send a log line from a worker thread, ignoring a closed UI channel.
fn send_log(tx: &Sender<WorkerMsg>, level: LogLevel, msg: impl Into<String>) {
    let _ = tx.send(WorkerMsg::Log(level, msg.into()));
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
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

/// Apply a successful patch: only mark the DLLs that were actually replaced
/// (and their backups), then make sure `achievements.json` exists if possible.
fn complete_patch(
    tx: &Sender<WorkerMsg>,
    mut game: Game,
    result: PatchResult,
    api_key: &str,
    scan_id: u64,
    index: usize,
) {
    for (level, msg) in result.messages {
        send_log(tx, level, msg);
    }
    if result.api64_written {
        game.has_bak64 = true;
    }
    if result.api32_written {
        game.has_bak32 = true;
    }
    if result.client64_written {
        game.has_bak_client = true;
    }
    // Same rule as the scanner / original Python tool.
    game.patched = game.has_bak64 || game.has_bak32;
    if !game.appid.trim().is_empty() {
        let mut log_cb = |m: String| send_log(tx, LogLevel::Act, m);
        match ensure_achievements_json(&game, api_key, &mut log_cb) {
            Ok(n) if n > 0 => send_log(
                tx,
                LogLevel::Ok,
                format!(
                    "  [{}] achievements.json written ({} entries)",
                    game.name, n
                ),
            ),
            Ok(_) => {}
            Err(e) => send_log(
                tx,
                LogLevel::Err,
                format!("  [{}] achievements.json failed: {e}", game.name),
            ),
        }
    }
    let _ = tx.send(WorkerMsg::GameUpdated {
        scan_id,
        index,
        game,
    });
}

fn complete_restore(
    tx: &Sender<WorkerMsg>,
    mut game: Game,
    result: PatchResult,
    scan_id: u64,
    index: usize,
) {
    for (level, msg) in result.messages {
        send_log(tx, level, msg);
    }
    // restore_game removes every backup it can find, so no backups remain.
    game.patched = false;
    game.has_bak64 = false;
    game.has_bak32 = false;
    game.has_bak_client = false;
    let _ = tx.send(WorkerMsg::GameUpdated {
        scan_id,
        index,
        game,
    });
}

/// Fetch the store name and DLC list for `appid` and apply it to a copy of `game`.
fn fetch_game_steam_info(
    tx: &Sender<WorkerMsg>,
    game: &Game,
    appid: String,
    verbose_dlc_log: bool,
) -> Result<Game, SteamInfoError> {
    let (name, dlcs) = fetch_steam_info(&appid)?;
    let mut g = game.clone();
    if !name.trim().is_empty() {
        g.acf_name = name;
    }
    let ids: Vec<String> = dlcs.iter().map(|(id, _)| id.clone()).collect();
    if !ids.is_empty() {
        if verbose_dlc_log {
            send_log(
                tx,
                LogLevel::Act,
                format!(
                    "  [{}] found {} DLC(s), fetching names...",
                    g.name,
                    ids.len()
                ),
            );
        }
        let names = fetch_dlc_names(&ids);
        g.dlcs = ids
            .iter()
            .map(|did| {
                (
                    did.clone(),
                    names
                        .get(did)
                        .cloned()
                        .unwrap_or_else(|| format!("DLC_{did}")),
                )
            })
            .collect();
    } else {
        g.dlcs = Vec::new();
    }
    g.steam_fetched = true;
    g.appid = appid;
    Ok(g)
}

impl PatcherApp {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let loaded = load_config();
        let mut app = Self {
            cfg: loaded.config,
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
        app.log(LogLevel::Info, "gbe_fork Patcher started.");
        if let Some(warning) = loaded.warning {
            app.log(LogLevel::Warn, &warning);
        }
        app.bootstrap();
        app
    }

    fn bootstrap(&mut self) {
        self.try_load_saved_dll(DllKind::Api64, self.cfg.dll_api64_path.clone());
        self.try_load_saved_dll(DllKind::Client64, self.cfg.dll_client64_path.clone());

        let libs = steam::find_steam_libraries();
        if !libs.is_empty() {
            let joined = libs
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(";");
            self.cfg.library_path = joined;
            for lib in &libs {
                self.log(LogLevel::Act, &format!("Steam library: {}", lib.display()));
            }
            self.scan_async();
        } else {
            self.log(LogLevel::Warn, "Steam not found - browse manually.");
        }
    }

    fn log(&mut self, level: LogLevel, msg: &str) {
        self.log.push((level, msg.to_string()));
        if self.log.len() > 2000 {
            let drain = self.log.len() - 1500;
            self.log.drain(0..drain);
        }
    }

    fn save_cfg(&mut self) {
        self.persist_cfg(Some("Config saved."));
    }

    fn persist_cfg(&mut self, success_msg: Option<&str>) {
        match save_config(&self.cfg) {
            Ok(()) => {
                if let Some(msg) = success_msg {
                    self.log(LogLevel::Ok, msg);
                }
            }
            Err(e) => self.log(LogLevel::Err, &format!("Config save failed: {e}")),
        }
    }

    fn try_load_saved_dll(&mut self, kind: DllKind, path: String) {
        if path.trim().is_empty() {
            return;
        }
        let p = PathBuf::from(&path);
        if !p.is_file() {
            self.log(
                LogLevel::Warn,
                &format!("Could not reload {path}: file missing"),
            );
            return;
        }
        match std::fs::read(&p) {
            Ok(bytes) => {
                let bytes: Arc<[u8]> = Arc::from(bytes);
                let label = basename(&path);
                match kind {
                    DllKind::Api64 => {
                        self.gbe_api64 = Some(bytes);
                        self.dl_api_status = format!("Loaded: {label}");
                        self.log(LogLevel::Ok, &format!("Reloaded {label} from config"));
                    }
                    DllKind::Client64 => {
                        self.gbe_client64 = Some(bytes);
                        self.dl_client_status = format!("Loaded: {label}");
                        self.log(LogLevel::Ok, &format!("Reloaded {label} from config"));
                    }
                    // The 32-bit DLL is not persisted in config.
                    DllKind::Api32 => {}
                }
            }
            Err(e) => self.log(LogLevel::Warn, &format!("Could not reload {path}: {e}")),
        }
    }

    fn scan_async(&mut self) {
        let raw = self.cfg.library_path.clone();
        let roots: Vec<PathBuf> = steam::resolve_library_paths(&raw)
            .into_iter()
            .filter(|p| p.is_dir())
            .collect();
        if roots.is_empty() {
            self.log(LogLevel::Err, "Invalid library path.");
            return;
        }
        // Keep the normalized path list in the config field.
        self.cfg.library_path = roots
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(";");
        for root in &roots {
            self.log(LogLevel::Act, &format!("Scanning {} ...", root.display()));
        }
        self.scan_seq += 1;
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut games: Vec<Game> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for root in &roots {
                for g in scan_games(root) {
                    let key = g.dll_dir.to_lowercase();
                    if seen.insert(key) {
                        games.push(g);
                    }
                }
            }
            let with_id = games.iter().filter(|g| !g.appid.trim().is_empty()).count();
            send_log(
                &tx,
                LogLevel::Ok,
                format!(
                    "Found {} game(s), {} with AppID from manifest.",
                    games.len(),
                    with_id
                ),
            );

            // Precompute search targets so the scanned list can be moved into ScanDone.
            let missing: Vec<(usize, String, String)> = games
                .iter()
                .enumerate()
                .filter(|(_, g)| g.appid.trim().is_empty())
                .map(|(i, g)| {
                    let clean = if g.clean_name.trim().is_empty() {
                        steam::clean_game_name(&g.name)
                    } else {
                        g.clean_name.clone()
                    };
                    (i, g.name.clone(), clean)
                })
                .collect();
            let _ = tx.send(WorkerMsg::ScanDone { scan_id, games });

            // Automatically resolve AppIDs for games that had no manifest / txt.
            if !missing.is_empty() {
                send_log(
                    &tx,
                    LogLevel::Act,
                    format!(
                        "Searching AppIDs for {} game(s) without one...",
                        missing.len()
                    ),
                );
                for (idx, game_name, clean) in missing {
                    send_log(
                        &tx,
                        LogLevel::Act,
                        format!("  [{game_name}] searching: \"{clean}\" ..."),
                    );
                    match search_steam_appid(&clean) {
                        Ok((appid, name)) => {
                            send_log(
                                &tx,
                                LogLevel::Ok,
                                format!("  [{game_name}] -> {name} ({appid})"),
                            );
                            let _ = tx.send(WorkerMsg::AppIdFound {
                                scan_id,
                                index: idx,
                                appid,
                                name,
                            });
                        }
                        Err(_) => send_log(
                            &tx,
                            LogLevel::Warn,
                            format!("  [{game_name}] no match for \"{clean}\""),
                        ),
                    }
                    thread::sleep(Duration::from_millis(400));
                }
                send_log(&tx, LogLevel::Ok, "AppID search done.");
            }
        });
    }

    fn download_gbe_async(&mut self) {
        self.dl_api_status = "Downloading...".to_string();
        self.log(LogLevel::Act, "Downloading latest gbe_fork release...");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerMsg::DownloadStatus("Connecting to GitHub...".into()));
            match download_gbe_release() {
                Ok(mut d) => {
                    if let Some(bytes) = d.api64.take() {
                        match patcher::cache_downloaded_api64(&bytes) {
                            Ok(path) => {
                                let p = path.to_string_lossy().to_string();
                                let _ = tx.send(WorkerMsg::DllLoaded {
                                    kind: DllKind::Api64,
                                    bytes,
                                    path: p.clone(),
                                });
                                send_log(
                                    &tx,
                                    LogLevel::Ok,
                                    format!("steam_api64.dll extracted: {p}"),
                                );
                            }
                            Err(e) => {
                                let _ = tx.send(WorkerMsg::DllLoaded {
                                    kind: DllKind::Api64,
                                    bytes,
                                    path: String::new(),
                                });
                                send_log(
                                    &tx,
                                    LogLevel::Warn,
                                    format!("Downloaded steam_api64.dll but failed to cache: {e}"),
                                );
                            }
                        }
                    }
                    if let Some(bytes) = d.api32.take() {
                        let _ = tx.send(WorkerMsg::DllLoaded {
                            kind: DllKind::Api32,
                            bytes,
                            path: String::new(),
                        });
                        send_log(&tx, LogLevel::Ok, "steam_api.dll extracted");
                    }
                    let _ = tx.send(WorkerMsg::DownloadStatus("Downloaded!".into()));
                }
                Err(e) => {
                    send_log(&tx, LogLevel::Err, format!("Download failed: {e}"));
                    let _ = tx.send(WorkerMsg::DownloadStatus(format!("Error: {e}")));
                }
            }
        });
    }

    fn load_dll_dialog(&mut self, kind: DllKind) {
        let title = match kind {
            DllKind::Api64 => "Select gbe_fork steam_api64.dll",
            DllKind::Client64 => "Select gbe_fork steamclient64.dll",
            DllKind::Api32 => "Select DLL",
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
                        DllKind::Api64 => {
                            self.gbe_api64 = Some(Arc::from(bytes));
                            self.cfg.dll_api64_path = p.clone();
                            self.dl_api_status = format!("Loaded: {}", basename(&p));
                            self.log(LogLevel::Ok, &format!("steam_api64.dll loaded: {p}"));
                        }
                        DllKind::Client64 => {
                            self.gbe_client64 = Some(Arc::from(bytes));
                            self.cfg.dll_client64_path = p.clone();
                            self.dl_client_status = format!("Loaded: {}", basename(&p));
                            self.log(LogLevel::Ok, &format!("steamclient64.dll loaded: {p}"));
                        }
                        DllKind::Api32 => {}
                    }
                    self.save_cfg();
                }
                Err(e) => self.log(
                    LogLevel::Err,
                    &format!("Failed to read {}: {e}", path.display()),
                ),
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
        let scan_id = self.scan_seq;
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
                Ok(r) => complete_patch(&tx, game, r, &api_key, scan_id, index),
                Err(e) => send_log(&tx, LogLevel::Err, e),
            }
        });
    }

    fn restore_one_async(&mut self, index: usize) {
        let Some(game) = self.games.get(index).cloned() else {
            return;
        };
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || match restore_game(&game) {
            Ok(r) => complete_restore(&tx, game, r, scan_id, index),
            Err(e) => send_log(
                &tx,
                LogLevel::Err,
                format!("[{}] restore failed: {e}", game.name),
            ),
        });
    }

    fn patch_all_async(&mut self) {
        let targets: Vec<(usize, Game)> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| !g.patched)
            .map(|(i, g)| (i, g.clone()))
            .collect();
        self.log(
            LogLevel::Act,
            &format!("Patching {} game(s)...", targets.len()),
        );
        let username = self.cfg.username.clone();
        let steamid = self.cfg.steamid.clone();
        let api64 = self.gbe_api64.clone();
        let api32 = self.gbe_api32.clone();
        let client64 = self.gbe_client64.clone();
        let api_key = config::active_api_key(&self.cfg);
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            for (idx, game) in targets {
                match patch_game(PatchInputs {
                    game: &game,
                    username: &username,
                    steamid: &steamid,
                    gbe_api64: api64.as_deref(),
                    gbe_api32: api32.as_deref(),
                    gbe_client64: client64.as_deref(),
                }) {
                    Ok(r) => complete_patch(&tx, game, r, &api_key, scan_id, idx),
                    Err(e) => send_log(&tx, LogLevel::Err, e),
                }
            }
            send_log(&tx, LogLevel::Ok, "Patch all done.");
        });
    }

    fn restore_all_async(&mut self) {
        let targets: Vec<(usize, Game)> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.patched)
            .map(|(i, g)| (i, g.clone()))
            .collect();
        self.log(
            LogLevel::Act,
            &format!("Restoring {} game(s)...", targets.len()),
        );
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            for (idx, game) in targets {
                match restore_game(&game) {
                    Ok(r) => complete_restore(&tx, game, r, scan_id, idx),
                    Err(e) => send_log(
                        &tx,
                        LogLevel::Err,
                        format!("[{}] restore failed: {e}", game.name),
                    ),
                }
            }
            send_log(&tx, LogLevel::Ok, "Restore all done.");
        });
    }

    fn fetch_one_async(&mut self, index: usize) {
        let Some(game) = self.games.get(index).cloned() else {
            return;
        };
        let appid = game.appid.trim().to_string();
        if appid.is_empty() {
            self.log(
                LogLevel::Warn,
                &format!("  [{}] no AppID - enter one manually.", game.name),
            );
            return;
        }
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            send_log(
                &tx,
                LogLevel::Act,
                format!(
                    "  [{}] fetching Steam info for AppID {}...",
                    game.name, appid
                ),
            );
            match fetch_game_steam_info(&tx, &game, appid, true) {
                Ok(g) => {
                    send_log(
                        &tx,
                        LogLevel::Ok,
                        format!(
                            "  [{}] OK - {} | {} DLC(s)",
                            g.name,
                            g.acf_name,
                            g.dlcs.len()
                        ),
                    );
                    let _ = tx.send(WorkerMsg::GameUpdated {
                        scan_id,
                        index,
                        game: g,
                    });
                }
                Err(SteamInfoError::NoData) => send_log(
                    &tx,
                    LogLevel::Warn,
                    format!("  [{}] Steam API returned no data.", game.name),
                ),
                Err(e) => send_log(
                    &tx,
                    LogLevel::Err,
                    format!("  [{}] fetch failed: {e}", game.name),
                ),
            }
        });
    }

    fn fetch_all_async(&mut self) {
        self.log(
            LogLevel::Act,
            &format!("Fetching Steam info for {} game(s)...", self.games.len()),
        );
        let games = self.games.clone();
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            for (i, game) in games.iter().enumerate() {
                let appid = game.appid.trim().to_string();
                if appid.is_empty() {
                    send_log(
                        &tx,
                        LogLevel::Warn,
                        format!("  [{}] skipped - no AppID", game.name),
                    );
                    continue;
                }
                match fetch_game_steam_info(&tx, game, appid, false) {
                    Ok(g) => {
                        send_log(
                            &tx,
                            LogLevel::Ok,
                            format!("  [{}] {} | {} DLC(s)", g.name, g.acf_name, g.dlcs.len()),
                        );
                        let _ = tx.send(WorkerMsg::GameUpdated {
                            scan_id,
                            index: i,
                            game: g,
                        });
                        thread::sleep(Duration::from_millis(500));
                    }
                    Err(e) => send_log(&tx, LogLevel::Err, format!("  [{}] {e}", game.name)),
                }
            }
            send_log(&tx, LogLevel::Ok, "Steam fetch complete.");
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
            send_log(
                &tx,
                LogLevel::Act,
                format!("  [{}] searching: \"{}\" ...", game.name, clean),
            );
            match search_steam_appid(&clean) {
                Ok((appid, name)) => {
                    send_log(
                        &tx,
                        LogLevel::Ok,
                        format!("  [{}] -> {} ({})", game.name, name, appid),
                    );
                    let _ = tx.send(WorkerMsg::AppIdFound {
                        scan_id,
                        index,
                        appid,
                        name,
                    });
                }
                Err(_) => send_log(
                    &tx,
                    LogLevel::Warn,
                    format!("  [{}] no match for \"{}\"", game.name, clean),
                ),
            }
        });
    }

    fn search_all_async(&mut self) {
        let targets: Vec<(usize, Game, String)> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.appid.trim().is_empty())
            .map(|(i, g)| {
                let clean = if g.clean_name.trim().is_empty() {
                    steam::clean_game_name(&g.name)
                } else {
                    g.clean_name.clone()
                };
                (i, g.clone(), clean)
            })
            .collect();
        self.log(
            LogLevel::Act,
            &format!(
                "Searching AppIDs for {} game(s) without one...",
                targets.len()
            ),
        );
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            for (idx, game, clean) in targets {
                match search_steam_appid(&clean) {
                    Ok((appid, name)) => {
                        send_log(
                            &tx,
                            LogLevel::Ok,
                            format!("  [{}] -> {} ({})", game.name, name, appid),
                        );
                        let _ = tx.send(WorkerMsg::AppIdFound {
                            scan_id,
                            index: idx,
                            appid,
                            name,
                        });
                    }
                    Err(_) => send_log(
                        &tx,
                        LogLevel::Warn,
                        format!("  [{}] no match for \"{}\"", game.name, clean),
                    ),
                }
                thread::sleep(Duration::from_millis(400));
            }
            send_log(&tx, LogLevel::Ok, "AppID search done.");
        });
    }

    fn reload_ach_state(&mut self, appid: &str) {
        match read_unlocked_achievements(appid) {
            Ok(state) => self.ach_state = state,
            Err(e) => {
                self.ach_state = HashMap::new();
                self.log(LogLevel::Err, &format!("[ach] could not read save: {e}"));
            }
        }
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
            match std::fs::read_to_string(&schema_path) {
                Ok(data) => match serde_json::from_str::<Vec<Achievement>>(&data) {
                    Ok(schema) => {
                        self.log(
                            LogLevel::Ok,
                            &format!(
                                "[ach] loaded schema from steam_settings ({} achievements)",
                                schema.len()
                            ),
                        );
                        self.ach_schema = schema;
                    }
                    Err(e) => {
                        self.ach_schema = Vec::new();
                        self.log(
                            LogLevel::Err,
                            &format!("[ach] failed to parse {}: {e}", schema_path.display()),
                        );
                    }
                },
                Err(e) => {
                    self.ach_schema = Vec::new();
                    self.log(
                        LogLevel::Err,
                        &format!("[ach] failed to read {}: {e}", schema_path.display()),
                    );
                }
            }
        } else {
            self.ach_schema = Vec::new();
        }
        let appid = g.appid.trim().to_string();
        if appid.is_empty() {
            self.ach_state = HashMap::new();
        } else {
            self.reload_ach_state(&appid);
        }
    }

    fn ach_fetch_schema_async(&mut self, index: usize) {
        let Some(g) = self.games.get(index).cloned() else {
            return;
        };
        let appid = g.appid.trim().to_string();
        if appid.is_empty() {
            self.log(
                LogLevel::Warn,
                "[ach] game has no AppID - fetch info or enter it manually",
            );
            return;
        }
        let api_key = config::active_api_key(&self.cfg);
        let scan_id = self.scan_seq;
        let tx = self.tx.clone();
        thread::spawn(move || {
            send_log(
                &tx,
                LogLevel::Act,
                format!("[ach] fetching schema for AppID {appid}..."),
            );
            let mut schema = steam::fetch_achievements_schema(&appid, &api_key);
            if schema.is_empty() {
                send_log(
                    &tx,
                    LogLevel::Warn,
                    "[ach] no achievements found (game may have no achievements or API unavailable)",
                );
                return;
            }
            let sd_dir = PathBuf::from(&g.dll_dir).join("steam_settings");
            let images_dir = sd_dir.join("images");
            send_log(
                &tx,
                LogLevel::Act,
                format!("[ach] downloading {} achievement icons...", schema.len()),
            );
            steam::download_achievement_images(&mut schema, &images_dir, |m| {
                send_log(&tx, LogLevel::Act, m)
            });
            let sd_path = sd_dir.join("achievements.json");
            let write_result = std::fs::create_dir_all(&sd_dir)
                .map_err(|e| format!("create {}: {e}", sd_dir.display()))
                .and_then(|()| {
                    serde_json::to_string_pretty(&schema)
                        .map_err(|e| format!("serialize achievements: {e}"))
                })
                .and_then(|data| {
                    std::fs::write(&sd_path, data)
                        .map_err(|e| format!("write {}: {e}", sd_path.display()))
                });
            match write_result {
                Ok(()) => send_log(
                    &tx,
                    LogLevel::Ok,
                    format!(
                        "[ach] wrote {} achievements -> {}",
                        schema.len(),
                        sd_path.display()
                    ),
                ),
                Err(e) => send_log(
                    &tx,
                    LogLevel::Err,
                    format!("[ach] could not write achievements.json: {e}"),
                ),
            }
            let _ = tx.send(WorkerMsg::AchSchemaLoaded {
                scan_id,
                game_index: index,
                schema,
            });
        });
    }

    fn ach_reload_saves(&mut self) {
        let Some(idx) = self.ach_game else {
            return;
        };
        let Some(g) = self.games.get(idx) else {
            return;
        };
        let appid = g.appid.trim().to_string();
        if !appid.is_empty() {
            self.reload_ach_state(&appid);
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
            self.log(LogLevel::Warn, "[ach] no AppID for this game");
            return;
        }
        let when = if unlock { now_secs() } else { 0 };
        set_state(&mut self.ach_state, &name, unlock, when);
        if unlock {
            self.log(LogLevel::Ok, &format!("[ach] unlocked: {name}"));
        } else {
            self.log(LogLevel::Warn, &format!("[ach] locked: {name}"));
        }
        if let Err(e) = write_unlocked_achievements(&appid, &self.ach_state) {
            self.log(LogLevel::Err, &format!("[ach] could not write save: {e}"));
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
            self.log(LogLevel::Warn, "[ach] no schema or AppID");
            return;
        }
        let now = now_secs();
        for a in &self.ach_schema {
            set_state(&mut self.ach_state, &a.name, true, now);
        }
        if let Err(e) = write_unlocked_achievements(&appid, &self.ach_state) {
            self.log(LogLevel::Err, &format!("[ach] could not write save: {e}"));
        }
        self.log(
            LogLevel::Ok,
            &format!("[ach] unlocked all {} achievements", self.ach_schema.len()),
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
            self.log(LogLevel::Warn, "[ach] no schema or AppID");
            return;
        }
        for a in &self.ach_schema {
            set_state(&mut self.ach_state, &a.name, false, 0);
        }
        if let Err(e) = write_unlocked_achievements(&appid, &self.ach_state) {
            self.log(LogLevel::Err, &format!("[ach] could not write save: {e}"));
        }
        self.log(
            LogLevel::Warn,
            &format!("[ach] locked all {} achievements", self.ach_schema.len()),
        );
    }

    fn drain_worker_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Log(level, m) => self.log(level, &m),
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
                            self.reload_ach_state(&appid_now);
                        }
                    }
                }
                WorkerMsg::GameUpdated {
                    scan_id,
                    index,
                    game,
                } => {
                    if scan_id == self.scan_seq && index < self.games.len() {
                        self.games[index] = game;
                    }
                }
                WorkerMsg::DllLoaded { kind, bytes, path } => match kind {
                    DllKind::Api64 => {
                        self.gbe_api64 = Some(Arc::from(bytes));
                        if !path.is_empty() {
                            self.cfg.dll_api64_path = path;
                            self.persist_cfg(Some("Config saved."));
                            self.dl_api_status = "Downloaded!".to_string();
                        }
                    }
                    DllKind::Api32 => {
                        self.gbe_api32 = Some(Arc::from(bytes));
                    }
                    DllKind::Client64 => {
                        self.gbe_client64 = Some(Arc::from(bytes));
                        if !path.is_empty() {
                            self.cfg.dll_client64_path = path;
                            self.persist_cfg(None);
                        }
                    }
                },
                WorkerMsg::DownloadStatus(s) => self.dl_api_status = s,
                WorkerMsg::AchSchemaLoaded {
                    scan_id,
                    game_index,
                    schema,
                } => {
                    if scan_id == self.scan_seq && self.ach_game == Some(game_index) {
                        self.ach_schema = schema;
                        if let Some(g) = self.games.get(game_index) {
                            let appid = g.appid.trim().to_string();
                            if !appid.is_empty() {
                                self.reload_ach_state(&appid);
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

        let mut action_patch: Option<usize> = None;
        let mut action_restore: Option<usize> = None;
        let mut action_fetch: Option<usize> = None;
        let mut action_search: Option<usize> = None;
        let mut appid_edit: Option<(usize, String)> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, g) in self.games.iter().enumerate() {
                let display_name = if g.acf_name.trim().is_empty() {
                    g.name.as_str()
                } else {
                    g.acf_name.as_str()
                };
                let rel = Path::new(&g.dll_dir)
                    .strip_prefix(Path::new(&g.path))
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let dll_info = if rel.is_empty() || rel == "." {
                    "dll in: root".to_string()
                } else {
                    format!("dll in: {rel}")
                };
                let mut bits: Vec<&str> = Vec::new();
                if g.has64 {
                    bits.push("steam_api64");
                }
                if g.has32 {
                    bits.push("steam_api");
                }
                if g.has_client {
                    bits.push("steamclient64");
                }
                if g.has_bak64 || g.has_bak32 || g.has_bak_client {
                    bits.push(".bak");
                }
                let patched = g.patched;

                egui::Frame::group(ui.style())
                    .fill(if patched {
                        GREEN_BG
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let letter = g
                                .name
                                .chars()
                                .next()
                                .map(|c| c.to_uppercase().to_string())
                                .unwrap_or_else(|| "?".to_string());
                            ui.label(egui::RichText::new(letter).strong().color(ACCENT));
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(display_name)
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
                                if !g.clean_name.is_empty()
                                    && g.clean_name.to_lowercase() != g.name.to_lowercase()
                                {
                                    ui.label(
                                        egui::RichText::new(format!("search: {}", g.clean_name))
                                            .small()
                                            .color(YELLOW),
                                    );
                                }
                                ui.horizontal(|ui| {
                                    ui.label("AppID:");
                                    let mut a = g.appid.clone();
                                    if ui
                                        .add(egui::TextEdit::singleline(&mut a).desired_width(90.0))
                                        .changed()
                                    {
                                        appid_edit = Some((i, a));
                                    }
                                    let dlc_text = if g.steam_fetched {
                                        format!("{} DLCs", g.dlcs.len())
                                    } else {
                                        "not fetched".to_string()
                                    };
                                    ui.label(
                                        egui::RichText::new(dlc_text)
                                            .small()
                                            .color(if !g.dlcs.is_empty() { GREEN } else { GRAY }),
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
                                    if g.appid.trim().is_empty() && ui.button("find ID").clicked() {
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
        });

        // Apply an edited AppID before actions so a same-frame "fetch" sees it.
        if let Some((i, value)) = appid_edit {
            if let Some(g) = self.games.get_mut(i) {
                g.appid = value;
            }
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
            ui.label("Select a game and click \"fetch schema\" to load achievements.");
            return;
        }

        // Move the schema/state out for the duration of the render pass so the
        // draw loop can borrow them without cloning every frame. They are put
        // back before any action mutates them.
        let schema = std::mem::take(&mut self.ach_schema);
        let state = std::mem::take(&mut self.ach_state);
        let total = schema.len();
        let unlocked = schema
            .iter()
            .filter(|a| state_earned(&state, &a.name))
            .count();
        let query = self.ach_search.to_lowercase();
        let filt = self.ach_filter;
        let settings_dir = self
            .ach_game
            .and_then(|i| self.games.get(i))
            .map(|g| PathBuf::from(&g.dll_dir).join("steam_settings"));
        let mut visible: Vec<usize> = Vec::new();
        let mut hay = String::new();
        for (idx, a) in schema.iter().enumerate() {
            let earned = state_earned(&state, &a.name);
            if filt == AchFilter::Unlocked && !earned {
                continue;
            }
            if filt == AchFilter::Locked && earned {
                continue;
            }
            if !query.is_empty() {
                hay.clear();
                hay.push_str(&a.display_name.to_lowercase());
                hay.push(' ');
                hay.push_str(&a.description.to_lowercase());
                hay.push(' ');
                hay.push_str(&a.name.to_lowercase());
                if !hay.contains(&query) {
                    continue;
                }
            }
            visible.push(idx);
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

        let mut action: Option<(String, bool)> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for &idx in &visible {
                let a = &schema[idx];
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
                            let icon_rel = if earned || a.icongray.is_empty() {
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
                                            egui::Image::new(uri).max_size(egui::vec2(36.0, 36.0)),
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
                                    a.name.as_str()
                                } else {
                                    a.display_name.as_str()
                                };
                                ui.label(egui::RichText::new(title).strong().color(if earned {
                                    GREEN
                                } else {
                                    GRAY
                                }));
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
        });

        self.ach_schema = schema;
        self.ach_state = state;
        if let Some((name, unlock)) = action {
            self.ach_set(name, unlock);
        }
    }
}

impl eframe::App for PatcherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_worker_messages();

        egui::TopBottomPanel::top("hdr").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("gbe_fork").heading().color(ACCENT));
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
                            let color = match lvl {
                                LogLevel::Ok => GREEN,
                                LogLevel::Err => RED,
                                LogLevel::Warn => YELLOW,
                                LogLevel::Act => ACCENT,
                                LogLevel::Info => GRAY,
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
                        self.load_dll_dialog(DllKind::Api64);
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
                        self.load_dll_dialog(DllKind::Client64);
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
        if let Err(e) = save_config(&self.cfg) {
            eprintln!("failed to save config: {e}");
        }
    }
}
