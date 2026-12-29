#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod auth;
mod cosmetics;
mod mods;
use futures::{stream, StreamExt, TryStreamExt};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::{fs, path::{Path, PathBuf}, process::Command};
use tauri::Emitter;

const MANIFEST: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const RUNTIMES: &str = "https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json";
type R<T> = Result<T, String>;
fn e<E: std::fmt::Display>(x: E) -> String { x.to_string() }
fn s(v: &Value) -> &str { v.as_str().unwrap_or("") }

async fn json(c: &reqwest::Client, url: &str) -> R<Value> {
    c.get(url).send().await.map_err(e)?.error_for_status().map_err(e)?.json().await.map_err(e)
}

/// Скачивает файл, если его нет или не совпадает SHA-1.
async fn download(c: &reqwest::Client, url: String, path: PathBuf, hash: String) -> R<()> {
    let ok = |b: &[u8]| Sha1::digest(b).iter().map(|x| format!("{x:02x}")).collect::<String>() == hash;
    if fs::read(&path).map(|b| ok(&b)).unwrap_or(false) { return Ok(()); }
    let bytes = c.get(&url).send().await.map_err(e)?.error_for_status().map_err(e)?.bytes().await.map_err(e)?;
    if !ok(&bytes) { return Err(format!("Файл повреждён при загрузке: {url}")); }
    fs::create_dir_all(path.parent().ok_or("Неверный путь")?).map_err(e)?;
    fs::write(path, bytes).map_err(e)
}

fn os() -> &'static str {
    match std::env::consts::OS { "macos" => "osx", x => x }
}

/// Правила Mojang: действует последнее подходящее. Из «фич» включаем только демо.
fn allowed(rules: &Value, demo: bool) -> bool {
    let Some(list) = rules.as_array() else { return true };
    let mut result = false;
    for r in list {
        let os_ok = r["os"]["name"].as_str().map_or(true, |n| n == os());
        let arch_ok = r["os"]["arch"].as_str().map_or(true, |a| a == std::env::consts::ARCH);
        let feat_ok = r["features"].as_object().map_or(true, |f| f.keys().all(|k| demo && k == "is_demo_user"));
        if os_ok && arch_ok && feat_ok { result = r["action"] == "allow"; }
    }
    result
}

fn natives_match(name: &str) -> bool {
    let Some(class) = name.split(':').nth(3).filter(|c| c.starts_with("natives-")) else { return true };
    let arch = if std::env::consts::ARCH == "aarch64" { "-arm64" } else { "" };
    class == format!("natives-{}{arch}", std::env::consts::OS)
}

#[tauri::command]
async fn versions() -> R<Vec<String>> {
    let m = json(&reqwest::Client::new(), MANIFEST).await?;
    let mut out = vec![];
    for v in m["versions"].as_array().ok_or("Пустой список версий")? {
        if v["type"] == "release" { out.push(s(&v["id"]).to_string()); }
        if v["id"] == "1.19" { break; }
    }
    Ok(out)
}

/// Скачивает официальную Java от Mojang под нужную версию игры и возвращает путь к ней.
async fn ensure_java(c: &reqwest::Client, root: &Path, component: &str) -> R<PathBuf> {
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "mac-os-arm64",
        ("macos", _) => "mac-os",
        ("windows", "aarch64") => "windows-arm64",
        ("windows", _) => "windows-x64",
        _ => "linux",
    };
    let all = json(c, RUNTIMES).await?;
    let url = all[platform][component][0]["manifest"]["url"].as_str()
        .ok_or_else(|| format!("Для этой системы нет Java «{component}»"))?.to_string();
    let manifest = json(c, &url).await?;
    let list = manifest["files"].as_object().ok_or("Пустой список файлов Java")?;
    let dir = root.join("runtime").join(format!("{component}-{platform}"));

    let jobs: Vec<_> = list.iter().filter(|(_, f)| f["type"] == "file").map(|(name, f)| {
        let raw = &f["downloads"]["raw"];
        (s(&raw["url"]).to_string(), dir.join(name), s(&raw["sha1"]).to_string())
    }).collect();
    stream::iter(jobs).map(|(u, p, h)| download(c, u, p, h)).buffer_unordered(16).try_collect::<Vec<_>>().await?;

    #[cfg(unix)]
    for (name, f) in list {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let path = dir.join(name);
        if f["executable"] == true {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(e)?;
        } else if f["type"] == "link" && fs::symlink_metadata(&path).is_err() {
            fs::create_dir_all(path.parent().ok_or("Неверный путь")?).map_err(e)?;
            symlink(s(&f["target"]), &path).map_err(e)?;
        }
    }

    Ok(dir.join(match std::env::consts::OS {
        "macos" => "jre.bundle/Contents/Home/bin/java",
        "windows" => "bin/javaw.exe",
        _ => "bin/java",
    }))
}

