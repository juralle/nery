use std::time::Duration;

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri_plugin_opener::OpenerExt;

use super::{
    OUR_WINDOWS, get_setting, init_db, license, lock, mcp, require_window, set_setting, textproc,
    vault,
};

const CLOUD_PRODUCT_ID: &str = match option_env!("NERY_PRO_PRODUCT_ID") {
    Some(v) => v,
    None => "6b3314d17c1bf8483457485d",
};
const CLOUD_CHECKOUT_URL: &str = match option_env!("NERY_PRO_CHECKOUT_URL") {
    Some(v) => v,
    None => "https://nery.pocketsflow.com/6b3314d17c1bf8483457485d",
};
const CLOUD_URL: &str = match option_env!("NERY_CLOUD_URL") {
    Some(v) => v,
    None => "",
};
const TEST_MODE: Option<&str> = option_env!("NERY_CLOUD_TEST_MODE");

const RECHECK_SECS: i64 = 3600;
const CONNECT_SECS: u64 = 5;
const MAX_SYSTEM_UNITS: usize = 2_000;
const MAX_PROMPT_UNITS: usize = 11_500;
const MAX_QUESTION_UNITS: usize = 1_000;

#[derive(Serialize, Deserialize, Clone)]
struct Pass {
    key: String,
    instance_id: String,
    expires_at: i64,
    validated_at: i64,
    blocked: Option<String>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn test_mode() -> bool {
    TEST_MODE == Some("1")
}

fn setting(app: &tauri::AppHandle, key: &str) -> Option<String> {
    init_db(app).ok().and_then(|c| get_setting(&c, key))
}

fn put(app: &tauri::AppHandle, key: &str, value: &str) -> Result<(), String> {
    let conn = init_db(app).map_err(|e| e.to_string())?;
    set_setting(&conn, key, value)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn load(app: &tauri::AppHandle) -> Option<Pass> {
    let stored = setting(app, "cloud_pass").filter(|v| !v.is_empty())?;
    let sealed: Option<Vec<u8>> = (0..stored.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(stored.get(i..i + 2)?, 16).ok())
        .collect();
    serde_json::from_slice(&vault::unprotect_secret(&sealed?).ok()?).ok()
}

fn store(app: &tauri::AppHandle, pass: &Pass) -> Result<(), String> {
    let plain = serde_json::to_vec(pass).map_err(|e| e.to_string())?;
    let hex: String = vault::protect_secret(&plain)?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    put(app, "cloud_pass", &hex)
}

fn state_of(pass: Option<&Pass>, at: i64) -> &'static str {
    match pass {
        None => "missing",
        Some(p) if p.blocked.is_some() => "disabled",
        Some(p) if p.expires_at <= at => "expired",
        Some(_) => "active",
    }
}

fn days_left(expires_at: i64, at: i64) -> i64 {
    ((expires_at - at).max(0) + 86_399) / 86_400
}

fn parse_expiry(v: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(v["expiresAt"].as_str()?)
        .ok()
        .map(|d| d.timestamp())
}

fn explain(code: &str) -> &'static str {
    match code {
        "license_expired" => "This pass has expired. Buy a new 30-day pass.",
        "license_disabled" => "This pass was disabled, usually after a refund.",
        "license_not_found" => "That key was not found. Use the key from your pass receipt.",
        "activation_limit_reached" => {
            "This pass is already in use on another PC. Remove it there first."
        }
        "instance_not_found" => "This pass is no longer activated on this PC. Activate it again.",
        _ => "This is not an active Nery AI pass.",
    }
}

