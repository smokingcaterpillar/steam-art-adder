//! Steam Art Adder (janela)
//! Adiciona jogos de fora da Steam (arquivos .exe ou pastas inteiras), deixa escolher as
//! artes do SteamGridDB e também remove da Steam os atalhos que você não quer mais.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const API: &str = "https://www.steamgriddb.com/api/v2";
const KEY_URL: &str = "https://www.steamgriddb.com/profile/preferences/api";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) SteamArtAdder/2.0";
const AUTH_ERR: &str = "Chave da API inválida ou acesso negado";

type Res<T> = Result<T, Box<dyn std::error::Error>>;

// ───────────────────────── VDF binário (shortcuts.vdf) ─────────────────────────
#[derive(Clone, Debug, PartialEq)]
enum Val {
    Dict(Vec<(String, Val)>),
    Str(String),
    Int(u32),
}

fn read_cstr(data: &[u8], pos: &mut usize) -> Res<String> {
    let rest = data.get(*pos..).ok_or("VDF truncado")?;
    let n = rest.iter().position(|&b| b == 0).ok_or("VDF truncado")?;
    let s = String::from_utf8_lossy(&rest[..n]).into_owned();
    *pos += n + 1;
    Ok(s)
}

fn vdf_block(data: &[u8], pos: &mut usize) -> Res<Vec<(String, Val)>> {
    let mut out = Vec::new();
    loop {
        let t = *data.get(*pos).ok_or("VDF truncado")?;
        *pos += 1;
        if t == 0x08 {
            return Ok(out);
        }
        let key = read_cstr(data, pos)?;
        let val = match t {
            0x00 => Val::Dict(vdf_block(data, pos)?),
            0x01 => Val::Str(read_cstr(data, pos)?),
            0x02 => {
                let b = data.get(*pos..*pos + 4).ok_or("VDF truncado")?;
                *pos += 4;
                Val::Int(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            }
            _ => return Err(format!("tipo VDF desconhecido: {t}").into()),
        };
        out.push((key, val));
    }
}

fn vdf_load(data: &[u8]) -> Res<Vec<(String, Val)>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut pos = 0;
    vdf_block(data, &mut pos)
}

fn vdf_dump(d: &[(String, Val)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in d {
        match v {
            Val::Dict(inner) => {
                out.push(0x00);
                out.extend(k.as_bytes());
                out.push(0);
                out.extend(vdf_dump(inner));
            }
            Val::Int(n) => {
                out.push(0x02);
                out.extend(k.as_bytes());
                out.push(0);
                out.extend(n.to_le_bytes());
            }
            Val::Str(s) => {
                out.push(0x01);
                out.extend(k.as_bytes());
                out.push(0);
                out.extend(s.as_bytes());
                out.push(0);
            }
        }
    }
    out.push(0x08);
    out
}

fn get_ci<'a>(d: &'a [(String, Val)], key: &str) -> Option<&'a Val> {
    d.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
}

fn get_str(d: &[(String, Val)], key: &str) -> String {
    match get_ci(d, key) {
        Some(Val::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

fn kv(k: &str, v: Val) -> (String, Val) {
    (k.to_string(), v)
}

fn shortcut_id(exe_quoted: &str, name: &str) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(exe_quoted.as_bytes());
    h.update(name.as_bytes());
    h.finalize() | 0x8000_0000
}

fn entry_sid(d: &[(String, Val)]) -> u32 {
    match get_ci(d, "appid") {
        Some(Val::Int(a)) => *a,
        _ => shortcut_id(&get_str(d, "exe"), &get_str(d, "appname")),
    }
}

/// Abre shortcuts.vdf e devolve (raiz, índice da chave "shortcuts").
fn open_shortcuts(path: &Path) -> Res<(Vec<(String, Val)>, usize)> {
    let mut root = if path.exists() { vdf_load(&fs::read(path)?)? } else { Vec::new() };
    let idx = match root.iter().position(|(k, _)| k.eq_ignore_ascii_case("shortcuts")) {
        Some(i) => i,
        None => {
            root.push(kv("shortcuts", Val::Dict(Vec::new())));
            root.len() - 1
        }
    };
    Ok((root, idx))
}

// ───────────────────────────── Steam ─────────────────────────────
fn find_steam() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        if let Ok(k) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Valve\Steam") {
            if let Ok(p) = k.get_value::<String, _>("SteamPath") {
                let p = PathBuf::from(p);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    let mut cands = vec![PathBuf::from(r"C:\Program Files (x86)\Steam")];
    if let Some(h) = std::env::var_os("HOME") {
        cands.push(PathBuf::from(h).join(".steam/steam"));
    }
    cands.into_iter().find(|p| p.exists())
}

fn steam_users(steam: &Path) -> Vec<String> {
    let mut users: Vec<(std::time::SystemTime, String)> = Vec::new();
    if let Ok(rd) = fs::read_dir(steam.join("userdata")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.chars().all(|c| c.is_ascii_digit()) && name != "0" {
                let m = fs::metadata(e.path().join("config").join("localconfig.vdf"))
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                users.push((m, name));
            }
        }
    }
    users.sort_by(|a, b| b.0.cmp(&a.0));
    users.into_iter().map(|(_, n)| n).collect()
}

fn steam_running() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        return Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq steam.exe", "/NH"])
            .creation_flags(0x0800_0000)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().contains("steam.exe"))
            .unwrap_or(false);
    }
    #[cfg(not(windows))]
    {
        Command::new("pgrep").args(["-x", "steam"]).status().map(|s| s.success()).unwrap_or(false)
    }
}

fn steam_command(steam: &Path) -> Command {
    if cfg!(windows) {
        Command::new(steam.join("steam.exe"))
    } else {
        Command::new("steam")
    }
}

