use crate::model::Achievement;
use regex_lite::Regex;
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::Duration;

/// Parse the `"key" "value"` lines of a Valve key-values file. Keys are
/// lowercased; repeated keys (as in `libraryfolders.vdf`) are preserved.
fn parse_acf_pairs(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if !line.starts_with('"') {
            continue;
        }
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut in_quote = false;
        for ch in line.chars() {
            match ch {
                '"' => {
                    if in_quote {
                        parts.push(std::mem::take(&mut cur));
                        in_quote = false;
                    } else {
                        in_quote = true;
                    }
                }
                _ if in_quote => cur.push(ch),
                _ => {}
            }
        }
        if parts.len() >= 2 {
            out.push((parts[0].to_lowercase(), std::mem::take(&mut parts[1])));
        }
    }
    out
}

pub fn parse_acf(path: &Path) -> HashMap<String, String> {
    let Ok(content) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    parse_acf_pairs(&content).into_iter().collect()
}

pub fn build_acf_map(common_path: &Path) -> HashMap<String, (String, String)> {
    // common_path is .../steamapps/common; manifests live in .../steamapps/
    let mut map = HashMap::new();
    let Some(steamapps) = common_path.parent() else {
        return map;
    };
    let Ok(entries) = fs::read_dir(steamapps) else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("appmanifest_") || !name.ends_with(".acf") {
            continue;
        }
        let data = parse_acf(&entry.path());
        let installdir = data.get("installdir").cloned().unwrap_or_default();
        let appid = data.get("appid").cloned().unwrap_or_default();
        let gname = data.get("name").cloned().unwrap_or_default();
        if !installdir.is_empty() && !appid.is_empty() {
            map.insert(installdir.to_lowercase(), (appid, gname));
        }
    }
    map
}

/// The UI/config sometimes points at the Steam root or `steamapps` instead of
/// `steamapps/common`. Normalize to the folder that actually contains game dirs.
pub fn normalize_library_path(path: &Path) -> PathBuf {
    let common = path.join("common");
    if common.is_dir() {
        return common;
    }
    let nested = path.join("steamapps").join("common");
    if nested.is_dir() {
        return nested;
    }
    path.to_path_buf()
}

/// Supports one or several library paths separated by `;` or newlines.
pub fn resolve_library_paths(raw: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for part in raw.split([';', '\n', '\r']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_library_path(Path::new(trimmed));
        let norm_str = norm.to_string_lossy().to_lowercase();
        if !out
            .iter()
            .any(|p| p.to_string_lossy().to_lowercase() == norm_str)
        {
            out.push(norm);
        }
    }
    out
}

pub fn find_steam_libraries() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut add_common = |common: PathBuf| {
        if common.is_dir() {
            let s = common.to_string_lossy().to_lowercase();
            if !paths
                .iter()
                .any(|p| p.to_string_lossy().to_lowercase() == s)
            {
                paths.push(common);
            }
        }
    };
    #[cfg(windows)]
    {
        use winreg::enums::*;
        use winreg::RegKey;
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let mut install_paths: Vec<String> = Vec::new();
        for subkey in [r"SOFTWARE\WOW6432Node\Valve\Steam", r"SOFTWARE\Valve\Steam"] {
            if let Ok(key) = hklm.open_subkey(subkey) {
                if let Ok(p) = key.get_value::<String, _>("InstallPath") {
                    if !install_paths.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
                        install_paths.push(p);
                    }
                }
            }
        }
        for install_path in install_paths {
            let steamapps = PathBuf::from(&install_path).join("steamapps");
            let vdf = steamapps.join("libraryfolders.vdf");
            if let Ok(text) = fs::read_to_string(&vdf) {
                for (key, value) in parse_acf_pairs(&text) {
                    if key == "path" {
                        let raw_path = value.replace("\\\\", "\\");
                        let p = PathBuf::from(raw_path).join("steamapps").join("common");
                        add_common(p);
                    }
                }
            }
            add_common(steamapps.join("common"));
        }
    }
    paths
}

static RE_BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\(\[]\s*(steamrip|fitgirl|repack|codex|skidrow|cpy|plaza|ali213|tenoke|goldberg|elamigos|gog|darksiders|razor1911|darkzer0|dodi|v\.?\d[\d\.]*[a-z0-9\.\-]*|build\.?\d+|update\.?\d+|b\d{4,}|\d{4,}|early\.access|online\.fix|multi\d*|dlc[^)\]]*)[^)\]]*[\)\]]",
    )
    .expect("valid static regex")
});
static RE_TRAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[-_]\s*(v|ver|build|update)\s*[\d\.]+.*$").expect("valid static regex")
});
static RE_SPACES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("valid static regex"));

