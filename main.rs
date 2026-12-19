//! Steam Art Adder (terminal)
//! Arraste um ou mais .exe de jogos em cima do programa: ele adiciona os jogos à Steam
//! e baixa capa vertical, capa horizontal, hero, logo e ícone do SteamGridDB.

use serde_json::Value;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const API: &str = "https://www.steamgriddb.com/api/v2";
const KEY_URL: &str = "https://www.steamgriddb.com/profile/preferences/api";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) SteamArtAdder/1.0";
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

fn kv(k: &str, v: Val) -> (String, Val) {
    (k.to_string(), v)
}

fn shortcut_id(exe_quoted: &str, name: &str) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(exe_quoted.as_bytes());
    h.update(name.as_bytes());
    h.finalize() | 0x8000_0000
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

/// IDs de conta em userdata/, o mais recentemente usado primeiro.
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

fn search(key: &str, term: &str) -> Res<Vec<Value>> {
    api(&format!("/search/autocomplete/{}", enc(term)), key, &[])
}

struct Asset {
    endpoint: &'static str,
    dims: &'static str,
    suffix: &'static str,
    exts: &'static [&'static str],
    label: &'static str,
}

const IMG: &[&str] = &[".png", ".jpg", ".jpeg"];
const ICO: &[&str] = &[".png", ".ico"];
const ASSETS: [Asset; 5] = [
    Asset { endpoint: "grids", dims: "600x900,660x930,342x482", suffix: "p", exts: IMG, label: "capa vertical" },
    Asset { endpoint: "grids", dims: "920x430,460x215", suffix: "", exts: IMG, label: "capa horizontal" },
    Asset { endpoint: "heroes", dims: "", suffix: "_hero", exts: IMG, label: "hero" },
    Asset { endpoint: "logos", dims: "", suffix: "_logo", exts: IMG, label: "logo" },
    Asset { endpoint: "icons", dims: "", suffix: "_icon", exts: ICO, label: "ícone" },
];

type Art = (Vec<(&'static str, PathBuf)>, Vec<&'static str>);

fn fetch_art(key: &str, gid: i64, sid: u32, grid: &Path) -> Res<Art> {
    let mut got = Vec::new();
    let mut missing = Vec::new();
    for a in ASSETS.iter() {
        let mut params = vec![("types", "static"), ("nsfw", "false")];
        if !a.dims.is_empty() {
            params.push(("dimensions", a.dims));
        }
        let items = api(&format!("/{}/game/{gid}", a.endpoint), key, &params)?;
        let url_path = |i: &Value| -> String {
            let u = i["url"].as_str().unwrap_or("");
            u.split('?').next().unwrap_or("").to_lowercase()
        };
        let best = items
            .iter()
            .filter(|i| {
                let p = url_path(i);
                a.exts.iter().any(|e| p.ends_with(e))
            })
            .max_by_key(|i| i["score"].as_i64().unwrap_or(0));
        let Some(best) = best else {
            missing.push(a.label);
            continue;
        };
        let ext = Path::new(&url_path(best))
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_string();
        // apaga versões antigas da mesma arte (outra extensão)
        let prefix = format!("{sid}{}.", a.suffix);
        if let Ok(rd) = fs::read_dir(grid) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        let dest = grid.join(format!("{sid}{}.{ext}", a.suffix));
        fs::write(&dest, download(best["url"].as_str().unwrap_or(""))?)?;
        got.push((a.suffix, dest));
    }
    Ok((got, missing))
}

// ───────────────────────────── Núcleo ─────────────────────────────
struct Job {
    exe: String,
    name: String,
    gid: Option<i64>,
}

fn add_to_steam(steam: &Path, uid: &str, key: &str, jobs: &[Job]) -> Res<()> {
    let cfg = steam.join("userdata").join(uid).join("config");
    let grid = cfg.join("grid");
    fs::create_dir_all(&grid)?;
    let vdf_path = cfg.join("shortcuts.vdf");

    let mut root = if vdf_path.exists() {
        let data = fs::read(&vdf_path)?;
        fs::copy(&vdf_path, cfg.join("shortcuts.vdf.bak"))?;
        vdf_load(&data)?
    } else {
        Vec::new()
    };
    let idx = match root.iter().position(|(k, _)| k.eq_ignore_ascii_case("shortcuts")) {
        Some(i) => i,
        None => {
            root.push(kv("shortcuts", Val::Dict(Vec::new())));
            root.len() - 1
        }
    };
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
                if let Some(Val::Str(e)) = get_ci(d, "exe") {
                    if e.eq_ignore_ascii_case(&exe_q) {
                        exists = true;
                        if let Some(Val::Int(a)) = get_ci(d, "appid") {
                            sid = *a;
                        }
                        break;
                    }
                }
            }
        }

        let (paths, missing): Art = match job.gid {
            Some(gid) => match fetch_art(key, gid, sid, &grid) {
                Ok(x) => x,
                Err(e) if e.to_string().starts_with(AUTH_ERR) => return Err(e),
                Err(e) => {
                    println!("  [{}] erro ao baixar imagens: {e}", job.name);
                    (Vec::new(), vec!["erro de download"])
                }
            },
            None => (Vec::new(), vec!["jogo não encontrado no SteamGridDB"]),
        };

        let result = if exists {
            "já estava na Steam (imagens atualizadas)"
        } else {
            let next = shortcuts.iter().filter_map(|(k, _)| k.parse::<u32>().ok()).max().map(|m| m + 1).unwrap_or(0);
            let icon = paths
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
        println!("  ✔ {}: {result}{extra}", job.name);
    }

    fs::write(&vdf_path, vdf_dump(&root))?;
    Ok(())
}