fn close_steam(steam: &Path) -> bool {
    let _ = steam_command(steam).arg("-shutdown").spawn();
    for _ in 0..120 {
        std::thread::sleep(Duration::from_millis(500));
        if !steam_running() {
            std::thread::sleep(Duration::from_millis(1500));
            return true;
        }
    }
    false
}

// ───────────────────────────── SteamGridDB ─────────────────────────────
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn api(path: &str, key: &str, params: &[(&str, &str)]) -> Res<Vec<Value>> {
    let mut url = format!("{API}{path}");
    if !params.is_empty() {
        let qs: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect();
        url.push('?');
        url.push_str(&qs.join("&"));
    }
    let resp = match ureq::get(&url)
        .set("User-Agent", UA)
        .set("Authorization", &format!("Bearer {key}"))
        .timeout(Duration::from_secs(30))
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(401 | 403, _)) => return Err(format!("{AUTH_ERR} (HTTP 401/403).").into()),
        Err(ureq::Error::Status(404, _)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let v: Value = resp.into_json()?;
    if v["success"].as_bool() != Some(true) {
        return Err(format!("Erro da API: {}", v["errors"]).into());
    }
    Ok(v["data"].as_array().cloned().unwrap_or_default())
}

fn download(url: &str) -> Res<Vec<u8>> {
    let resp = ureq::get(url).set("User-Agent", UA).timeout(Duration::from_secs(60)).call()?;
    let mut buf = Vec::new();
    resp.into_reader().read_to_end(&mut buf)?;
    Ok(buf)
}

fn is_auth(e: &dyn std::error::Error) -> bool {
    e.to_string().starts_with(AUTH_ERR)
}

#[derive(Clone, Debug)]
struct Game {
    id: i64,
    name: String,
}

fn search(key: &str, term: &str) -> Res<Vec<Game>> {
    let items = api(&format!("/search/autocomplete/{}", enc(term)), key, &[])?;
    Ok(items
        .iter()
        .take(8)
        .filter_map(|x| Some(Game { id: x["id"].as_i64()?, name: x["name"].as_str()?.to_string() }))
        .collect())
}

struct Asset {
    endpoint: &'static str,
    dims: &'static str,
    suffix: &'static str,
    exts: &'static [&'static str],
    label: &'static str,
    thumb: (f32, f32),
}

const IMG: &[&str] = &[".png", ".jpg", ".jpeg"];
const ICO: &[&str] = &[".png", ".ico"];
const ASSETS: [Asset; 5] = [
    Asset { endpoint: "grids", dims: "600x900,660x930,342x482", suffix: "p", exts: IMG, label: "Capa vertical", thumb: (90.0, 135.0) },
    Asset { endpoint: "grids", dims: "920x430,460x215", suffix: "", exts: IMG, label: "Capa horizontal", thumb: (160.0, 75.0) },
    Asset { endpoint: "heroes", dims: "", suffix: "_hero", exts: IMG, label: "Hero (fundo)", thumb: (190.0, 62.0) },
    Asset { endpoint: "logos", dims: "", suffix: "_logo", exts: IMG, label: "Logo", thumb: (140.0, 70.0) },
    Asset { endpoint: "icons", dims: "", suffix: "_icon", exts: ICO, label: "Ícone", thumb: (64.0, 64.0) },
];

#[derive(Clone, Debug)]
struct ArtOption {
    url: String,
    thumb: String,
    score: i64,
}

/// Escolha de arte para um tipo: automática (melhor avaliada), nenhuma, ou uma específica.
#[derive(Clone, Debug, Default, PartialEq)]
enum Pick {
    #[default]
    Auto,
    Skip,
    Url(String),
}

fn fetch_options(key: &str, gid: i64, a: &Asset) -> Res<Vec<ArtOption>> {
    let mut params = vec![("types", "static"), ("nsfw", "false")];
    if !a.dims.is_empty() {
        params.push(("dimensions", a.dims));
    }
    let items = api(&format!("/{}/game/{gid}", a.endpoint), key, &params)?;
    let mut v: Vec<ArtOption> = items
        .iter()
        .filter_map(|i| {
            let url = i["url"].as_str()?;
            let path = url.split('?').next()?.to_lowercase();
            if !a.exts.iter().any(|e| path.ends_with(e)) {
                return None;
            }
            Some(ArtOption {
                url: url.to_string(),
                thumb: i["thumb"].as_str().unwrap_or(url).to_string(),
                score: i["score"].as_i64().unwrap_or(0),
            })
        })
        .collect();
    v.sort_by(|x, y| y.score.cmp(&x.score));
    v.truncate(18);
    Ok(v)
}