pub fn clean_game_name(folder_name: &str) -> String {
    // Port of the original tag stripper.
    let mut name = folder_name.to_string();
    name = RE_BRACKETS.replace_all(&name, "").into_owned();
    name = RE_TRAIL.replace(&name, "").into_owned();
    name = name.replace('_', " ");
    name = RE_SPACES
        .replace_all(&name, " ")
        .trim()
        .trim_matches(&['-', '.', ' '][..])
        .to_string();
    name
}

fn http_get(url: &str) -> Result<Vec<u8>, String> {
    let resp = ureq::get(url)
        .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .set("Accept-Language", "en-US,en;q=0.9")
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?;
    let capacity = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    // Cap the preallocation so a bogus header cannot reserve huge memory.
    let mut bytes = Vec::with_capacity(capacity.min(64 * 1024 * 1024));
    resp.into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read response from {url}: {e}"))?;
    Ok(bytes)
}

fn http_get_json(url: &str) -> Result<Value, String> {
    let bytes = http_get(url)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON from {url}: {e}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteamInfoError {
    NoData,
    Request(String),
}

impl fmt::Display for SteamInfoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoData => write!(f, "no data returned by the Steam API"),
            Self::Request(e) => write!(f, "steam API request failed: {e}"),
        }
    }
}

impl std::error::Error for SteamInfoError {}

pub fn fetch_steam_info(appid: &str) -> Result<(String, Vec<(String, String)>), SteamInfoError> {
    let url = format!(
        "https://store.steampowered.com/api/appdetails?appids={}&l=english",
        appid
    );
    let data = http_get_json(&url).map_err(SteamInfoError::Request)?;
    let Some(entry) = data.get(appid) else {
        return Err(SteamInfoError::NoData);
    };
    if entry.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return Err(SteamInfoError::NoData);
    }
    let info = &entry["data"];
    let game_name = info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut dlcs: Vec<(String, String)> = Vec::new();
    if let Some(arr) = info.get("dlc").and_then(|v| v.as_array()) {
        for dlc_id in arr {
            if let Some(id) = dlc_id.as_u64() {
                dlcs.push((id.to_string(), format!("DLC_{id}")));
            } else if let Some(id) = dlc_id.as_str() {
                dlcs.push((id.to_string(), format!("DLC_{id}")));
            }
        }
    }
    Ok((game_name, dlcs))
}

pub fn fetch_dlc_names(dlc_ids: &[String]) -> HashMap<String, String> {
    let mut names = HashMap::with_capacity(dlc_ids.len());
    for dlc_id in dlc_ids {
        let url = format!(
            "https://store.steampowered.com/api/appdetails?appids={}&l=english",
            dlc_id
        );
        let name = match http_get_json(&url) {
            Ok(data) => data
                .get(dlc_id)
                .filter(|entry| entry.get("success").and_then(|v| v.as_bool()) == Some(true))
                .and_then(|entry| entry.get("data"))
                .and_then(|info| info.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("DLC_{dlc_id}")),
            Err(_) => format!("DLC_{dlc_id}"),
        };
        names.insert(dlc_id.clone(), name);
        thread::sleep(Duration::from_millis(300));
    }
    names
}

fn normalize_name(s: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        } else {
            pending_space = true;
        }
    }
    out
}

fn name_tokens(norm: &str) -> Vec<&str> {
    norm.split(' ').filter(|t| !t.is_empty()).collect()
}

// Words that usually mean the store result is not the base game itself.
const JUNK_TOKENS: &[&str] = &[
    "soundtrack",
    "ost",
    "music",
    "dlc",
    "demo",
    "playtest",
    "beta",
    "alpha",
    "pack",
    "bundle",
    "artbook",
    "redmod",
    "toolkit",
    "sdk",
    "server",
    "dedicated",
    "bonus",
    "upgrade",
    "expansion",
    "season",
    "pass",
    "collector",
    "collectors",
    "premium",
    "starter",
    "skins",
    "skin",
    "outfits",
    "outfit",
    "audiobook",
    "companion",
    "mod",
    "mods",
    "redkit",
    "kit",
    "creator",
    "launcher",
    "software",
    "video",
    "benchmark",
    "tool",
    "editor",
    "prologue",
];

// Edition / re-release suffixes are still valid base-game entries, so they
// should not be penalized as heavily as soundtrack/DLC listings.
const EDITION_TOKENS: &[&str] = &[
    "edition",
    "complete",
    "remastered",
    "remaster",
    "deluxe",
    "goty",
    "definitive",
    "ultimate",
    "gold",
    "enhanced",
    "classic",
];

