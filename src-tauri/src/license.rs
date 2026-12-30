use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{Emitter, Manager};
use tauri_plugin_opener::OpenerExt;

use super::{OUR_WINDOWS, require_window};

const POCKETSFLOW_PRODUCT_ID: &str = "6b23934d5af995c394f2a824";
const CHECKOUT_URL: &str = "https://nery.pocketsflow.com/6b23934d5af995c394f2a824";
const NET_ERR: &str = "Could not reach the license server. Check your internet connection.";
const BAD_RESP: &str = "The license server sent an unexpected response. Try again in a moment.";
const PRICE_LABEL: &str = "$9";

const TRIAL_SECS: i64 = 7 * 86_400;
const REVALIDATE_SECS: i64 = 86_400;
const WARN_SECS: i64 = 7 * 86_400;
const GRACE_SECS: i64 = 14 * 86_400;
const LAST_SEEN_STEP_SECS: i64 = 300;

const SEAL_SECRET: &str = match option_env!("NERY_SEAL_SECRET") {
    Some(s) => s,
    None => "nery-dev-seal-change-me",
};

type HmacSha256 = Hmac<Sha256>;

#[derive(Serialize, Deserialize, Clone)]
struct LicenseRecord {
    key: String,
    instance_id: String,
    email: String,
    last_validated: i64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Record {
    trial_start: i64,
    last_seen: i64,
    license: Option<LicenseRecord>,
}

pub struct LicenseState {
    rec: Mutex<Record>,
    busy: AtomicBool,
}

impl LicenseState {
    pub fn new(rec: Record) -> Self {
        Self {
            rec: Mutex::new(rec),
            busy: AtomicBool::new(false),
        }
    }
}

#[derive(Serialize, Clone)]
pub struct LicenseStatus {
    state: &'static str,
    unverified: bool,
    trial_ends_at: i64,
    secs_left: i64,
    email: String,
    key_hint: String,
    last_validated: i64,
    grace_days_left: Option<i64>,
    price: &'static str,
    trial_days: i64,
}

#[cfg(windows)]
mod reg {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};

    pub fn read() -> Option<String> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Nery")
            .ok()?
            .get_value::<String, _>("state")
            .ok()
    }

    pub fn write(v: &str) {
        if let Ok((k, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey("Software\\Nery") {
            let _ = k.set_value("state", &v.to_string());
        }
    }
}

#[cfg(not(windows))]
mod reg {
    pub fn read() -> Option<String> {
        None
    }

    pub fn write(_: &str) {}
}

fn configured() -> bool {
    !POCKETSFLOW_PRODUCT_ID.is_empty()
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn effective(rec: &Record) -> i64 {
    now_secs().max(rec.last_seen)
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn machine_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| machine_uid::get().unwrap_or_else(|_| "unknown-machine".to_string()))
}

fn instance_name() -> String {
    let h = to_hex(&Sha256::digest(machine_id().as_bytes()));
    format!("Nery-{}", &h[..8])
}

fn seal_key() -> Vec<u8> {
    Sha256::digest(format!("{SEAL_SECRET}|{}", machine_id()).as_bytes()).to_vec()
}

fn seal(rec: &Record) -> String {
    let body = BASE64.encode(serde_json::to_vec(rec).unwrap_or_default());
    let mut mac = HmacSha256::new_from_slice(&seal_key()).expect("hmac key");
    mac.update(body.as_bytes());
    format!("{body}.{}", to_hex(&mac.finalize().into_bytes()))
}

fn unseal(raw: &str) -> Option<Record> {
    let (body, sig) = raw.trim().rsplit_once('.')?;
    let sig = from_hex(sig)?;
    let mut mac = HmacSha256::new_from_slice(&seal_key()).ok()?;
    mac.update(body.as_bytes());
    mac.verify_slice(&sig).ok()?;
    serde_json::from_slice(&BASE64.decode(body).ok()?).ok()
}

fn store_paths(app: &tauri::AppHandle) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(d) = app.path().app_local_data_dir() {
        v.push(d.join("nery.lic"));
    }
    if let Ok(d) = app.path().app_data_dir() {
        v.push(d.join(".nery-state"));
    }
    v
}

fn read_all(app: &tauri::AppHandle) -> Vec<String> {
    let mut out: Vec<String> = store_paths(app)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    if let Some(r) = reg::read() {
        out.push(r);
    }
    out
}

fn write_all(app: &tauri::AppHandle, rec: &Record) {
    let sealed = seal(rec);
    for p in store_paths(app) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, &sealed);
    }
    reg::write(&sealed);
}