fn accept(v: &Value, at: i64, allow_test: bool) -> Result<i64, String> {
    if v["valid"].as_bool() != Some(true) {
        return Err(explain(v["code"].as_str().unwrap_or("")).into());
    }
    if v["productId"].as_str() != Some(CLOUD_PRODUCT_ID) {
        return Err("That key is for a different product.".into());
    }
    if v["testMode"].as_bool() == Some(true) && !allow_test {
        return Err("Test keys do not work in this build.".into());
    }
    let expires_at = parse_expiry(v)
        .ok_or("This key has no expiry date. The pass product needs a 30-day validity.")?;
    if expires_at <= at {
        return Err(explain("license_expired").into());
    }
    Ok(expires_at)
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(CONNECT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Nery/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

async fn license_call(action: &str, body: Value) -> Result<Value, String> {
    let res = client()?
        .post(format!("https://api.pocketsflow.com/licenses/{action}"))
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|_| "Could not reach the license server.".to_string())?;
    let status = res.status().as_u16();
    if status == 429 || status >= 500 {
        return Err("The license server is busy. Try again in a minute.".into());
    }
    res.json()
        .await
        .map_err(|_| "The license server sent an unexpected response.".to_string())
}

fn key_body(key: &str, instance_id: &str) -> Value {
    json!({ "productId": CLOUD_PRODUCT_ID, "licenseKey": key, "instanceId": instance_id })
}

async fn revalidate(app: &tauri::AppHandle, force: bool) -> Result<(), String> {
    let Some(pass) = load(app) else { return Ok(()) };
    if !force && now() - pass.validated_at < RECHECK_SECS {
        return Ok(());
    }
    let v = license_call("validate", key_body(&pass.key, &pass.instance_id)).await?;
    let Some(mut current) = load(app).filter(|p| p.key == pass.key) else {
        return Ok(());
    };
    match v["code"].as_str() {
        _ if v["valid"].as_bool() == Some(true) => {
            current.expires_at = accept(&v, now(), test_mode())?;
            current.blocked = None;
        }
        Some("license_expired") => {
            current.expires_at = parse_expiry(&v).unwrap_or_else(now).min(now());
        }
        Some(c @ ("license_disabled" | "license_not_found" | "instance_not_found")) => {
            current.blocked = Some(c.to_string());
        }
        _ => return Err("The license server sent an unexpected response.".into()),
    }
    current.validated_at = now();
    store(app, &current)
}

fn clip(text: &str, max_units: usize) -> String {
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= max_units
        })
        .collect()
}

fn build_prompt(context: &str, question: &str) -> String {
    let tail = format!(
        "\n\nQUESTION: {}",
        clip(&textproc::redact(question), MAX_QUESTION_UNITS)
    );
    let room = MAX_PROMPT_UNITS - tail.encode_utf16().count() - "CONTEXT\n".len();
    format!("CONTEXT\n{}{tail}", clip(&textproc::redact(context), room))
}

pub fn wanted(app: &tauri::AppHandle) -> bool {
    setting(app, "cloud_enabled").as_deref() == Some("1")
}

fn flag(app: &tauri::AppHandle, key: &str) -> bool {
    setting(app, key).as_deref() == Some("1")
}

fn usable(app: &tauri::AppHandle) -> bool {
    !lock::is_locked()
        && license::has_access(app)
        && state_of(load(app).as_ref(), now()) == "active"
}

pub fn deep_wanted(app: &tauri::AppHandle) -> bool {
    flag(app, "cloud_deep") && usable(app)
}

pub fn recap_wanted(app: &tauri::AppHandle) -> bool {
    flag(app, "cloud_recap") && usable(app)
}

pub fn transcribe_wanted(app: &tauri::AppHandle) -> bool {
    flag(app, "cloud_transcribe") && usable(app)
}

async fn call(app: &tauri::AppHandle, path: &str, body: Value) -> Result<Value, String> {
    if CLOUD_URL.is_empty() {
        return Err("Cloud AI is not set up in this build.".into());
    }
    let _ = revalidate(app, false).await;
    let pass = load(app);
    match state_of(pass.as_ref(), now()) {
        "active" => {}
        "expired" => return Err("Your cloud pass has expired.".into()),
        "disabled" => return Err("Your cloud pass is disabled.".into()),
        _ => return Err("No cloud pass is active on this PC.".into()),
    }
    let Some(mut pass) = pass else {
        return Err("No cloud pass is active on this PC.".into());
    };
    let res = client()?
        .post(format!("{}{path}", CLOUD_URL.trim_end_matches('/')))
        .bearer_auth(&pass.key)
        .header("x-instance", &pass.instance_id)
        .json(&body)
        .send()
        .await
        .map_err(|_| "Could not reach Nery AI.".to_string())?;
    let v: Value = res
        .json()
        .await
        .map_err(|_| "Nery AI sent an unexpected response.".to_string())?;
    if path == "/v1/ask" && v["limit"].is_u64() {
        let usage = json!({ "used": v["used"], "limit": v["limit"], "resets_at": v["resetsAt"] });
        let _ = put(app, "cloud_usage", &usage.to_string());
    }
    if v["text"].is_string() {
        return Ok(v);
    }
    match v["code"].as_str() {
        Some("expired") => pass.expires_at = now(),
        Some(c @ ("disabled" | "invalid_key" | "not_activated")) => {
            pass.blocked = Some(c.to_string())
        }
        _ => {}
    }
    let _ = store(app, &pass);
    Err(v["error"].as_str().unwrap_or("Nery AI failed.").to_string())
}

fn text_of(v: Value) -> String {
    v["text"].as_str().unwrap_or("").to_string()
}