fn split_camel_case(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if i > 0
            && c.is_uppercase()
            && (chars[i - 1].is_lowercase() || (i + 1 < chars.len() && chars[i + 1].is_lowercase()))
        {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

fn strip_search_noise(query: &str) -> Option<String> {
    let lower = query.trim().to_lowercase();
    for suffix in [
        " public test realm",
        " playtest",
        " beta",
        " demo",
        " test",
        " pts",
        " ptb",
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            let s = stripped.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn storesearch_items(query: &str) -> Result<Vec<(String, String)>, String> {
    let url = format!(
        "https://store.steampowered.com/api/storesearch/?term={}&l=english&cc=US",
        url_encode(query)
    );
    let data = http_get_json(&url)?;
    let Some(items) = data.get("items").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = match item.get("id") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push((id, name));
    }
    Ok(out)
}

/// Returns Some(("game", official_name)), Some(("dlc" etc, name)), or None when
/// the store API could not be reached.
fn app_details_kind(appid: &str) -> Option<(String, String)> {
    let url = format!(
        "https://store.steampowered.com/api/appdetails?appids={}&l=english&cc=US",
        appid
    );
    let data = http_get_json(&url).ok()?;
    let entry = data.get(appid)?;
    if entry.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return Some(("unavailable".to_string(), String::new()));
    }
    let info = &entry["data"];
    let kind = info
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let name = info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some((kind, name))
}

/// Score how well a store result title matches the query. Returns None when
/// the title clearly is a different game (not all query words present and not
/// a compact spelling variant such as "OxygenNotIncluded").
fn score_candidate(query_norm: &str, cand_name: &str, relevance_idx: usize) -> Option<i32> {
    let cand_norm = normalize_name(cand_name);
    if cand_norm.is_empty() {
        return None;
    }
    let compact_q: String = query_norm.chars().filter(|c| *c != ' ').collect();
    let compact_c: String = cand_norm.chars().filter(|c| *c != ' ').collect();
    if cand_norm == query_norm || (!compact_q.is_empty() && compact_q == compact_c) {
        return Some(1000);
    }

    let q_tokens = name_tokens(query_norm);
    let c_tokens = name_tokens(&cand_norm);
    let q_len = q_tokens.len().max(1);
    let matched = q_tokens.iter().filter(|t| c_tokens.contains(t)).count();
    let contains_compact = compact_q.len() >= 4 && compact_c.contains(compact_q.as_str());
    if matched < q_len && !contains_compact {
        return None;
    }

    let matched_i = i32::try_from(matched).unwrap_or(i32::MAX);
    let q_len_i = i32::try_from(q_len).unwrap_or(i32::MAX);
    let mut score: i32 = matched_i.saturating_mul(100) / q_len_i;
    if matched == q_len {
        score += 60;
    }
    if cand_norm.starts_with(query_norm) {
        score += 40;
    } else if cand_norm.contains(query_norm) || contains_compact {
        score += 15;
    }

    let query_has_junk = q_tokens.iter().any(|t| JUNK_TOKENS.contains(t));
    for tok in &c_tokens {
        if q_tokens.contains(tok) || EDITION_TOKENS.contains(tok) {
            continue;
        }
        if JUNK_TOKENS.contains(tok) {
            if !query_has_junk {
                score -= 60;
            }
        } else {
            score -= 8;
        }
    }
    // Steam's own relevance order breaks ties between similar titles.
    let relevance = i32::try_from(relevance_idx).unwrap_or(i32::MAX);
    score += 25i32.saturating_sub(relevance);
    Some(score)
}

fn rank_query(query: &str) -> Result<Vec<(String, String, i32)>, String> {
    let items = storesearch_items(query)?;
    let query_norm = normalize_name(query);
    if query_norm.is_empty() {
        return Err("empty query".to_string());
    }
    let mut ranked: Vec<(String, String, i32)> = Vec::new();
    for (idx, (id, name)) in items.iter().enumerate().take(25) {
        if let Some(score) = score_candidate(&query_norm, name, idx) {
            ranked.push((id.clone(), name.clone(), score));
        }
    }
    ranked.sort_by_key(|item| Reverse(item.2));
    Ok(ranked)
}

pub fn search_steam_appid(query: &str) -> Result<(String, String), String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("empty query".to_string());
    }

    // Try the cleaned folder name first; if that finds nothing, try common
    // variants (without trailing beta/playtest noise, and camel-case split).
    let mut variants: Vec<String> = vec![query.to_string()];
    if let Some(stripped) = strip_search_noise(query) {
        variants.push(stripped);
    }
    let camel = split_camel_case(query);
    if camel != query {
        variants.push(camel);
    }

    let mut ranked: Vec<(String, String, i32)> = Vec::new();
    for variant in &variants {
        match rank_query(variant) {
            Ok(r) if !r.is_empty() => {
                ranked = r;
                break;
            }
            _ => continue,
        }
    }
    if ranked.is_empty() {
        return Err("no results".to_string());
    }

    // Validate the top candidates against appdetails so DLC / soundtrack /
    // demo entries are never picked instead of the actual game.
    for (id, store_name, _score) in ranked.iter().take(5) {
        match app_details_kind(id) {
            Some((kind, official_name)) if kind == "game" => {
                let name = if official_name.trim().is_empty() {
                    store_name.clone()
                } else {
                    official_name
                };
                return Ok((id.clone(), name));
            }
            Some(_) => continue, // dlc / music / demo / unavailable -> skip
            None => {
                // Store details endpoint unreachable: fall back to search result.
                return Ok((id.clone(), store_name.clone()));
            }
        }
    }
    Err("no matching game".to_string())
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => write!(out, "%{b:02X}").expect("writing to a String cannot fail"),
        }
    }
    out
}