fn remove_art_files(grid: &Path, sid: u32, suffix: &str) {
    let prefix = format!("{sid}{suffix}.");
    if let Ok(rd) = fs::read_dir(grid) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

fn save_art(grid: &Path, sid: u32, a: &Asset, url: &str) -> Res<PathBuf> {
    let path = url.split('?').next().unwrap_or("").to_lowercase();
    let ext = Path::new(&path).extension().and_then(|e| e.to_str()).unwrap_or("png").to_string();
    let bytes = download(url)?;
    remove_art_files(grid, sid, a.suffix);
    let dest = grid.join(format!("{sid}{}.{ext}", a.suffix));
    fs::write(&dest, bytes)?;
    Ok(dest)
}

// ───────────────────────────── Núcleo: adicionar / remover ─────────────────────────────
struct Job {
    exe: String,
    name: String,
    gid: Option<i64>,
    picks: Vec<Pick>,
}

fn add_to_steam(steam: &Path, uid: &str, key: &str, jobs: &[Job], log: &dyn Fn(String)) -> Res<()> {
    let cfg = steam.join("userdata").join(uid).join("config");
    let grid = cfg.join("grid");
    fs::create_dir_all(&grid)?;
    let vdf_path = cfg.join("shortcuts.vdf");
    let (mut root, idx) = open_shortcuts(&vdf_path)?;
    if vdf_path.exists() {
        fs::copy(&vdf_path, cfg.join("shortcuts.vdf.bak"))?;
    }
    let shortcuts = match &mut root[idx].1 {
        Val::Dict(d) => d,
        _ => return Err("shortcuts.vdf com formato inesperado".into()),
    };

    for job in jobs {
        let exe_q = format!("\"{}\"", job.exe);
        let dir = Path::new(&job.exe).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let dir_q = format!("\"{dir}\"");

        let mut exists = false;
        let mut sid = shortcut_id(&exe_q, &job.name);
        for (_, v) in shortcuts.iter() {
            if let Val::Dict(d) = v {
                if get_str(d, "exe").eq_ignore_ascii_case(&exe_q) {
                    exists = true;
                    sid = entry_sid(d);
                    break;
                }
            }
        }

        let mut got: Vec<(&str, PathBuf)> = Vec::new();
        let mut missing: Vec<&str> = Vec::new();
        match job.gid {
            Some(gid) => {
                for (i, a) in ASSETS.iter().enumerate() {
                    let url = match job.picks.get(i).cloned().unwrap_or_default() {
                        Pick::Skip => continue,
                        Pick::Url(u) => Some(u),
                        Pick::Auto => match fetch_options(key, gid, a) {
                            Ok(o) => o.first().map(|x| x.url.clone()),
                            Err(e) if is_auth(e.as_ref()) => return Err(e),
                            Err(e) => {
                                log(format!("[{}] erro ao buscar {}: {e}", job.name, a.label));
                                None
                            }
                        },
                    };
                    match url {
                        Some(u) => match save_art(&grid, sid, a, &u) {
                            Ok(p) => got.push((a.suffix, p)),
                            Err(e) => {
                                log(format!("[{}] erro ao baixar {}: {e}", job.name, a.label));
                                missing.push(a.label);
                            }
                        },
                        None => missing.push(a.label),
                    }
                }
            }
            None => missing.push("jogo não encontrado no SteamGridDB"),
        }

        let result = if exists {
            "já estava na Steam (imagens atualizadas)"
        } else {
            let next = shortcuts.iter().filter_map(|(k, _)| k.parse::<u32>().ok()).max().map(|m| m + 1).unwrap_or(0);
            let icon = got
                .iter()
                .find(|(s, _)| *s == "_icon")
                .map(|(_, p)| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let entry = vec![
                kv("appid", Val::Int(sid)),
                kv("AppName", Val::Str(job.name.clone())),
                kv("Exe", Val::Str(exe_q.clone())),
                kv("StartDir", Val::Str(dir_q)),
                kv("icon", Val::Str(icon)),
                kv("ShortcutPath", Val::Str(String::new())),
                kv("LaunchOptions", Val::Str(String::new())),
                kv("IsHidden", Val::Int(0)),
                kv("AllowDesktopConfig", Val::Int(1)),
                kv("AllowOverlay", Val::Int(1)),
                kv("OpenVR", Val::Int(0)),
                kv("Devkit", Val::Int(0)),
                kv("DevkitGameID", Val::Str(String::new())),
                kv("DevkitOverrideAppID", Val::Int(0)),
                kv("LastPlayTime", Val::Int(0)),
                kv("FlatpakAppID", Val::Str(String::new())),
                kv("tags", Val::Dict(Vec::new())),
            ];
            shortcuts.push((next.to_string(), Val::Dict(entry)));
            "adicionado"
        };
        let extra = if missing.is_empty() { String::new() } else { format!(" — sem: {}", missing.join(", ")) };
        log(format!("{}: {result}{extra}", job.name));
    }

    fs::write(&vdf_path, vdf_dump(&root))?;
    Ok(())
}

#[derive(Clone)]
struct Sc {
    sid: u32,
    name: String,
    exe: String,
    selected: bool,
}

fn list_shortcuts(steam: &Path, uid: &str) -> Vec<Sc> {
    let path = steam.join("userdata").join(uid).join("config").join("shortcuts.vdf");
    let Ok((root, idx)) = open_shortcuts(&path) else { return Vec::new() };
    let Val::Dict(sc) = &root[idx].1 else { return Vec::new() };
    sc.iter()
        .filter_map(|(_, v)| match v {
            Val::Dict(d) => Some(Sc {
                sid: entry_sid(d),
                name: get_str(d, "appname"),
                exe: get_str(d, "exe").trim_matches('"').to_string(),
                selected: false,
            }),
            _ => None,
        })
        .collect()
}

fn remove_from_steam(steam: &Path, uid: &str, sids: &[u32], log: &dyn Fn(String)) -> Res<()> {
    let cfg = steam.join("userdata").join(uid).join("config");
    let grid = cfg.join("grid");
    let vdf_path = cfg.join("shortcuts.vdf");
    if !vdf_path.exists() {
        return Err("Não há shortcuts.vdf para essa conta.".into());
    }
    let (mut root, idx) = open_shortcuts(&vdf_path)?;
    fs::copy(&vdf_path, cfg.join("shortcuts.vdf.bak"))?;
    let Val::Dict(shortcuts) = &mut root[idx].1 else { return Err("shortcuts.vdf com formato inesperado".into()) };
    let before = shortcuts.len();
    let mut kept: Vec<Val> = Vec::new();
    for (_, v) in shortcuts.drain(..) {
        let remove = matches!(&v, Val::Dict(d) if sids.contains(&entry_sid(d)));
        if remove {
            if let Val::Dict(d) = &v {
                log(format!("Removido: {}", get_str(d, "appname")));
            }
        } else {
            kept.push(v);
        }
    }
    let removed = before - kept.len();
    *shortcuts = kept.into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect();
    for sid in sids {
        for suffix in ["", "p", "_hero", "_logo", "_icon"] {
            remove_art_files(&grid, *sid, suffix);
        }
    }
    fs::write(&vdf_path, vdf_dump(&root))?;
    log(format!("{removed} atalho(s) removido(s) e imagens apagadas."));
    Ok(())
}

// ───────────────────────────── Achar jogos em pastas ─────────────────────────────
const JUNK_EXE: &[&str] = &[
    "unins", "setup", "install", "redist", "vcredist", "vc_redist", "dxsetup", "dotnet", "crash", "cef",
    "helper", "updater", "uninstall", "easyanticheat", "battleye", "eac_", "notification", "report",
];
const JUNK_DIR: &[&str] = &["_commonredist", "redist", "directx", "vcredist", "__installer", "support", "crashreport"];
const GENERIC_DIR: &[&str] = &["win64", "win32", "binaries", "bin", "x64", "x86", "game"];

fn is_junk_exe(name: &str) -> bool {
    let n = name.to_lowercase();
    JUNK_EXE.iter().any(|j| n.contains(j))
}

fn exes_at_depth(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if depth == 0 {
            if p.is_file() && name.to_lowercase().ends_with(".exe") && !is_junk_exe(&name) {
                out.push(p);
            }
        } else if p.is_dir() && !JUNK_DIR.contains(&name.to_lowercase().as_str()) {
            exes_at_depth(&p, depth - 1, out);
        }
    }
}

/// O .exe mais provável do jogo: o mais raso, e entre os da mesma profundidade, o maior.
fn best_exe(dir: &Path) -> Option<PathBuf> {
    for depth in 0..=3 {
        let mut c = Vec::new();
        exes_at_depth(dir, depth, &mut c);
        let best = c.into_iter().max_by_key(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0));
        if best.is_some() {
            return best;
        }
    }
    None
}

