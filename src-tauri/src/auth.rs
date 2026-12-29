//! Вход через Microsoft (код устройства), несколько аккаунтов, токены в системном хранилище.
use crate::{e, s, R};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};

const CLIENT_ID: &str = "3932db81-9cc7-4a8b-8f79-7d0a20a50870";
const MS: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0";
const SCOPE: &str = "XboxLive.signin offline_access";

pub struct Session { pub name: String, pub uuid: String, pub token: String }

async fn read(r: reqwest::RequestBuilder, step: &str) -> R<Value> {
    let resp = r.header("Accept", "application/json").send().await.map_err(e)?;
    let code = resp.status();
    if !code.is_success() { return Err(format!("Ошибка на шаге «{step}»: {code}")); }
    resp.json().await.map_err(e)
}

fn file() -> R<PathBuf> {
    let d = directories::ProjectDirs::from("dev", "example", "launcher").ok_or("Нет папки данных")?;
    fs::create_dir_all(d.data_dir()).map_err(e)?;
    Ok(d.data_dir().join("accounts.json"))
}
fn key(uuid: &str) -> R<keyring::Entry> { keyring::Entry::new("d4n3-launcher", uuid).map_err(e) }

#[tauri::command]
pub fn accounts() -> Vec<Value> {
    file().ok().and_then(|p| fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}
fn save(list: &[Value]) -> R<()> { fs::write(file()?, serde_json::to_vec(list).map_err(e)?).map_err(e) }

#[tauri::command]
pub fn remove_account(uuid: String) -> R<()> {
    let _ = key(&uuid)?.delete_credential();
    let mut list = accounts();
    list.retain(|a| s(&a["uuid"]) != uuid);
    save(&list)
}

/// Цепочка Microsoft → Xbox Live → XSTS → Minecraft. Заодно проверяет, что игра есть на аккаунте.
async fn minecraft(c: &reqwest::Client, ms_token: &str) -> R<Session> {
    let xbl = read(c.post("https://user.auth.xboxlive.com/user/authenticate").json(&json!({
        "Properties": {"AuthMethod": "RPS", "SiteName": "user.auth.xboxlive.com", "RpsTicket": format!("d={ms_token}")},
        "RelyingParty": "http://auth.xboxlive.com", "TokenType": "JWT"})), "Xbox Live").await?;
    let xsts = read(c.post("https://xsts.auth.xboxlive.com/xsts/authorize").json(&json!({
        "Properties": {"SandboxId": "RETAIL", "UserTokens": [s(&xbl["Token"])]},
        "RelyingParty": "rp://api.minecraftservices.com/", "TokenType": "JWT"})),
        "XSTS (проверьте, что у аккаунта есть профиль Xbox)").await?;
    let id = format!("XBL3.0 x={};{}", s(&xsts["DisplayClaims"]["xui"][0]["uhs"]), s(&xsts["Token"]));
    let mc = read(c.post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&json!({ "identityToken": id })), "вход в Minecraft").await?;
    let token = s(&mc["access_token"]).to_string();
    let p = read(c.get("https://api.minecraftservices.com/minecraft/profile").bearer_auth(&token),
        "профиль (на аккаунте нет Minecraft Java или не выбран ник)").await?;
    Ok(Session { name: s(&p["name"]).into(), uuid: s(&p["id"]).into(), token })
}

#[tauri::command]
pub async fn login_start() -> R<Value> {
    let c = reqwest::Client::new();
    read(c.post(format!("{MS}/devicecode")).form(&[("client_id", CLIENT_ID), ("scope", SCOPE)]), "получение кода").await
}

#[tauri::command]
pub async fn login_finish(device_code: String, interval: u64, expires: u64) -> R<String> {
    let c = reqwest::Client::new();
    let step = interval.max(5);
    for _ in 0..expires / step {
        tauri::async_runtime::spawn_blocking(move || std::thread::sleep(Duration::from_secs(step))).await.map_err(e)?;
        let t: Value = c.post(format!("{MS}/token")).form(&[("client_id", CLIENT_ID), ("device_code", device_code.as_str()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code")])
            .send().await.map_err(e)?.json().await.map_err(e)?;
        if t["error"] == "authorization_pending" || t["error"] == "slow_down" { continue; }
        if !t["error"].is_null() { return Err(format!("Вход не удался: {}", s(&t["error"]))); }
        let session = minecraft(&c, s(&t["access_token"])).await?;
        key(&session.uuid)?.set_secret(s(&t["refresh_token"]).as_bytes()).map_err(e)?;
        let mut list = accounts();
        list.retain(|a| s(&a["uuid"]) != session.uuid);
        list.push(json!({"uuid": session.uuid, "name": session.name}));
        save(&list)?;
        return Ok(session.uuid);
    }
    Err("Время кода истекло, попробуйте ещё раз".into())
}

/// Обновляет вход сохранённого аккаунта перед запуском игры.
pub async fn session(c: &reqwest::Client, uuid: &str) -> R<Session> {
    let old = String::from_utf8(key(uuid)?.get_secret().map_err(|_| "Войдите в аккаунт заново")?).map_err(e)?;
    let t = read(c.post(format!("{MS}/token")).form(&[("client_id", CLIENT_ID), ("scope", SCOPE),
        ("grant_type", "refresh_token"), ("refresh_token", old.as_str())]), "обновление входа (войдите заново)").await?;
    if let Some(new) = t["refresh_token"].as_str() { key(uuid)?.set_secret(new.as_bytes()).map_err(e)?; }
    minecraft(c, s(&t["access_token"])).await
}