// ---------- Achievements ----------

pub fn gse_saves_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("GSE Saves");
    }
    PathBuf::from("GSE Saves")
}

pub fn ach_save_file(appid: &str) -> PathBuf {
    gse_saves_path()
        .join(appid)
        .join("stats")
        .join("achievements.json")
}

pub fn read_unlocked_achievements(appid: &str) -> Result<HashMap<String, Value>, String> {
    let path = ach_save_file(appid);
    let data = match fs::read_to_string(&path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    serde_json::from_str(&data).map_err(|e| format!("parse {}: {e}", path.display()))
}

pub fn write_unlocked_achievements(
    appid: &str,
    state: &HashMap<String, Value>,
) -> Result<(), String> {
    let path = ach_save_file(appid);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create save folder {}: {e}", parent.display()))?;
    }
    // Never destroy an unreadable existing save: keep a backup before replacing it.
    if let Ok(existing) = fs::read_to_string(&path) {
        if serde_json::from_str::<Value>(&existing).is_err() {
            let backup = path.with_extension("json.bak");
            fs::copy(&path, &backup)
                .map_err(|e| format!("back up corrupt save to {}: {e}", backup.display()))?;
        }
    }
    let data = serde_json::to_string_pretty(state)
        .map_err(|e| format!("serialize achievements state: {e}"))?;
    fs::write(&path, data).map_err(|e| format!("write {}: {e}", path.display()))
}

fn make_entry(
    name: &str,
    display: &str,
    desc: &str,
    hidden: &str,
    icon: &str,
    icongray: &str,
) -> Achievement {
    let display_name = if display.is_empty() { name } else { display };
    let gray = if icongray.is_empty() { icon } else { icongray };
    Achievement {
        name: name.to_string(),
        display_name: display_name.to_string(),
        description: desc.to_string(),
        hidden: hidden.to_string(),
        icon: icon.to_string(),
        icongray: gray.to_string(),
    }
}

fn fetch_schema_api(appid: &str, api_key: &str) -> Vec<Achievement> {
    let url = format!(
        "https://api.steampowered.com/ISteamUserStats/GetSchemaForGame/v2/?key={}&appid={}&l=english&format=json",
        api_key, appid
    );
    let Ok(data) = http_get_json(&url) else {
        return Vec::new();
    };
    let achs = data
        .get("game")
        .and_then(|g| g.get("availableGameStats"))
        .and_then(|s| s.get("achievements"))
        .and_then(|a| a.as_array());
    let Some(arr) = achs else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for a in arr {
        let name = a
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let hidden = match a.get("hidden") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => "0".to_string(),
        };
        out.push(make_entry(
            &name,
            a.get("displayName").and_then(|v| v.as_str()).unwrap_or(""),
            a.get("description").and_then(|v| v.as_str()).unwrap_or(""),
            &hidden,
            a.get("icon").and_then(|v| v.as_str()).unwrap_or(""),
            a.get("icongray").and_then(|v| v.as_str()).unwrap_or(""),
        ));
    }
    out
}

