//! Скины и плащи через официальный Minecraft Services API.
use crate::{auth, e, json, R};
use serde_json::{json as j, Value};

const PROFILE: &str = "https://api.minecraftservices.com/minecraft/profile";

async fn send(account: &str, make: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder) -> R<()> {
    let c = reqwest::Client::new();
    let token = auth::session(&c, account).await?.token;
    let resp = make(&c).bearer_auth(token).send().await.map_err(e)?;
    if !resp.status().is_success() { return Err(format!("Minecraft не принял изменение: {}", resp.status())); }
    Ok(())
}

/// Ник, скины и плащи текущего аккаунта.
#[tauri::command]
pub async fn profile(account: String) -> R<Value> {
    let c = reqwest::Client::new();
    let token = auth::session(&c, &account).await?.token;
    c.get(PROFILE).bearer_auth(token).send().await.map_err(e)?.error_for_status().map_err(e)?.json().await.map_err(e)
}

/// Возвращает свойство textures (base64) игрока с указанным ником.
#[tauri::command]
pub async fn lookup(name: String) -> R<String> {
    if name.is_empty() || !name.chars().all(|x| x.is_ascii_alphanumeric() || x == '_') { return Err("Неверный ник".into()); }
    let c = reqwest::Client::new();
    let who = json(&c, &format!("https://api.mojang.com/users/profiles/minecraft/{name}")).await.map_err(|_| "Игрок не найден")?;
    let id = who["id"].as_str().ok_or("Игрок не найден")?;
    let p = json(&c, &format!("https://sessionserver.mojang.com/session/minecraft/profile/{id}")).await?;
    Ok(p["properties"][0]["value"].as_str().ok_or("У игрока нет скина")?.into())
}

#[tauri::command]
pub async fn set_skin(account: String, url: String, variant: String) -> R<()> {
    send(&account, |c| c.post(format!("{PROFILE}/skins")).json(&j!({"variant": variant, "url": url}))).await
}

/// Без id плащ снимается.
#[tauri::command]
pub async fn set_cape(account: String, id: Option<String>) -> R<()> {
    send(&account, |c| match id {
        Some(id) => c.put(format!("{PROFILE}/capes/active")).json(&j!({"capeId": id})),
        None => c.delete(format!("{PROFILE}/capes/active")),
    }).await
}