pub async fn ask(app: &tauri::AppHandle, context: &str, question: &str) -> Result<String, String> {
    let body = json!({ "prompt": build_prompt(context, question) });
    call(app, "/v1/ask", body).await.map(text_of)
}

pub async fn describe(app: &tauri::AppHandle, image: &str) -> Result<String, String> {
    let body = json!({ "kind": "describe", "image": image });
    call(app, "/v1/task", body).await.map(text_of)
}

pub async fn transcribe(
    app: &tauri::AppHandle,
    audio: &str,
    language: &str,
) -> Result<String, String> {
    let body = json!({ "audio": audio, "language": language });
    call(app, "/v1/transcribe", body).await.map(text_of)
}

pub async fn summarize(
    app: &tauri::AppHandle,
    system: &str,
    prompt: &str,
    as_json: bool,
) -> Result<String, String> {
    let body = json!({
        "kind": "summary",
        "system": clip(system, MAX_SYSTEM_UNITS),
        "prompt": clip(&textproc::redact(prompt), MAX_PROMPT_UNITS),
        "json": as_json
    });
    call(app, "/v1/task", body).await.map(text_of)
}

#[tauri::command]
pub fn get_chat_usage(app_handle: tauri::AppHandle) -> Value {
    json!({
        "cloud": wanted(&app_handle) && usable(&app_handle),
        "usage": setting(&app_handle, "cloud_usage")
            .and_then(|s| serde_json::from_str::<Value>(&s).ok()),
    })
}

fn snapshot(app: &tauri::AppHandle) -> Value {
    let pass = load(app);
    let at = now();
    let mcp_on = setting(app, "mcp_enabled").as_deref() == Some("1");
    let token = if mcp_on {
        mcp::token(app).unwrap_or_default()
    } else {
        String::new()
    };
    let hint: String = pass
        .as_ref()
        .map(|p| {
            let tail: Vec<char> = p.key.chars().rev().take(4).collect();
            tail.into_iter().rev().collect()
        })
        .unwrap_or_default();
    json!({
        "state": state_of(pass.as_ref(), at),
        "reason": pass.as_ref().and_then(|p| p.blocked.as_deref()).map(explain),
        "days_left": pass.as_ref().map(|p| days_left(p.expires_at, at)).unwrap_or(0),
        "expires_at": pass.as_ref().map(|p| p.expires_at).unwrap_or(0),
        "validated_at": pass.as_ref().map(|p| p.validated_at).unwrap_or(0),
        "key_hint": hint,
        "usage": setting(app, "cloud_usage")
            .and_then(|s| serde_json::from_str::<Value>(&s).ok()),
        "deep": flag(app, "cloud_deep"),
        "recap": flag(app, "cloud_recap"),
        "transcribe": flag(app, "cloud_transcribe"),
        "base_ok": license::has_access(app),
        "configured": !CLOUD_URL.is_empty(),
        "test_mode": test_mode(),
        "cloud": wanted(app),
        "mcp": mcp_on,
        "mcp_url": mcp::url(),
        "mcp_error": mcp::last_error(),
        "desktop_config": if mcp_on { mcp::desktop_config(&token) } else { String::new() },
        "http_config": if mcp_on { mcp::http_config(&token) } else { String::new() },
        "mcp_token": token,
    })
}