#[tauri::command]
async fn play(app: tauri::AppHandle, version: String, memory: u32, account: Option<String>, loader: String) -> R<String> {
    if os() == "linux" && std::env::consts::ARCH != "x86_64" { return Err("Linux на ARM пока не поддерживается".into()); }
    let say = |t: &str| { let _ = app.emit("status", t); };
    let c = reqwest::Client::new();
    let dirs = directories::ProjectDirs::from("dev", "example", "launcher").ok_or("Нет папки данных")?;
    let root = dirs.data_dir();
    let (libs, assets) = (root.join("libraries"), root.join("assets"));
    let game = mods::instance(&version, &loader)?;
    let natives = game.join("natives");
    fs::create_dir_all(&natives).map_err(e)?;

    let session = match &account {
        Some(id) => { say("Проверяю аккаунт…"); Some(auth::session(&c, id).await?) }
        None => None,
    };
    let demo = session.is_none();
    let (name, uuid, token) = session.map_or(("Player".into(), "0".repeat(32), "0".into()), |x| (x.name, x.uuid, x.token));
    say("Читаю описание версии…");
    let m = json(&c, MANIFEST).await?;
    let entry = m["versions"].as_array().and_then(|a| a.iter().find(|v| s(&v["id"]) == version)).ok_or("Версия не найдена")?;
    let v = json(&c, s(&entry["url"])).await?;

    say("Готовлю Java…");
    let component = v["javaVersion"]["component"].as_str().unwrap_or("java-runtime-gamma");
    let java = ensure_java(&c, root, component).await?;
    let extra = if loader == "vanilla" { Value::Null } else {
        say("Ставлю загрузчик модов, это может занять несколько минут…");
        mods::prepare(&c, &version, &loader, &java).await?
    };
    let id = extra["id"].as_str().unwrap_or(&version).to_string();

    let mut files: Vec<(String, PathBuf, String)> = vec![];
    let mut add = |d: &Value, p: PathBuf| files.push((s(&d["url"]).into(), p, s(&d["sha1"]).into()));
    let mut cp = vec![];
    let mut taken = std::collections::HashSet::new();
    // Библиотеки загрузчика идут первыми и заменяют одноимённые ванильные.
    for l in extra["libraries"].as_array().into_iter().flatten().chain(v["libraries"].as_array().ok_or("Нет библиотек")?) {
        let name = s(&l["name"]);
        if !allowed(&l["rules"], false) || !natives_match(name) { continue; }
        let parts: Vec<&str> = name.split(':').collect();
        if !taken.insert((parts.first().copied(), parts.get(1).copied(), parts.get(3).copied())) { continue; }
        let art = &l["downloads"]["artifact"];
        if !art.is_null() {
            let p = libs.join(s(&art["path"]));
            cp.push(p.to_string_lossy().into_owned());
            if !s(&art["url"]).is_empty() { add(art, p); }
        } else if let Some(base) = l["url"].as_str() {
            let rel = mods::maven_path(name);
            let url = format!("{}/{rel}", base.trim_end_matches('/'));
            let sha = match l["sha1"].as_str() {
                Some(h) => h.to_string(),
                None => c.get(format!("{url}.sha1")).send().await.map_err(e)?.error_for_status().map_err(e)?.text().await.map_err(e)?.trim().into(),
            };
            let p = libs.join(rel);
            cp.push(p.to_string_lossy().into_owned());
            add(&serde_json::json!({"url": url, "sha1": sha}), p);
        }
    }
    let client = root.join("versions").join(&id).join(format!("{id}.jar"));
    cp.push(client.to_string_lossy().into_owned());
    add(&v["downloads"]["client"], client);

    let idx = &v["assetIndex"];
    let idx_path = assets.join("indexes").join(format!("{}.json", s(&idx["id"])));
    download(&c, s(&idx["url"]).into(), idx_path.clone(), s(&idx["sha1"]).into()).await?;
    let index: Value = serde_json::from_slice(&fs::read(idx_path).map_err(e)?).map_err(e)?;
    for o in index["objects"].as_object().ok_or("Пустой индекс ресурсов")?.values() {
        let h = s(&o["hash"]);
        let pre = h.get(..2).ok_or("Неверный хеш")?;
        files.push((format!("https://resources.download.minecraft.net/{pre}/{h}"), assets.join("objects").join(pre).join(h), h.into()));
    }

    say("Проверяю и скачиваю файлы игры…");
    let total = files.len();
    let mut done = 0;
    let mut work = stream::iter(files).map(|(u, p, h)| download(&c, u, p, h)).buffer_unordered(16);
    while work.try_next().await?.is_some() {
        done += 1;
        if done % 25 == 0 || done == total { let _ = app.emit("progress", done * 100 / total); }
    }

    let text = |p: &Path| p.to_string_lossy().into_owned();
    let vars = [
        ("auth_player_name", name), ("version_name", id.clone()), ("library_directory", text(&libs)),
        ("classpath_separator", if cfg!(windows) { ";" } else { ":" }.to_string()),
        ("game_directory", text(&game)), ("assets_root", text(&assets)),
        ("assets_index_name", s(&idx["id"]).into()), ("auth_uuid", uuid),
        ("auth_access_token", token), ("clientid", "0".into()), ("auth_xuid", "0".into()),
        ("user_type", "msa".into()), ("version_type", "release".into()),
        ("natives_directory", text(&natives)), ("launcher_name", "launcher".into()),
        ("launcher_version", "0.1".into()),
        ("classpath", cp.join(if cfg!(windows) { ";" } else { ":" })),
    ];
    let fill = |x: &str| vars.iter().fold(x.to_string(), |acc, (k, val)| acc.replace(&format!("${{{k}}}"), val));
    let expand = |list: &Value| -> Vec<String> {
        let mut out = vec![];
        for a in list.as_array().into_iter().flatten() {
            if let Some(x) = a.as_str() { out.push(fill(x)); }
            else if allowed(&a["rules"], demo) {
                match &a["value"] {
                    Value::Array(xs) => out.extend(xs.iter().map(|x| fill(s(x)))),
                    x => out.push(fill(s(x))),
                }
            }
        }
        out
    };

    let log = fs::File::create(game.join("launcher.log")).map_err(e)?;
    let mut child = Command::new(&java)
        .current_dir(&game)
        .arg(format!("-Xmx{memory}G"))
        .args(expand(&v["arguments"]["jvm"]))
        .args(expand(&extra["arguments"]["jvm"]))
        .arg(extra["mainClass"].as_str().unwrap_or(s(&v["mainClass"])))
        .args(expand(&v["arguments"]["game"]))
        .args(expand(&extra["arguments"]["game"]))
        .stdout(log.try_clone().map_err(e)?)
        .stderr(log)
        .spawn()
        .map_err(|x| format!("Не удалось запустить Java: {x}"))?;

    say("Запускаю игру…");
    std::thread::sleep(std::time::Duration::from_secs(5));
    if let Some(code) = child.try_wait().map_err(e)? {
        return Err(format!("Игра закрылась ({code}). Подробности: {}", text(&game.join("launcher.log"))));
    }
    Ok("Игра запущена".into())
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![versions, play, auth::accounts, auth::remove_account, auth::login_start, auth::login_finish, mods::search, mods::install, mods::open_folder, cosmetics::profile, cosmetics::lookup, cosmetics::set_skin, cosmetics::set_cape])
        .run(tauri::generate_context!())
        .expect("не удалось открыть окно");
}