// ───────────────────────────── Interface de terminal ─────────────────────────────
fn prompt(msg: &str) -> String {
    print!("{msg}");
    io::stdout().flush().ok();
    let mut s = String::new();
    io::stdin().read_line(&mut s).ok();
    s.trim().to_string()
}

fn yes(msg: &str) -> bool {
    !matches!(prompt(msg).to_lowercase().as_str(), "n" | "nao" | "não")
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
            let n = f.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            if ["win64", "win32", "binaries", "bin", "x64", "x86", "game"].contains(&n.as_str()) {
                folder = f.parent();
            } else {
                break;
            }
        }
        if let Some(n) = folder.and_then(|f| f.file_name()) {
            name = n.to_string_lossy().into_owned();
        }
    }
    name.replace(['_', '.'], " ").trim().to_string()
}

fn choose_game(key: &str, exe: &str) -> Res<(Option<i64>, String)> {
    let mut term = guess_name(exe);
    loop {
        let res = search(key, &term)?;
        println!("\n▶ {exe}");
        println!("  Resultados do SteamGridDB para \"{term}\":");
        if res.is_empty() {
            println!("   (nada encontrado)");
        }
        for (i, r) in res.iter().take(6).enumerate() {
            println!("   {}) {}", i + 1, r["name"].as_str().unwrap_or("?"));
        }
        let ans = prompt("  Enter = 1º | número | digite outro nome p/ buscar de novo | 0 = sem imagens: ");
        let pick = |n: usize| -> (Option<i64>, String) {
            let r = &res[n];
            (r["id"].as_i64(), r["name"].as_str().unwrap_or(&term).to_string())
        };
        if ans.is_empty() {
            return Ok(if res.is_empty() { (None, term) } else { pick(0) });
        }
        if ans == "0" {
            return Ok((None, term));
        }
        match ans.parse::<usize>() {
            Ok(n) if n >= 1 && n <= res.len().min(6) => return Ok(pick(n - 1)),
            Ok(_) => println!("  Número inválido."),
            Err(_) => term = ans,
        }
    }
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("steam_art_adder").join("key.txt")
}

fn get_key() -> String {
    if let Ok(k) = std::env::var("STEAMGRIDDB_KEY") {
        if !k.trim().is_empty() {
            return k.trim().to_string();
        }
    }
    if let Ok(k) = fs::read_to_string(config_path()) {
        if !k.trim().is_empty() {
            return k.trim().to_string();
        }
    }
    println!("Primeira vez: preciso da sua chave (grátis) da API do SteamGridDB.");
    println!("Pegue em: {KEY_URL}  (faça login, aba API, copie a chave)");
    let k = prompt("Cole a chave aqui: ");
    if !k.is_empty() {
        let p = config_path();
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(p, &k);
    }
    k
}