pub fn load(app: &tauri::AppHandle) -> Record {
    let raws = read_all(app);
    let valid: Vec<Record> = raws.iter().filter_map(|r| unseal(r)).collect();
    let now = now_secs();

    let rec = if valid.is_empty() {
        let trial_start = if raws.is_empty() {
            now
        } else {
            now - TRIAL_SECS - 1
        };
        Record {
            trial_start,
            last_seen: now,
            license: None,
        }
    } else {
        Record {
            trial_start: valid.iter().map(|r| r.trial_start).min().unwrap_or(now),
            last_seen: valid.iter().map(|r| r.last_seen).max().unwrap_or(now),
            license: valid
                .iter()
                .filter_map(|r| r.license.clone())
                .max_by_key(|l| l.last_validated),
        }
    };
    write_all(app, &rec);
    rec
}

fn snapshot(app: &tauri::AppHandle) -> Record {
    let st = app.state::<LicenseState>();
    st.rec.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn mutate(app: &tauri::AppHandle, f: impl FnOnce(&mut Record)) {
    let st = app.state::<LicenseState>();
    let snap = {
        let mut g = st.rec.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g);
        g.clone()
    };
    write_all(app, &snap);
}

fn bump_last_seen(app: &tauri::AppHandle) {
    let st = app.state::<LicenseState>();
    let snap = {
        let mut g = st.rec.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_secs();
        if now > g.last_seen + LAST_SEEN_STEP_SECS {
            g.last_seen = now;
            Some(g.clone())
        } else {
            None
        }
    };
    if let Some(r) = snap {
        write_all(app, &r);
    }
}

fn key_hint(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("****{tail}")
}

pub fn status(app: &tauri::AppHandle) -> LicenseStatus {
    bump_last_seen(app);
    let rec = snapshot(app);
    let now = effective(&rec);
    let trial_end = rec.trial_start + TRIAL_SECS;

    let mut s = LicenseStatus {
        state: "expired",
        unverified: false,
        trial_ends_at: trial_end,
        secs_left: 0,
        email: String::new(),
        key_hint: String::new(),
        last_validated: 0,
        grace_days_left: None,
        price: PRICE_LABEL,
        trial_days: TRIAL_SECS / 86_400,
    };

    match &rec.license {
        Some(l) => {
            let age = now - l.last_validated;
            s.email = l.email.clone();
            s.key_hint = key_hint(&l.key);
            s.last_validated = l.last_validated;
            if age <= GRACE_SECS {
                s.state = "licensed";
                if age >= WARN_SECS {
                    s.grace_days_left = Some((GRACE_SECS - age + 86_399) / 86_400);
                }
            } else {
                s.unverified = true;
            }
        }
        None => {
            if now < trial_end {
                s.state = "trial";
                s.secs_left = trial_end - now;
            }
        }
    }
    s
}

pub fn has_access(app: &tauri::AppHandle) -> bool {
    status(app).state != "expired"
}

pub fn require_access(app: &tauri::AppHandle) -> Result<(), String> {
    let s = status(app);
    if s.state != "expired" {
        return Ok(());
    }
    if s.unverified {
        return Err("LICENSE_REQUIRED: Nery could not verify your license for over 14 days. Connect to the internet and open Nery to verify it.".into());
    }
    Err(format!(
        "LICENSE_REQUIRED: Your {}-day free trial has ended. Unlock Nery for {} (one-time) to continue.",
        s.trial_days, s.price
    ))
}

fn product_matches(v: &serde_json::Value) -> bool {
    configured()
        && v["productId"].as_str() == Some(POCKETSFLOW_PRODUCT_ID)
        && (cfg!(debug_assertions) || v["testMode"].as_bool() != Some(true))
}

pub(super) fn instance_id() -> String {
    let h = to_hex(&Sha256::digest(machine_id().as_bytes()));
    format!("nery-{}", &h[..24])
}