static RE_HOVER_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)<div[^>]+class="[^"]*achievement_list_achievement[^"]*"[^>]*>(.*?)</div\s*>\s*</div\s*>"#,
    )
    .expect("valid static regex")
});
static RE_HOVER_IMG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<img[^>]+src="([^"]+)""#).expect("valid static regex"));
static RE_HOVER_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)class="[^"]*achievement_name[^"]*"[^>]*>\s*(.*?)\s*<"#)
        .expect("valid static regex")
});
static RE_HOVER_DESC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)class="[^"]*achievement_description[^"]*"[^>]*>\s*(.*?)\s*<"#)
        .expect("valid static regex")
});
static RE_TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<[^>]+>").expect("valid static regex"));

fn fetch_hover_content(appid: &str) -> Vec<Achievement> {
    let url = format!(
        "https://store.steampowered.com/apphovercontent/{}/achievements",
        appid
    );
    let Ok(bytes) = http_get(&url) else {
        return Vec::new();
    };
    let html = String::from_utf8_lossy(&bytes);

    let mut out = Vec::new();
    for cap in RE_HOVER_BLOCK.captures_iter(&html) {
        let chunk = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let icon = RE_HOVER_IMG
            .captures(chunk)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let disp_raw = RE_HOVER_NAME
            .captures(chunk)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or("");
        let desc_raw = RE_HOVER_DESC
            .captures(chunk)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or("");
        let disp = RE_TAGS.replace_all(disp_raw, "").trim().to_string();
        let desc = RE_TAGS.replace_all(desc_raw, "").trim().to_string();
        if !disp.is_empty() {
            // No API name in this source, so use the display name as the name.
            out.push(make_entry(&disp, &disp, &desc, "0", &icon, ""));
        }
    }
    out
}

fn fetch_global_names(appid: &str, api_key: &str) -> Vec<Achievement> {
    let url = format!(
        "https://api.steampowered.com/ISteamUserStats/GetGlobalAchievementPercentagesForApp/v2/?key={}&gameid={}&format=json",
        api_key, appid
    );
    let Ok(data) = http_get_json(&url) else {
        return Vec::new();
    };
    let entries = data
        .get("achievementpercentages")
        .and_then(|a| a.get("achievements"))
        .and_then(|v| v.as_array());
    let Some(arr) = entries else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for e in arr {
        if let Some(name) = e.get("name").and_then(|v| v.as_str()) {
            out.push(make_entry(name, "", "", "0", "", ""));
        }
    }
    out
}

/// Fill gaps in the API schema with entries scraped from the store hover
/// endpoint, matching achievements by name (not by position, so a differently
/// ordered scrape can never attach the wrong icon or description).
fn merge_schema_with_hover(
    mut schema_a: Vec<Achievement>,
    schema_b: &[Achievement],
) -> Vec<Achievement> {
    let mut by_name: HashMap<String, &Achievement> = HashMap::with_capacity(schema_b.len());
    for eb in schema_b {
        let key = normalize_name(&eb.name);
        if !key.is_empty() {
            by_name.entry(key).or_insert(eb);
        }
    }
    for ea in &mut schema_a {
        let key_display = normalize_name(&ea.display_name);
        let key_name = normalize_name(&ea.name);
        let Some(eb) = by_name
            .get(&key_display)
            .or_else(|| by_name.get(&key_name))
            .copied()
        else {
            continue;
        };
        if (ea.display_name.is_empty() || ea.display_name == ea.name) && !eb.display_name.is_empty()
        {
            ea.display_name = eb.display_name.clone();
        }
        if ea.description.is_empty() {
            ea.description = eb.description.clone();
        }
        if ea.icon.is_empty() {
            ea.icon = eb.icon.clone();
        }
        if ea.icongray.is_empty() {
            ea.icongray = eb.icongray.clone();
        }
    }
    schema_a
}

pub fn fetch_achievements_schema(appid: &str, api_key: &str) -> Vec<Achievement> {
    // Source A and B run in parallel, exactly like the original.
    let (schema_a, schema_b) = thread::scope(|s| {
        let handle_b = s.spawn(|| fetch_hover_content(appid));
        let a = fetch_schema_api(appid, api_key);
        // A panicking worker is treated as an empty hover result.
        let b = handle_b.join().unwrap_or_default();
        (a, b)
    });

    if !schema_a.is_empty() {
        return merge_schema_with_hover(schema_a, &schema_b);
    }

    if !schema_b.is_empty() {
        return schema_b;
    }

    fetch_global_names(appid, api_key)
}

