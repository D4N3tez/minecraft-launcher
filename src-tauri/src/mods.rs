//! Forge и Fabric, каталог Modrinth.
use crate::{download, e, json, s, R};
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}, process::Command};

const API: &str = "https://api.modrinth.com/v2";

pub fn root() -> R<PathBuf> {
    Ok(directories::ProjectDirs::from("dev", "example", "launcher").ok_or("Нет папки данных")?.data_dir().into())
}
pub fn instance(version: &str, loader: &str) -> R<PathBuf> {
    let name = if loader == "vanilla" { version.to_string() } else { format!("{version}-{loader}") };
    Ok(root()?.join("instances").join(name))
}
fn client() -> R<reqwest::Client> {
    reqwest::Client::builder().user_agent("D4N3tez/minecraft-launcher").build().map_err(e)
}

/// «group:artifact:version[:classifier]» → путь в Maven.
pub fn maven_path(name: &str) -> String {
    let p: Vec<&str> = name.split(':').collect();
    if p.len() < 3 { return name.into(); }
    let class = p.get(3).map(|c| format!("-{c}")).unwrap_or_default();
    format!("{}/{}/{}/{}-{}{class}.jar", p[0].replace('.', "/"), p[1], p[2], p[1], p[2])
}

/// Возвращает JSON профиля загрузчика, при необходимости устанавливая его.
pub async fn prepare(c: &reqwest::Client, version: &str, loader: &str, java: &Path) -> R<Value> {
    if loader == "fabric" {
        let base = format!("https://meta.fabricmc.net/v2/versions/loader/{version}");
        let list = json(c, &base).await?;
        let lv = list[0]["loader"]["version"].as_str().ok_or("Для этой версии нет Fabric")?;
        return json(c, &format!("{base}/{lv}/profile/json")).await;
    }
    let promos = json(c, "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json").await?;
    let fv = ["recommended", "latest"].iter().find_map(|k| promos["promos"][format!("{version}-{k}")].as_str())
        .ok_or("Для этой версии нет Forge")?;
    let root = root()?;
    let id = format!("{version}-forge-{fv}");
    let profile = root.join("versions").join(&id).join(format!("{id}.json"));
    let done = root.join("versions").join(&id).join("installed");
    if !done.exists() {
        let url = format!("https://maven.minecraftforge.net/net/minecraftforge/forge/{version}-{fv}/forge-{version}-{fv}-installer.jar");
        let sha = c.get(format!("{url}.sha1")).send().await.map_err(e)?.error_for_status().map_err(e)?.text().await.map_err(e)?;
        let jar = root.join("installers").join(format!("{id}.jar"));
        download(c, url, jar.clone(), sha.trim().into()).await?;
        let profiles = root.join("launcher_profiles.json");
        if !profiles.exists() { fs::write(&profiles, r#"{"profiles":{}}"#).map_err(e)?; }
        let java = java.to_path_buf();
        let dir = root.clone();
        let out = tauri::async_runtime::spawn_blocking(move || {
            Command::new(java).current_dir(&dir).arg("-jar").arg(jar).arg("--installClient").arg(&dir).output()
        }).await.map_err(e)?.map_err(e)?;
        if !out.status.success() {
            let _ = fs::write(root.join("forge-install.log"), &out.stdout);
            return Err(format!("Forge не установился. Подробности: {}", root.join("forge-install.log").display()));
        }
        fs::write(&done, "").map_err(e)?;
    }
    serde_json::from_slice(&fs::read(profile).map_err(e)?).map_err(e)
}

#[tauri::command]
pub async fn search(query: String, kind: String, version: String, loader: String, offset: u32) -> R<Value> {
    let mut facets = vec![vec![format!("project_type:{kind}")], vec![format!("versions:{version}")]];
    if kind == "mod" { facets.push(vec![format!("categories:{loader}")]); }
    let facets = serde_json::to_string(&facets).map_err(e)?;
    let index = if query.is_empty() { "downloads" } else { "relevance" };
    let offset = offset.to_string();
    let r: Value = client()?.get(format!("{API}/search"))
        .query(&[("query", query.as_str()), ("facets", facets.as_str()), ("limit", "20"), ("index", index), ("offset", offset.as_str())])
        .send().await.map_err(e)?.error_for_status().map_err(e)?.json().await.map_err(e)?;
    Ok(r["hits"].clone())
}

/// Ставит проект в сборку вместе с обязательными зависимостями.
#[tauri::command]
pub async fn install(id: String, kind: String, version: String, loader: String) -> R<usize> {
    let c = client()?;
    let folder = match kind.as_str() { "resourcepack" => "resourcepacks", "shader" => "shaderpacks", _ => "mods" };
    let dir = instance(&version, &loader)?.join(folder);
    let (mut queue, mut seen) = (vec![id], vec![]);
    while let Some(project) = queue.pop() {
        if seen.contains(&project) { continue; }
        let versions = format!("[\"{version}\"]");
        let mut q = vec![("game_versions", versions)];
        if kind == "mod" { q.push(("loaders", format!("[\"{loader}\"]"))); }
        let r: Value = c.get(format!("{API}/project/{project}/version")).query(&q)
            .send().await.map_err(e)?.error_for_status().map_err(e)?.json().await.map_err(e)?;
        let v = &r[0];
        let files = v["files"].as_array().ok_or("Нет файла для этой версии игры")?;
        let f = files.iter().find(|f| f["primary"] == true).or_else(|| files.first()).ok_or("Нет файла")?;
        let name = Path::new(s(&f["filename"])).file_name().ok_or("Неверное имя файла")?;
        download(&c, s(&f["url"]).into(), dir.join(name), s(&f["hashes"]["sha1"]).into()).await?;
        for d in v["dependencies"].as_array().into_iter().flatten() {
            if d["dependency_type"] == "required" { if let Some(p) = d["project_id"].as_str() { queue.push(p.into()); } }
        }
        seen.push(project);
    }
    Ok(seen.len())
}

#[tauri::command]
pub fn open_folder(version: String, loader: String) -> R<()> {
    let dir = instance(&version, &loader)?;
    for sub in ["mods", "resourcepacks", "shaderpacks"] { fs::create_dir_all(dir.join(sub)).map_err(e)?; }
    let app = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    Command::new(app).arg(dir).spawn().map_err(e)?;
    Ok(())
}