fn run() -> Res<()> {
    let exes: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| Path::new(a).is_file())
        .collect();
    if exes.is_empty() {
        println!("Steam Art Adder\n");
        println!("Arraste um ou mais .exe de jogos em cima de steam_art_adder.exe");
        println!("(ou rode: steam_art_adder.exe \"C:\\Jogos\\Meu Jogo\\jogo.exe\")");
        return Ok(());
    }

    let key = get_key();
    if key.is_empty() {
        return Err("Sem chave da API.".into());
    }
    let steam = match find_steam() {
        Some(s) => s,
        None => PathBuf::from(prompt("Não achei a Steam. Digite a pasta de instalação: ")),
    };
    let users = steam_users(&steam);
    let uid = match users.as_slice() {
        [] => return Err("Nenhuma conta encontrada em userdata. Abra a Steam e faça login uma vez.".into()),
        [one] => one.clone(),
        [first, ..] => {
            println!("Contas na Steam: {}. Usando a mais recente: {first}", users.join(", "));
            first.clone()
        }
    };

    let mut jobs = Vec::new();
    for exe in &exes {
        let (gid, name) = choose_game(&key, exe)?;
        jobs.push(Job { exe: exe.clone(), name, gid });
    }

    let mut reopen = false;
    if steam_running() {
        if !yes("\nA Steam precisa estar fechada para salvar. Fechar agora? [S/n]: ") {
            return Err("Cancelado: feche a Steam e rode de novo.".into());
        }
        println!("Fechando a Steam…");
        if !close_steam(&steam) {
            return Err("Não consegui fechar a Steam. Feche manualmente e tente de novo.".into());
        }
        reopen = true;
    }

    println!("\nAdicionando…");
    add_to_steam(&steam, &uid, &key, &jobs)?;
    println!("\nPronto! Os jogos estarão na sua biblioteca da Steam, com as imagens.");

    if reopen && yes("Reabrir a Steam agora? [S/n]: ") {
        let _ = steam_command(&steam).spawn();
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("\nERRO: {e}");
    }
    prompt("\nPressione Enter para sair…");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vdf_roundtrip() {
        let mut s: Vec<u8> = b"\x00shortcuts\x00\x000\x00\x02appid\x00".to_vec();
        s.extend(0x80001234u32.to_le_bytes());
        s.extend(b"\x01AppName\x00Teste\x00\x00tags\x00\x08\x08\x08\x08");
        let d = vdf_load(&s).unwrap();
        assert_eq!(vdf_dump(&d), s);
    }

    #[test]
    fn names() {
        assert_eq!(guess_name("C:/Jogos/Foo/Binaries/Win64/Foo-Win64-Shipping.exe"), "Foo");
        assert_eq!(guess_name("C:/x/Hades.exe"), "Hades");
        assert_eq!(enc("The Witcher 3"), "The%20Witcher%203");
    }

    #[test]
    fn writes_shortcut_without_network() {
        let steam = std::env::temp_dir().join(format!("sa_test_{}", std::process::id()));
        let cfg = steam.join("userdata/123/config");
        fs::create_dir_all(&cfg).unwrap();
        let jobs = vec![Job { exe: "C:\\J\\a.exe".into(), name: "A".into(), gid: None }];
        add_to_steam(&steam, "123", "k", &jobs).unwrap();
        add_to_steam(&steam, "123", "k", &jobs).unwrap(); // não duplica
        let d = vdf_load(&fs::read(cfg.join("shortcuts.vdf")).unwrap()).unwrap();
        match &d[0].1 {
            Val::Dict(sc) => assert_eq!(sc.len(), 1),
            _ => panic!(),
        }
        assert!(cfg.join("shortcuts.vdf.bak").exists());
        fs::remove_dir_all(steam).ok();
    }
}