/// Old Steam API schema responses point icons at
/// `https://steamcdn-a.akamaihd.net/steamcommunity/public/images/apps/<app>/<file>`,
/// which now returns 404. The same file is served by the current asset CDN at
/// `https://shared.fastly.steamstatic.com/community_assets/images/apps/<app>/<file>`.
fn rewrite_legacy_icon_url(url: &str) -> Option<String> {
    const LEGACY: &str = "/steamcommunity/public/images/apps/";
    const CURRENT: &str = "/community_assets/images/apps/";
    let rest = if let Some(pos) = url.find(LEGACY) {
        url.get(pos + LEGACY.len()..)?
    } else {
        let pos = url.find(CURRENT)?;
        url.get(pos + CURRENT.len()..)?
    };
    let path = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .trim_matches('/');
    if path.is_empty() {
        return None;
    }
    Some(format!(
        "https://shared.fastly.steamstatic.com/community_assets/images/apps/{path}"
    ))
}

fn icon_url_candidates(url: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(new_url) = rewrite_legacy_icon_url(url) {
        if !out.contains(&new_url) {
            out.push(new_url.clone());
        }
        // Mirror host in case one of the two Steamstatic CDNs is blocked.
        let alt = if let Some(rest) = new_url.strip_prefix("https://shared.fastly.steamstatic.com")
        {
            format!("https://shared.akamai.steamstatic.com{rest}")
        } else if let Some(rest) = new_url.strip_prefix("https://shared.akamai.steamstatic.com") {
            format!("https://shared.fastly.steamstatic.com{rest}")
        } else {
            String::new()
        };
        if !alt.is_empty() && !out.contains(&alt) {
            out.push(alt);
        }
    }
    if !out.iter().any(|u| u == url) {
        out.push(url.to_string());
    }
    out
}