fn dir_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Pasta de um jogo OU pasta com vários jogos (uma subpasta por jogo). Devolve (exe, nome sugerido).
fn games_in_folder(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut direct = Vec::new();
    exes_at_depth(dir, 0, &mut direct);
    if !direct.is_empty() {
        return best_exe(dir).map(|e| vec![(e, dir_name(dir))]).unwrap_or_default();
    }
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        let mut subs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subs.sort();
        for sub in subs {
            if JUNK_DIR.contains(&dir_name(&sub).to_lowercase().as_str()) {
                continue;
            }
            if let Some(exe) = best_exe(&sub) {
                found.push((exe, dir_name(&sub)));
            }
        }
    }
    // uma única subpasta genérica (ex.: Jogo/bin/jogo.exe) => é um jogo só, com o nome da pasta de fora
    if found.len() == 1 && GENERIC_DIR.contains(&found[0].1.to_lowercase().as_str()) {
        found[0].1 = dir_name(dir);
    }
    found
}

fn guess_name(exe: &str) -> String {
    let p = Path::new(exe);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let low = stem.to_lowercase();
    let generic = ["shipping", "win64", "launcher"].iter().any(|w| low.contains(w))
        || ["game", "start", "run", "play", "main", "app"].contains(&low.as_str());
    let mut name = stem;
    if generic {
        let mut folder = p.parent();
        while let Some(f) = folder {
            if GENERIC_DIR.contains(&dir_name(f).to_lowercase().as_str()) {
                folder = f.parent();
            } else {
                break;
            }
        }
        if let Some(n) = folder.map(dir_name) {
            name = n;
        }
    }
    clean_name(&name)
}

fn clean_name(s: &str) -> String {
    s.replace(['_', '.'], " ").trim().to_string()
}

// ───────────────────────────── Sistema (janelas de arquivo, config) ─────────────────────────────
#[cfg(windows)]
fn pick_exes() -> Vec<PathBuf> {
    rfd::FileDialog::new().add_filter("Executável", &["exe"]).pick_files().unwrap_or_default()
}
#[cfg(not(windows))]
fn pick_exes() -> Vec<PathBuf> {
    Vec::new()
}
#[cfg(windows)]
fn pick_folder() -> Option<PathBuf> {
    rfd::FileDialog::new().pick_folder()
}
#[cfg(not(windows))]
fn pick_folder() -> Option<PathBuf> {
    None
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("steam_art_adder").join("key.txt")
}

fn load_key() -> String {
    if let Ok(k) = std::env::var("STEAMGRIDDB_KEY") {
        if !k.trim().is_empty() {
            return k.trim().to_string();
        }
    }
    fs::read_to_string(config_path()).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn save_key(k: &str) {
    let p = config_path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(p, k.trim());
}

// ───────────────────────────── Interface ─────────────────────────────
#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Add,
    Steam,
}

#[derive(Default, PartialEq, Clone, Copy)]
enum SlotState {
    #[default]
    NotLoaded,
    Loading,
    Loaded,
}

#[derive(Default)]
struct Slot {
    options: Vec<ArtOption>,
    state: SlotState,
    choice: Pick,
}

fn new_slots() -> Vec<Slot> {
    (0..ASSETS.len()).map(|_| Slot::default()).collect()
}

struct Row {
    id: u64,
    exe: String,
    name: String,
    gid: Option<i64>,
    status: String,
    slots: Vec<Slot>,
}

struct ChangeGame {
    row: u64,
    term: String,
    results: Vec<Game>,
    loading: bool,
}

struct Picker {
    row: u64,
    tab: usize,
}

#[derive(Clone)]
enum Action {
    Add,
    Remove(Vec<u32>),
}

enum Msg {
    Log(String),
    AutoMatch { row: u64, res: Result<Vec<Game>, String> },
    ChangeResults { row: u64, res: Result<Vec<Game>, String> },
    Options { row: u64, slot: usize, res: Result<Vec<ArtOption>, String> },
    Thumb { url: String, img: Option<egui::ColorImage> },
    Done { action: Action, reopen: bool, err: Option<String> },
}

enum UiAct {
    Remove(u64),
    Change(u64),
    Art(u64),
    Exe(u64),
}