async fn license_call(
    action: &str,
    key: &str,
    instance: &str,
    name: Option<&str>,
) -> Result<(u16, serde_json::Value), String> {
    let mut body = serde_json::json!({
        "productId": POCKETSFLOW_PRODUCT_ID,
        "licenseKey": key,
        "instanceId": instance,
    });
    if let Some(n) = name {
        body["instanceName"] = serde_json::Value::String(n.to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("Nery/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let res = client
        .post(format!("https://api.pocketsflow.com/licenses/{action}"))
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|_| NET_ERR.to_string())?;
    let status = res.status().as_u16();
    let v = res
        .json::<serde_json::Value>()
        .await
        .map_err(|_| BAD_RESP.to_string())?;
    if status == 429 || v["code"].as_str() == Some("rate_limited") {
        return Err("Too many license checks. Try again in a minute.".into());
    }
    if status >= 500 {
        return Err(BAD_RESP.into());
    }
    Ok((status, v))
}

async fn revalidate(app: &tauri::AppHandle, force: bool) -> Result<(), String> {
    let st = app.state::<LicenseState>();
    let current = {
        let rec = snapshot(app);
        rec.license.clone().map(|l| (l, effective(&rec)))
    };
    let Some((lic, now)) = current else {
        return Ok(());
    };
    if !force && now - lic.last_validated < REVALIDATE_SECS {
        return Ok(());
    }
    if st.busy.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let res = license_call("validate", &lic.key, &lic.instance_id, None).await;
    st.busy.store(false, Ordering::SeqCst);
    let (_, v) = res?;

    match v["valid"].as_bool() {
        Some(true) if product_matches(&v) => {
            mutate(app, |r| {
                let n = now_secs().max(r.last_seen);
                if let Some(x) = r.license.as_mut() {
                    x.last_validated = n;
                }
            });
            Ok(())
        }
        Some(_) => {
            mutate(app, |r| r.license = None);
            Ok(())
        }
        None => Err(BAD_RESP.into()),
    }
}

fn emit_status(app: &tauri::AppHandle) -> LicenseStatus {
    let s = status(app);
    let _ = app.emit("license-status", &s);
    s
}

pub fn spawn_background(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        loop {
            let _ = revalidate(&app, false).await;
            let s = emit_status(&app);
            if s.state == "expired" {
                super::halt_if_running(&app);
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

#[tauri::command]
pub fn get_license_status(app_handle: tauri::AppHandle) -> LicenseStatus {
    status(&app_handle)
}

#[tauri::command]
pub async fn activate_license(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    key: String,
) -> Result<LicenseStatus, String> {
    require_window(&window, OUR_WINDOWS)?;
    if !configured() {
        return Err("Licensing is not configured in this build.".into());
    }
    let key = key.trim().to_string();
    if key.len() < 8 || key.len() > 128 || key.chars().any(|c| c.is_control()) {
        return Err("That does not look like a valid license key.".into());
    }

    let id = instance_id();
    let name = instance_name();
    let (status, v) = license_call("activate", &key, &id, Some(&name)).await?;

    if v["valid"].as_bool() != Some(true) || !(status == 200 || status == 201) {
        return Err(v["message"]
            .as_str()
            .unwrap_or("Activation failed.")
            .to_string());
    }
    if !product_matches(&v) {
        let _ = license_call("deactivate", &key, &id, None).await;
        return Err("This license key is not valid for Nery.".into());
    }

    let email = v["buyerEmail"].as_str().unwrap_or("").to_string();
    mutate(&app_handle, |r| {
        let n = now_secs().max(r.last_seen);
        r.license = Some(LicenseRecord {
            key: key.clone(),
            instance_id: id.clone(),
            email: email.clone(),
            last_validated: n,
        });
    });
    Ok(emit_status(&app_handle))
}

#[tauri::command]
pub async fn verify_license(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<LicenseStatus, String> {
    require_window(&window, OUR_WINDOWS)?;
    revalidate(&app_handle, true).await?;
    Ok(emit_status(&app_handle))
}

#[tauri::command]
pub async fn deactivate_license(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<LicenseStatus, String> {
    require_window(&window, OUR_WINDOWS)?;
    let Some(lic) = snapshot(&app_handle).license else {
        return Ok(status(&app_handle));
    };
    let (http, v) = license_call("deactivate", &lic.key, &lic.instance_id, None)
        .await
        .map_err(|e| {
            format!("{e} Deactivation needs an internet connection so your key is released.")
        })?;
    let code = v["code"].as_str().unwrap_or("");
    if http == 200 || code == "instance_not_found" || code == "license_not_found" {
        mutate(&app_handle, |r| r.license = None);
        return Ok(emit_status(&app_handle));
    }
    Err(v["message"]
        .as_str()
        .unwrap_or("Deactivation failed.")
        .to_string())
}

#[tauri::command]
pub fn open_checkout(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if !CHECKOUT_URL.starts_with("https://") || CHECKOUT_URL.contains("YOUR-") {
        return Err("Checkout is not configured in this build.".into());
    }
    app_handle
        .opener()
        .open_url(CHECKOUT_URL, None::<&str>)
        .map_err(|e| e.to_string())
}