fn looks_like_image(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    // Reject HTML error pages that some CDN edges return with HTTP 200.
    if data[0] == b'<' {
        return false;
    }
    data.starts_with(&[0xFF, 0xD8]) // JPEG
        || data.starts_with(&[0x89, b'P', b'N', b'G']) // PNG
        || data.starts_with(b"GIF8")
        || (data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP")
}

fn existing_image_is_valid(path: &Path) -> bool {
    match fs::read(path) {
        Ok(data) => looks_like_image(&data),
        Err(_) => false,
    }
}

pub fn download_achievement_images<F>(schema: &mut [Achievement], images_dir: &Path, mut log: F)
where
    F: FnMut(String),
{
    if let Err(e) = fs::create_dir_all(images_dir) {
        log(format!(
            "  [img] cannot create {}: {}",
            images_dir.display(),
            e
        ));
        return;
    }
    let total = schema.len();
    let mut done = 0usize;
    let mut errors = 0usize;
    for entry in schema.iter_mut() {
        let api_name = entry.name.trim().to_string();
        if api_name.is_empty() {
            continue;
        }
        for (field, suffix) in [("icon", ""), ("icongray", "_gray")] {
            let url = match field {
                "icon" => entry.icon.clone(),
                _ => entry.icongray.clone(),
            };
            if url.is_empty() || !url.starts_with("http") {
                continue;
            }
            let ext = if url
                .split(['?', '#'])
                .next()
                .unwrap_or(&url)
                .to_lowercase()
                .ends_with(".png")
            {
                ".png"
            } else {
                ".jpg"
            };
            let filename = format!("{api_name}{suffix}{ext}");
            let local_abs = images_dir.join(&filename);
            // Relative to steam_settings/; the original uses os.path.join on Windows.
            let local_rel = format!("images\\{filename}");
            if local_abs.is_file() && !existing_image_is_valid(&local_abs) {
                // A previous failed/HTML download left a broken file behind.
                if let Err(e) = fs::remove_file(&local_abs) {
                    errors += 1;
                    log(format!(
                        "  [img] failed to remove broken {}: {}",
                        local_abs.display(),
                        e
                    ));
                    continue;
                }
            }
            if !local_abs.is_file() {
                let mut downloaded: Option<Vec<u8>> = None;
                let mut last_err = String::new();
                for candidate in icon_url_candidates(&url) {
                    match http_get(&candidate) {
                        Ok(data) if looks_like_image(&data) => {
                            downloaded = Some(data);
                            break;
                        }
                        Ok(_) => {
                            last_err = format!("{candidate}: not an image");
                        }
                        Err(e) => {
                            last_err = format!("{candidate}: {e}");
                        }
                    }
                }
                match downloaded {
                    Some(data) => {
                        if let Err(e) = fs::write(&local_abs, data) {
                            errors += 1;
                            log(format!("  [img] failed {}: {}", filename, e));
                            continue;
                        }
                    }
                    None => {
                        errors += 1;
                        if last_err.is_empty() {
                            last_err = format!("{url}: download failed");
                        }
                        log(format!("  [img] failed {}: {}", filename, last_err));
                        continue;
                    }
                }
            }
            match field {
                "icon" => entry.icon = local_rel,
                _ => entry.icongray = local_rel,
            }
        }
        done += 1;
        if done.is_multiple_of(10) {
            log(format!("  [img] {done}/{total} icons downloaded..."));
        }
    }
    log(format!("  [img] done - {done} processed, {errors} errors"));
}

pub fn download_bytes(url: &str) -> Result<Vec<u8>, String> {
    http_get(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_normalization() {
        assert_eq!(
            normalize_name("Don't Starve™ Together"),
            "don t starve together"
        );
        assert_eq!(
            normalize_name("Sid Meier's Civilization® VI"),
            "sid meier s civilization vi"
        );
        assert_eq!(
            normalize_name("The Witcher 3: Wild Hunt"),
            "the witcher 3 wild hunt"
        );
    }

    #[test]
    fn candidate_scoring_prefers_the_actual_game() {
        // Exact matches (including compact spellings) always win.
        assert_eq!(score_candidate("until dawn", "Until Dawn™", 0), Some(1000));
        assert_eq!(
            score_candidate("oxygennotincluded", "Oxygen Not Included", 0),
            Some(1000)
        );
        assert_eq!(score_candidate("aion2", "AION 2", 0), Some(1000));

        // A title that merely contains the words ranks below the exact game.
        let exact = score_candidate("until dawn", "Until Dawn", 0).unwrap();
        let other =
            score_candidate("until dawn", "Ghost Master: Resurrection | Until Dawn", 1).unwrap();
        assert!(other < exact);

        // Sequels / extras rank below the base game.
        let base = score_candidate("hollow knight", "Hollow Knight", 0).unwrap();
        let sequel = score_candidate("hollow knight", "Hollow Knight: Silksong", 1).unwrap();
        let soundtrack =
            score_candidate("hollow knight", "Hollow Knight - Official Soundtrack", 2).unwrap();
        assert!(sequel < base);
        assert!(soundtrack < base);

        // Unrelated titles with none of the query words are rejected.
        assert!(score_candidate(
            "borderlands 3",
            "Borderlandsr4 - Bounty Pack 3: A Zane to Kill For",
            3
        )
        .is_none());
    }

    #[test]
    fn vdf_pairs_keep_every_library_path() {
        let vdf = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
	}
	"1"
	{
		"path"		"D:\\SteamLibrary"
	}
	"2"
	{
		"path"		"E:\\Games\\Steam"
	}
}
"#;
        let paths: Vec<String> = parse_acf_pairs(vdf)
            .into_iter()
            .filter(|(k, _)| k == "path")
            .map(|(_, v)| v.replace("\\\\", "\\"))
            .collect();
        assert_eq!(
            paths,
            vec![
                r"C:\Program Files (x86)\Steam",
                r"D:\SteamLibrary",
                r"E:\Games\Steam"
            ]
        );
    }

    #[test]
    fn hover_schema_is_merged_by_name_not_position() {
        let api = vec![
            make_entry(
                "ACH_A",
                "Alpha",
                "",
                "0",
                "https://api/a.jpg",
                "https://api/a_gray.jpg",
            ),
            make_entry(
                "ACH_B",
                "Beta",
                "",
                "0",
                "https://api/b.jpg",
                "https://api/b_gray.jpg",
            ),
        ];
        // Deliberately reordered and missing description/icon for one entry.
        let hover = vec![
            make_entry("Beta", "Beta", "beta desc", "0", "https://hover/b.jpg", ""),
            make_entry(
                "Alpha",
                "Alpha",
                "alpha desc",
                "0",
                "https://hover/a.jpg",
                "",
            ),
        ];
        let merged = merge_schema_with_hover(api, &hover);
        assert_eq!(merged[0].name, "ACH_A");
        assert_eq!(merged[0].description, "alpha desc");
        assert_eq!(merged[0].icon, "https://api/a.jpg");
        assert_eq!(merged[0].icongray, "https://api/a_gray.jpg");
        assert_eq!(merged[1].name, "ACH_B");
        assert_eq!(merged[1].description, "beta desc");
        assert_eq!(merged[1].icon, "https://api/b.jpg");
    }

    #[test]
    #[ignore = "hits the live Steam Store API"]
    fn network_search_picks_the_correct_game() {
        let cases: &[(&str, &str)] = &[
            ("Until Dawn", "2172010"),
            ("Cyberpunk 2077", "1091500"),
            ("Hollow Knight", "367520"),
            ("Hollow Knight: Silksong", "1030300"),
            ("Elden Ring", "1245620"),
            ("The Witcher 3", "292030"),
            ("Dead Cells", "588650"),
            ("Borderlands 3", "397540"),
            ("The Quarry", "1577120"),
            ("OxygenNotIncluded", "457140"),
            ("Neverness to Everness", "4508340"),
            ("Sid Meier's Civilization VI", "289070"),
            ("AION2", "3393110"),
            ("The Callisto Protocol", "1544020"),
            ("dota 2 beta", "570"),
            ("AdVenture Capitalist", "346900"),
            ("Sea of Thieves", "1172620"),
            ("Fallout Shelter", "588430"),
            ("Detroit Become Human", "1222140"),
        ];
        for (query, expected) in cases {
            let got = search_steam_appid(query);
            match got {
                Ok((id, name)) => {
                    eprintln!("{query:?} -> {id} {name:?}");
                    assert_eq!(&id, expected, "wrong AppID for {query:?} ({name})");
                }
                Err(e) => panic!("search failed for {query:?}: {e}"),
            }
            thread::sleep(Duration::from_millis(300));
        }
        // A launcher/company folder name must not randomly match a game.
        assert!(search_steam_appid("Zenimax Online").is_err());
    }

    #[test]
    fn query_noise_stripping() {
        assert_eq!(strip_search_noise("dota 2 beta").as_deref(), Some("dota 2"));
        assert_eq!(
            strip_search_noise("Hunger Playtest").as_deref(),
            Some("hunger")
        );
        assert_eq!(strip_search_noise("Dead Cells"), None);
        assert_eq!(split_camel_case("OxygenNotIncluded"), "Oxygen Not Included");
    }

    #[test]
    fn legacy_icon_urls_are_rewritten_to_current_cdn() {
        let old = "https://steamcdn-a.akamaihd.net/steamcommunity/public/images/apps/3017860/8a7c53b2af7ba79730541df28741e0fd1e24f104.jpg";
        let candidates = icon_url_candidates(old);
        assert_eq!(
            candidates[0],
            "https://shared.fastly.steamstatic.com/community_assets/images/apps/3017860/8a7c53b2af7ba79730541df28741e0fd1e24f104.jpg"
        );
        assert!(candidates
            .iter()
            .any(|u| u.starts_with("https://shared.akamai.steamstatic.com/community_assets/")));
        assert_eq!(candidates.last().map(String::as_str), Some(old));

        let already_new =
            "https://shared.akamai.steamstatic.com/community_assets/images/apps/3017860/abc.png";
        let rewritten = icon_url_candidates(already_new);
        assert!(rewritten[0].starts_with("https://shared.fastly.steamstatic.com/community_assets/"));
        assert!(!rewritten
            .iter()
            .any(|u| u.contains("/steamcommunity/public/images/")));

        let other = "https://example.com/icon.jpg";
        assert_eq!(icon_url_candidates(other), vec![other.to_string()]);

        assert!(looks_like_image(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(looks_like_image(b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_image(b"<!DOCTYPE html>"));
        assert!(!looks_like_image(b""));
    }

    #[test]
    #[ignore = "hits the live Steam CDN"]
    fn network_legacy_icon_url_downloads() {
        let mut schema = vec![make_entry(
            "NEW_ACHIEVEMENT_2_3",
            "Time is Money",
            "",
            "0",
            "https://steamcdn-a.akamaihd.net/steamcommunity/public/images/apps/3017860/ed321fb5deb5457bcb3c85b5be788fbd70b98eea.jpg",
            "https://steamcdn-a.akamaihd.net/steamcommunity/public/images/apps/3017860/8a7c53b2af7ba79730541df28741e0fd1e24f104.jpg",
        )];
        let dir = std::env::temp_dir().join("gbe_fork_icon_test_3017860");
        let _ = fs::remove_dir_all(&dir);
        let mut logs = Vec::new();
        download_achievement_images(&mut schema, &dir, |m| logs.push(m));
        eprintln!("{logs:?}");
        assert_eq!(schema[0].icon, "images\\NEW_ACHIEVEMENT_2_3.jpg");
        assert_eq!(schema[0].icongray, "images\\NEW_ACHIEVEMENT_2_3_gray.jpg");
        assert!(dir.join("NEW_ACHIEVEMENT_2_3.jpg").is_file());
        assert!(dir.join("NEW_ACHIEVEMENT_2_3_gray.jpg").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