fn spawn_search(tx: Sender<Msg>, ctx: egui::Context, key: String, row: u64, term: String, auto: bool) {
    std::thread::spawn(move || {
        let res = search(&key, &term).map_err(|e| e.to_string());
        let _ = tx.send(if auto { Msg::AutoMatch { row, res } } else { Msg::ChangeResults { row, res } });
        ctx.request_repaint();
    });
}

fn spawn_options(tx: Sender<Msg>, ctx: egui::Context, key: String, row: u64, slot: usize, gid: i64) {
    std::thread::spawn(move || {
        let res = fetch_options(&key, gid, &ASSETS[slot]).map_err(|e| e.to_string());
        let _ = tx.send(Msg::Options { row, slot, res });
        ctx.request_repaint();
    });
}

fn spawn_thumb(tx: Sender<Msg>, ctx: egui::Context, url: String) {
    std::thread::spawn(move || {
        let img = download(&url).ok().and_then(|b| image::load_from_memory(&b).ok()).map(|im| {
            let rgba = im.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
        });
        let _ = tx.send(Msg::Thumb { url, img });
        ctx.request_repaint();
    });
}

struct App {
    key: String,
    steam: Option<PathBuf>,
    steam_text: String,
    users: Vec<String>,
    uid: String,
    tab: Tab,
    rows: Vec<Row>,
    next_id: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    thumbs: HashMap<String, egui::TextureHandle>,
    thumb_pending: HashSet<String>,
    change: Option<ChangeGame>,
    picker: Option<Picker>,
    confirm: Option<Action>,
    ask_reopen: bool,
    notice: Option<String>,
    busy: bool,
    log: Vec<String>,
    shortcuts: Vec<Sc>,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = channel();
        let steam = find_steam();
        let users = steam.as_deref().map(steam_users).unwrap_or_default();
        let uid = users.first().cloned().unwrap_or_default();
        let mut app = App {
            key: load_key(),
            steam_text: steam.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            steam,
            users,
            uid,
            tab: Tab::Add,
            rows: Vec::new(),
            next_id: 1,
            tx,
            rx,
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            change: None,
            picker: None,
            confirm: None,
            ask_reopen: false,
            notice: None,
            busy: false,
            log: Vec::new(),
            shortcuts: Vec::new(),
        };
        app.refresh_shortcuts();
        app
    }

    fn refresh_shortcuts(&mut self) {
        self.shortcuts = match &self.steam {
            Some(s) if !self.uid.is_empty() => list_shortcuts(s, &self.uid),
            _ => Vec::new(),
        };
    }

    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Log(s) => self.log.push(s),
                Msg::AutoMatch { row, res } => {
                    if let Some(r) = self.rows.iter_mut().find(|r| r.id == row) {
                        match res {
                            Ok(v) if !v.is_empty() => {
                                r.gid = Some(v[0].id);
                                r.name = v[0].name.clone();
                                r.status = "pronto".into();
                            }
                            Ok(_) => r.status = "jogo não encontrado — use 'Trocar jogo'".into(),
                            Err(e) => r.status = format!("erro na busca: {e}"),
                        }
                    }
                }
                Msg::ChangeResults { row, res } => {
                    if let Some(ch) = self.change.as_mut().filter(|c| c.row == row) {
                        ch.loading = false;
                        match res {
                            Ok(v) => ch.results = v,
                            Err(e) => self.log.push(format!("Erro na busca: {e}")),
                        }
                    }
                }
                Msg::Options { row, slot, res } => {
                    if let Some(r) = self.rows.iter_mut().find(|r| r.id == row) {
                        let s = &mut r.slots[slot];
                        s.state = SlotState::Loaded;
                        match res {
                            Ok(o) => s.options = o,
                            Err(e) => self.log.push(format!("Erro ao buscar {}: {e}", ASSETS[slot].label)),
                        }
                    }
                }
                Msg::Thumb { url, img } => {
                    if let Some(ci) = img {
                        let t = ctx.load_texture(&url, ci, egui::TextureOptions::LINEAR);
                        self.thumb_pending.remove(&url);
                        self.thumbs.insert(url, t);
                    }
                }
                Msg::Done { action, reopen, err } => {
                    self.busy = false;
                    match &err {
                        Some(e) => self.notice = Some(format!("Erro: {e}")),
                        None => {
                            self.notice = Some(match action {
                                Action::Add => "Pronto! Os jogos estarão na biblioteca da Steam, com as imagens.".to_string(),
                                Action::Remove(_) => "Pronto! Jogos removidos da Steam.".to_string(),
                            });
                            if matches!(action, Action::Add) {
                                self.rows.clear();
                            }
                        }
                    }
                    if reopen {
                        self.ask_reopen = true;
                    }
                    self.refresh_shortcuts();
                }
            }
        }
    }

    fn add_path(&mut self, ctx: &egui::Context, p: PathBuf) {
        if p.is_dir() {
            for (exe, hint) in games_in_folder(&p) {
                self.add_exe(ctx, exe, clean_name(&hint));
            }
        } else if p.extension().map(|e| e.eq_ignore_ascii_case("exe")).unwrap_or(false) {
            let name = guess_name(&p.to_string_lossy());
            self.add_exe(ctx, p, name);
        } else {
            self.log.push(format!("Ignorado (não é .exe nem pasta): {}", p.display()));
        }
    }

    fn add_exe(&mut self, ctx: &egui::Context, exe: PathBuf, name: String) {
        let exe_s = exe.to_string_lossy().into_owned();
        if self.rows.iter().any(|r| r.exe.eq_ignore_ascii_case(&exe_s)) {
            return;
        }
        if self.key.trim().is_empty() {
            self.log.push("Cole a chave da API do SteamGridDB lá em cima antes de adicionar jogos.".into());
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.rows.push(Row {
            id,
            exe: exe_s,
            name: name.clone(),
            gid: None,
            status: "buscando no SteamGridDB…".into(),
            slots: new_slots(),
        });
        spawn_search(self.tx.clone(), ctx.clone(), self.key.trim().to_string(), id, name, true);
    }

    fn begin(&mut self, ctx: &egui::Context, action: Action) {
        if self.busy {
            return;
        }
        if self.steam.is_none() || self.uid.is_empty() {
            self.notice = Some("Não achei a Steam ou nenhuma conta. Confira a pasta da Steam lá em cima.".into());
            return;
        }
        if matches!(action, Action::Add) {
            if self.key.trim().is_empty() {
                self.notice = Some("Falta a chave da API do SteamGridDB.".into());
                return;
            }
            if self.rows.is_empty() {
                self.notice = Some("Adicione ao menos um jogo.".into());
                return;
            }
        }
        if steam_running() {
            self.confirm = Some(action);
        } else {
            self.spawn_worker(ctx, action, false);
        }
    }

    fn spawn_worker(&mut self, ctx: &egui::Context, action: Action, reopen: bool) {
        let (Some(steam), uid) = (self.steam.clone(), self.uid.clone()) else { return };
        let key = self.key.trim().to_string();
        save_key(&key);
        let jobs: Vec<Job> = self
            .rows
            .iter()
            .map(|r| Job {
                exe: r.exe.clone(),
                name: r.name.trim().to_string(),
                gid: r.gid,
                picks: r.slots.iter().map(|s| s.choice.clone()).collect(),
            })
            .collect();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.busy = true;
        std::thread::spawn(move || {
            let log = |s: String| {
                let _ = tx.send(Msg::Log(s));
                ctx.request_repaint();
            };
            let res: Res<()> = (|| {
                if reopen {
                    log("Fechando a Steam…".into());
                    if !close_steam(&steam) {
                        return Err("Não consegui fechar a Steam. Feche manualmente e tente de novo.".into());
                    }
                }
                match &action {
                    Action::Add => {
                        log("Adicionando…".into());
                        add_to_steam(&steam, &uid, &key, &jobs, &log)
                    }
                    Action::Remove(sids) => remove_from_steam(&steam, &uid, sids, &log),
                }
            })();
            let err = res.err().map(|e| e.to_string());
            let _ = tx.send(Msg::Done { action, reopen, err });
            ctx.request_repaint();
        });
    }

    // --- partes da interface ---
    fn ui_top(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Chave da API do SteamGridDB:");
            let r = ui.add(egui::TextEdit::singleline(&mut self.key).password(true).desired_width(280.0));
            if r.lost_focus() {
                save_key(&self.key);
            }
            ui.hyperlink_to("Pegar minha chave", KEY_URL);
        });
        ui.horizontal(|ui| {
            if self.steam.is_some() {
                ui.label("Conta da Steam:");
                let before = self.uid.clone();
                egui::ComboBox::from_id_salt("uid").selected_text(self.uid.clone()).show_ui(ui, |ui| {
                    for u in &self.users {
                        ui.selectable_value(&mut self.uid, u.clone(), u);
                    }
                });
                if before != self.uid {
                    self.refresh_shortcuts();
                }
                ui.label(egui::RichText::new(self.steam_text.clone()).weak());
            } else {
                ui.label("Pasta da Steam:");
                ui.add(egui::TextEdit::singleline(&mut self.steam_text).desired_width(300.0));
                if ui.button("Usar").clicked() {
                    let p = PathBuf::from(self.steam_text.trim());
                    if p.join("userdata").exists() {
                        self.users = steam_users(&p);
                        self.uid = self.users.first().cloned().unwrap_or_default();
                        self.steam = Some(p);
                        self.refresh_shortcuts();
                    } else {
                        self.notice = Some("Essa pasta não parece ser a da Steam (não tem 'userdata').".into());
                    }
                }
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Add, "Adicionar jogos");
            if ui.selectable_value(&mut self.tab, Tab::Steam, "Na Steam (remover)").clicked() {
                self.refresh_shortcuts();
            }
        });
        ui.add_space(2.0);
    }

    fn ui_add(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui.button("+ Adicionar .exe").clicked() {
                for p in pick_exes() {
                    self.add_path(ctx, p);
                }
            }
            if ui.button("+ Adicionar pasta").clicked() {
                if let Some(p) = pick_folder() {
                    self.add_path(ctx, p);
                }
            }
            ui.label(egui::RichText::new("ou arraste .exe e pastas para esta janela").weak());
        });
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            ui.colored_label(egui::Color32::LIGHT_GREEN, "Solte aqui para adicionar…");
        }
        ui.separator();

        let mut acts: Vec<UiAct> = Vec::new();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if self.rows.is_empty() {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    ui.label("Nenhum jogo na lista ainda.");
                    ui.label("Arraste os .exe (ou uma pasta de jogos) para cá.");
                });
            }
            for row in self.rows.iter_mut() {
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label("Nome na Steam:");
                        ui.add(egui::TextEdit::singleline(&mut row.name).desired_width(260.0));
                        ui.label(egui::RichText::new(row.status.clone()).weak());
                    });
                    ui.label(egui::RichText::new(row.exe.clone()).small().weak());
                    ui.horizontal(|ui| {
                        if ui.button("Trocar jogo").clicked() {
                            acts.push(UiAct::Change(row.id));
                        }
                        if ui.add_enabled(row.gid.is_some(), egui::Button::new("Escolher arte")).clicked() {
                            acts.push(UiAct::Art(row.id));
                        }
                        if ui.button("Trocar .exe").clicked() {
                            acts.push(UiAct::Exe(row.id));
                        }
                        if ui.button("Tirar da lista").clicked() {
                            acts.push(UiAct::Remove(row.id));
                        }
                    });
                });
                ui.add_space(3.0);
            }
        });

        for a in acts {
            match a {
                UiAct::Remove(id) => self.rows.retain(|r| r.id != id),
                UiAct::Change(id) => {
                    let term = self.rows.iter().find(|r| r.id == id).map(|r| r.name.clone()).unwrap_or_default();
                    spawn_search(self.tx.clone(), ctx.clone(), self.key.trim().to_string(), id, term.clone(), false);
                    self.change = Some(ChangeGame { row: id, term, results: Vec::new(), loading: true });
                }
                UiAct::Art(id) => self.picker = Some(Picker { row: id, tab: 0 }),
                UiAct::Exe(id) => {
                    if let Some(p) = pick_exes().into_iter().next() {
                        if let Some(r) = self.rows.iter_mut().find(|r| r.id == id) {
                            r.exe = p.to_string_lossy().into_owned();
                        }
                    }
                }
            }
        }
    }

    fn ui_steam(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui.button("Atualizar lista").clicked() {
                self.refresh_shortcuts();
            }
            ui.label("Jogos de fora da Steam que estão na sua biblioteca (todos, não só os adicionados por este programa):");
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(ui.available_height() - 40.0).show(ui, |ui| {
            if self.shortcuts.is_empty() {
                ui.label("Nenhum atalho encontrado.");
            }
            for sc in self.shortcuts.iter_mut() {
                let label = format!("{}   —   {}", sc.name, sc.exe);
                ui.checkbox(&mut sc.selected, label);
            }
        });
        let sids: Vec<u32> = self.shortcuts.iter().filter(|s| s.selected).map(|s| s.sid).collect();
        ui.separator();
        ui.horizontal(|ui| {
            let b = egui::Button::new(format!("Remover {} jogo(s) da Steam", sids.len()));
            if ui.add_enabled(!sids.is_empty() && !self.busy, b).clicked() {
                self.begin(ctx, Action::Remove(sids.clone()));
            }
            ui.label(egui::RichText::new("Apaga o atalho e as imagens dele. Os arquivos do jogo no PC não são tocados.").weak());
        });
    }

    fn ui_log(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            for l in &self.log {
                ui.label(egui::RichText::new(l.clone()).small());
            }
        });
    }

    fn ui_dialogs(&mut self, ctx: &egui::Context) {
        self.ui_change(ctx);
        self.ui_picker(ctx);

        if let Some(action) = self.confirm.clone() {
            egui::Window::new("A Steam está aberta").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                ui.label("A Steam precisa estar fechada para salvar as mudanças.");
                ui.label("Posso fechar agora e reabrir no final?");
                ui.horizontal(|ui| {
                    if ui.button("Fechar a Steam e continuar").clicked() {
                        self.confirm = None;
                        self.spawn_worker(ctx, action.clone(), true);
                    }
                    if ui.button("Cancelar").clicked() {
                        self.confirm = None;
                    }
                });
            });
        }
        if self.ask_reopen {
            egui::Window::new("Steam").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                ui.label("Reabrir a Steam agora?");
                ui.horizontal(|ui| {
                    if ui.button("Sim").clicked() {
                        if let Some(s) = &self.steam {
                            let _ = steam_command(s).spawn();
                        }
                        self.ask_reopen = false;
                    }
                    if ui.button("Não").clicked() {
                        self.ask_reopen = false;
                    }
                });
            });
        }
        if let Some(n) = self.notice.clone() {
            egui::Window::new("Aviso").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, -80.0]).show(ctx, |ui| {
                ui.label(n);
                if ui.button("OK").clicked() {
                    self.notice = None;
                }
            });
        }
    }

    fn ui_change(&mut self, ctx: &egui::Context) {
        let Some(ch) = self.change.as_mut() else { return };
        let mut open = true;
        let mut search_now = false;
        let mut chosen: Option<Game> = None;
        egui::Window::new("Escolher jogo no SteamGridDB").open(&mut open).default_width(380.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut ch.term).desired_width(260.0));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Buscar").clicked() || enter {
                    search_now = true;
                }
            });
            if ch.loading {
                ui.spinner();
            }
            for g in &ch.results {
                if ui.button(g.name.clone()).clicked() {
                    chosen = Some(g.clone());
                }
            }
        });
        let row_id = ch.row;
        if search_now {
            ch.loading = true;
            spawn_search(self.tx.clone(), ctx.clone(), self.key.trim().to_string(), row_id, ch.term.clone(), false);
        }
        if let Some(g) = chosen {
            if let Some(r) = self.rows.iter_mut().find(|r| r.id == row_id) {
                r.gid = Some(g.id);
                r.name = g.name;
                r.status = "pronto".into();
                r.slots = new_slots();
            }
            self.change = None;
        } else if !open {
            self.change = None;
        }
    }

    fn ui_picker(&mut self, ctx: &egui::Context) {
        let Some(pk) = &self.picker else { return };
        let (rid, mut tab) = (pk.row, pk.tab);
        let Some(ri) = self.rows.iter().position(|r| r.id == rid) else {
            self.picker = None;
            return;
        };
        let mut open = true;
        let title = format!("Escolher arte — {}", self.rows[ri].name);
        egui::Window::new(title).id(egui::Id::new("picker")).open(&mut open).default_size([680.0, 460.0]).show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, a) in ASSETS.iter().enumerate() {
                    ui.selectable_value(&mut tab, i, a.label);
                }
            });
            ui.separator();
            let a = &ASSETS[tab];
            let row = &mut self.rows[ri];
            let gid = row.gid.unwrap_or(0);
            let slot = &mut row.slots[tab];
            if slot.state == SlotState::NotLoaded {
                slot.state = SlotState::Loading;
                spawn_options(self.tx.clone(), ctx.clone(), self.key.trim().to_string(), rid, tab, gid);
            }
            ui.horizontal(|ui| {
                if ui.selectable_label(slot.choice == Pick::Auto, "Automática (melhor avaliada)").clicked() {
                    slot.choice = Pick::Auto;
                }
                if ui.selectable_label(slot.choice == Pick::Skip, "Nenhuma").clicked() {
                    slot.choice = Pick::Skip;
                }
            });
            ui.separator();
            if slot.state == SlotState::Loading {
                ui.spinner();
            } else if slot.options.is_empty() {
                ui.label("Nenhuma imagem desse tipo para este jogo.");
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (idx, opt) in slot.options.iter().enumerate() {
                        let selected = match &slot.choice {
                            Pick::Url(u) => *u == opt.url,
                            Pick::Auto => idx == 0,
                            Pick::Skip => false,
                        };
                        let size = egui::vec2(a.thumb.0, a.thumb.1);
                        match self.thumbs.get(&opt.thumb) {
                            Some(tex) => {
                                let img = egui::Image::from_texture(tex).fit_to_exact_size(size);
                                if ui.add(egui::ImageButton::new(img).selected(selected)).clicked() {
                                    slot.choice = Pick::Url(opt.url.clone());
                                }
                            }
                            None => {
                                if self.thumb_pending.insert(opt.thumb.clone()) {
                                    spawn_thumb(self.tx.clone(), ctx.clone(), opt.thumb.clone());
                                }
                                ui.add_sized(size, egui::Spinner::new());
                            }
                        }
                    }
                });
            });
        });
        if open {
            if let Some(pk) = self.picker.as_mut() {
                pk.tab = tab;
            }
        } else {
            self.picker = None;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain(ctx);
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            self.tab = Tab::Add;
            for p in dropped {
                self.add_path(ctx, p);
            }
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| self.ui_top(ui));
        egui::TopBottomPanel::bottom("log").resizable(true).min_height(50.0).default_height(90.0).show(ctx, |ui| self.ui_log(ui));
        if self.tab == Tab::Add {
            egui::TopBottomPanel::bottom("actions").show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let b = egui::Button::new(egui::RichText::new("Adicionar à Steam").strong());
                    if ui.add_enabled(!self.busy && !self.rows.is_empty(), b).clicked() {
                        self.begin(ctx, Action::Add);
                    }
                    if self.busy {
                        ui.spinner();
                        ui.label("trabalhando…");
                    }
                });
                ui.add_space(4.0);
            });
        }
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Add => self.ui_add(ui, ctx),
            Tab::Steam => self.ui_steam(ui, ctx),
        });
        self.ui_dialogs(ctx);
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([860.0, 640.0]).with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native("Steam Art Adder", options, Box::new(|_cc| Ok(Box::new(App::new()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path, size: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; size]).unwrap();
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("saa_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn vdf_roundtrip() {
        let mut s: Vec<u8> = b"\x00shortcuts\x00\x000\x00\x02appid\x00".to_vec();
        s.extend(0x80001234u32.to_le_bytes());
        s.extend(b"\x01AppName\x00Teste\x00\x00tags\x00\x08\x08\x08\x08");
        let d = vdf_load(&s).unwrap();
        assert_eq!(vdf_dump(&d), s);
    }

    #[test]
    fn library_folder_finds_each_game() {
        let lib = tmp("lib");
        touch(&lib.join("Hades/Hades.exe"), 500);
        touch(&lib.join("Hades/unins000.exe"), 900);
        touch(&lib.join("Celeste/Celeste.exe"), 300);
        touch(&lib.join("Outro/bin/x64/outro.exe"), 100);
        let g = games_in_folder(&lib);
        let names: Vec<String> = g.iter().map(|(_, n)| n.clone()).collect();
        assert_eq!(names, vec!["Celeste", "Hades", "Outro"]);
        assert!(g[1].0.ends_with("Hades.exe"));
        fs::remove_dir_all(lib).ok();
    }

    #[test]
    fn single_game_folder() {
        let d = tmp("single");
        let game = d.join("Meu Jogo");
        touch(&game.join("bin/game_x64.exe"), 100);
        touch(&game.join("data/x.bin"), 10);
        let g = games_in_folder(&game);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].1, "Meu Jogo");
        let g2 = games_in_folder(&game.join("bin"));
        assert_eq!(g2.len(), 1);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn add_then_remove() {
        let steam = tmp("steam");
        let cfg = steam.join("userdata/1/config");
        fs::create_dir_all(cfg.join("grid")).unwrap();
        let jobs: Vec<Job> = ["A", "B", "C"]
            .iter()
            .map(|n| Job { exe: format!("C:\\J\\{n}.exe"), name: n.to_string(), gid: None, picks: vec![] })
            .collect();
        add_to_steam(&steam, "1", "k", &jobs, &|_| {}).unwrap();
        add_to_steam(&steam, "1", "k", &jobs, &|_| {}).unwrap(); // não duplica
        let list = list_shortcuts(&steam, "1");
        assert_eq!(list.len(), 3);
        // arte falsa do B, deve sumir ao remover
        let sid_b = list[1].sid;
        fs::write(cfg.join(format!("grid/{sid_b}p.png")), b"x").unwrap();
        remove_from_steam(&steam, "1", &[sid_b], &|_| {}).unwrap();
        let after = list_shortcuts(&steam, "1");
        assert_eq!(after.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["A", "C"]);
        assert!(!cfg.join(format!("grid/{sid_b}p.png")).exists());
        // chaves renumeradas 0,1
        let (root, idx) = open_shortcuts(&cfg.join("shortcuts.vdf")).unwrap();
        if let Val::Dict(d) = &root[idx].1 {
            assert_eq!(d.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["0", "1"]);
        }
        fs::remove_dir_all(steam).ok();
    }

    #[test]
    fn names() {
        assert_eq!(guess_name("C:/Jogos/Foo/Binaries/Win64/Foo-Win64-Shipping.exe"), "Foo");
        assert_eq!(guess_name("C:/x/Hades.exe"), "Hades");
        assert_eq!(enc("The Witcher 3"), "The%20Witcher%203");
    }
}