#[tauri::command]
pub async fn get_cloud_status(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<Value, String> {
    require_window(&window, OUR_WINDOWS)?;
    let _ = revalidate(&app_handle, false).await;
    Ok(snapshot(&app_handle))
}

#[tauri::command]
pub async fn refresh_cloud_pass(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<Value, String> {
    require_window(&window, OUR_WINDOWS)?;
    revalidate(&app_handle, true).await?;
    Ok(snapshot(&app_handle))
}

#[tauri::command]
pub async fn activate_cloud_pass(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    key: String,
) -> Result<Value, String> {
    require_window(&window, OUR_WINDOWS)?;
    let key = key.trim().to_string();
    if key.len() < 8 || key.len() > 128 || !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err("That does not look like a valid key.".into());
    }
    let old = load(&app_handle);
    let instance_id = license::instance_id();
    let mut body = key_body(&key, &instance_id);
    body["instanceName"] = json!("Nery AI");
    let v = license_call("activate", body).await?;
    let expires_at = match accept(&v, now(), test_mode()) {
        Ok(e) => e,
        Err(message) => {
            let is_current = old.as_ref().is_some_and(|p| p.key == key);
            if v["valid"].as_bool() == Some(true) && !is_current {
                let _ = license_call("deactivate", key_body(&key, &instance_id)).await;
            }
            return Err(message);
        }
    };
    store(
        &app_handle,
        &Pass {
            key: key.clone(),
            instance_id,
            expires_at,
            validated_at: now(),
            blocked: None,
        },
    )?;
    put(&app_handle, "cloud_usage", "")?;
    if let Some(p) = old.filter(|p| p.key != key) {
        let _ = license_call("deactivate", key_body(&p.key, &p.instance_id)).await;
    }
    Ok(snapshot(&app_handle))
}

#[tauri::command]
pub async fn deactivate_cloud_pass(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<Value, String> {
    require_window(&window, OUR_WINDOWS)?;
    if let Some(p) = load(&app_handle) {
        let v = license_call("deactivate", key_body(&p.key, &p.instance_id)).await?;
        let code = v["code"].as_str().unwrap_or("");
        let gone = matches!(
            code,
            "instance_not_found" | "license_not_found" | "license_expired" | "license_disabled"
        );
        if v["valid"].as_bool() != Some(true) && !gone {
            return Err("The pass could not be removed. Try again.".into());
        }
    }
    put(&app_handle, "cloud_pass", "")?;
    put(&app_handle, "cloud_enabled", "0")?;
    put(&app_handle, "cloud_deep", "0")?;
    put(&app_handle, "cloud_recap", "0")?;
    put(&app_handle, "cloud_transcribe", "0")?;
    put(&app_handle, "cloud_usage", "")?;
    Ok(snapshot(&app_handle))
}

#[tauri::command]
pub fn set_cloud_options(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    cloud: bool,
    mcp: bool,
    deep: bool,
    recap: bool,
    transcribe: bool,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let turning_on = (cloud && !wanted(&app_handle))
        || (deep && !flag(&app_handle, "cloud_deep"))
        || (recap && !flag(&app_handle, "cloud_recap"))
        || (transcribe && !flag(&app_handle, "cloud_transcribe"));
    if turning_on && state_of(load(&app_handle).as_ref(), now()) != "active" {
        return Err("Activate a cloud pass first.".into());
    }
    put(&app_handle, "cloud_enabled", if cloud { "1" } else { "0" })?;
    put(&app_handle, "cloud_deep", if deep { "1" } else { "0" })?;
    put(&app_handle, "cloud_recap", if recap { "1" } else { "0" })?;
    put(
        &app_handle,
        "cloud_transcribe",
        if transcribe { "1" } else { "0" },
    )?;
    if mcp {
        mcp::token(&app_handle)?;
    }
    put(&app_handle, "mcp_enabled", if mcp { "1" } else { "0" })?;
    mcp::sync(&app_handle);
    Ok(())
}

#[tauri::command]
pub fn open_cloud_checkout(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    app_handle
        .opener()
        .open_url(CLOUD_CHECKOUT_URL, None::<&str>)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(expires_at: i64, blocked: Option<&str>) -> Pass {
        Pass {
            key: "k".into(),
            instance_id: "i".into(),
            expires_at,
            validated_at: 0,
            blocked: blocked.map(String::from),
        }
    }

    #[test]
    fn states_and_days() {
        assert_eq!(state_of(None, 10), "missing");
        assert_eq!(state_of(Some(&pass(11, None)), 10), "active");
        assert_eq!(state_of(Some(&pass(10, None)), 10), "expired");
        assert_eq!(
            state_of(Some(&pass(99, Some("license_disabled"))), 10),
            "disabled"
        );
        assert_eq!(days_left(86_401, 0), 2);
        assert_eq!(days_left(5, 10), 0);
    }

    #[test]
    fn accepts_only_live_dated_pass() {
        let good = json!({ "valid": true, "productId": CLOUD_PRODUCT_ID, "expiresAt": "2030-01-01T00:00:00.000Z" });
        assert!(accept(&good, 0, false).is_ok());
        let mut test_key = good.clone();
        test_key["testMode"] = json!(true);
        assert!(accept(&test_key, 0, false).is_err());
        assert!(accept(&test_key, 0, true).is_ok());
        let mut forever = good.clone();
        forever["expiresAt"] = Value::Null;
        assert!(accept(&forever, 0, false).is_err());
        let mut other = good.clone();
        other["productId"] = json!("x");
        assert!(accept(&other, 0, false).is_err());
        assert!(accept(&good, i64::MAX, false).is_err());
    }

    #[test]
    fn prompt_fits_and_keeps_question() {
        let p = build_prompt(&"😀".repeat(20_000), "where is the invoice?");
        assert!(p.encode_utf16().count() <= MAX_PROMPT_UNITS);
        assert!(p.ends_with("QUESTION: where is the invoice?"));
    }
}
