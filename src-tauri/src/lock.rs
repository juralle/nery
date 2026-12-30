use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::OsRng;
use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use serde::Serialize;
use tauri::{Emitter, Manager};

use super::{
    AiSearchState, DeepIndexState, OUR_WINDOWS, get_setting, init_db, require_window, search,
    set_setting, vault,
};

static LOCKED: AtomicBool = AtomicBool::new(true);
static PROMPTING: AtomicBool = AtomicBool::new(false);
static UNLOCKED_AT: AtomicU64 = AtomicU64::new(0);
static PIN_GATE: Mutex<()> = Mutex::new(());

const IDLE_CHOICES: [u64; 4] = [0, 1, 5, 15];
const DEFAULT_IDLE_MINUTES: u64 = 5;
const MAX_PIN_FAILS: u64 = 5;
const PIN_COOLDOWN_SECS: u64 = 30;

const OPEN_COMMANDS: &[&str] = &[
    "get_lock_status",
    "unlock_with_windows_hello",
    "unlock_with_pin",
    "lock_now",
    "quit_app",
    "open_main_window",
    "stop_all_capture",
    "float_start_drag",
    "float_set_collapsed",
];

#[derive(Serialize)]
pub struct LockStatus {
    locked: bool,
    enabled: bool,
    method: Option<String>,
    has_pin: bool,
    hello: bool,
    idle_minutes: u64,
    lock_on_hide: bool,
}

pub fn is_locked() -> bool {
    LOCKED.load(Ordering::SeqCst)
}

pub fn blocks(command: &str) -> bool {
    is_locked() && !OPEN_COMMANDS.contains(&command)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn setting(app: &tauri::AppHandle, key: &str) -> Option<String> {
    init_db(app).ok().and_then(|c| get_setting(&c, key))
}

fn number(app: &tauri::AppHandle, key: &str) -> u64 {
    setting(app, key).and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn put(app: &tauri::AppHandle, key: &str, value: &str) -> Result<(), String> {
    let conn = init_db(app).map_err(|e| e.to_string())?;
    set_setting(&conn, key, value)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn enabled(app: &tauri::AppHandle) -> bool {
    setting(app, "lock_enabled").as_deref() == Some("1")
}

fn has_pin(app: &tauri::AppHandle) -> bool {
    setting(app, "lock_pin").is_some_and(|v| !v.is_empty())
}

fn method(app: &tauri::AppHandle) -> String {
    match setting(app, "lock_method").as_deref() {
        Some("pin") => "pin".into(),
        _ => "hello".into(),
    }
}

fn idle_minutes(app: &tauri::AppHandle) -> u64 {
    setting(app, "lock_idle_minutes")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_IDLE_MINUTES)
}

fn lock_on_hide(app: &tauri::AppHandle) -> bool {
    setting(app, "lock_on_hide").as_deref() != Some("0")
}

fn emit(app: &tauri::AppHandle) {
    let _ = app.emit("lock-state", serde_json::json!({ "locked": is_locked() }));
}

pub fn init(app: &tauri::AppHandle) {
    if let Ok(conn) = init_db(app) {
        let on = get_setting(&conn, "lock_enabled").as_deref() == Some("1");
        LOCKED.store(on, Ordering::SeqCst);
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let mut last = SystemTime::now();
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let gap = last.elapsed().map(|d| d.as_secs()).unwrap_or(0);
            last = SystemTime::now();
            if is_locked() {
                continue;
            }
            let limit = idle_minutes(&app) * 60;
            if limit == 0 {
                continue;
            }
            let since_unlock = now().saturating_sub(UNLOCKED_AT.load(Ordering::SeqCst));
            if gap >= limit || os::idle_secs().min(since_unlock) >= limit {
                lock(&app);
            }
        }
    });
}

pub fn lock(app: &tauri::AppHandle) {
    if !enabled(app) || LOCKED.swap(true, Ordering::SeqCst) {
        return;
    }
    search::cancel_ask();
    app.state::<AiSearchState>()
        .current
        .store(0, Ordering::SeqCst);
    app.state::<DeepIndexState>()
        .cancel
        .store(true, Ordering::SeqCst);
    emit(app);
}

fn unlock(app: &tauri::AppHandle) {
    UNLOCKED_AT.store(now(), Ordering::SeqCst);
    let _ = put(app, "lock_fails", "0");
    let _ = put(app, "lock_until", "0");
    LOCKED.store(false, Ordering::SeqCst);
    emit(app);
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn check_pin(app: &tauri::AppHandle, pin: &str) -> Result<(), String> {
    let _gate = PIN_GATE.lock().unwrap_or_else(|e| e.into_inner());
    let until = number(app, "lock_until");
    let time = now();
    if time < until {
        let wait = (until - time).min(PIN_COOLDOWN_SECS);
        return Err(format!("Too many attempts. Try again in {wait} seconds."));
    }
    let damaged = || "The saved PIN cannot be read. Verify with Windows instead.".to_string();
    let stored = setting(app, "lock_pin")
        .filter(|v| !v.is_empty())
        .ok_or("No PIN is set.")?;
    let plain = vault::unprotect_secret(&from_hex(&stored).ok_or_else(damaged)?)?;
    let phc = String::from_utf8(plain).map_err(|_| damaged())?;
    let hash = PasswordHash::new(&phc).map_err(|_| damaged())?;
    if pin.len() <= 12
        && Argon2::default()
            .verify_password(pin.as_bytes(), &hash)
            .is_ok()
    {
        put(app, "lock_fails", "0")?;
        return Ok(());
    }
    let fails = number(app, "lock_fails") + 1;
    put(app, "lock_fails", &fails.to_string())?;
    if fails >= MAX_PIN_FAILS {
        put(app, "lock_until", &(time + PIN_COOLDOWN_SECS).to_string())?;
    }
    Err("Incorrect PIN.".into())
}

async fn verify_pin(app: &tauri::AppHandle, pin: String) -> Result<(), String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || check_pin(&app, &pin))
        .await
        .map_err(|e| e.to_string())?
}

async fn verify_windows(
    window: &tauri::WebviewWindow,
    message: &'static str,
) -> Result<(), String> {
    #[cfg(windows)]
    let handle = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    #[cfg(not(windows))]
    let handle = {
        let _ = window;
        0isize
    };
    if PROMPTING.swap(true, Ordering::SeqCst) {
        return Err("A Windows prompt is already open.".into());
    }
    let result = tauri::async_runtime::spawn_blocking(move || os::verify(handle, message)).await;
    PROMPTING.store(false, Ordering::SeqCst);
    result.map_err(|e| e.to_string())?
}

async fn authorize(
    window: &tauri::WebviewWindow,
    app: &tauri::AppHandle,
    current: Option<String>,
) -> Result<(), String> {
    match current.filter(|p| !p.is_empty()) {
        Some(pin) => verify_pin(app, pin).await,
        None => verify_windows(window, "Verify your identity to change the Nery lock").await,
    }
}

async fn hello_available() -> bool {
    tauri::async_runtime::spawn_blocking(os::hello_available)
        .await
        .unwrap_or(false)
}

#[tauri::command]
pub async fn get_lock_status(app_handle: tauri::AppHandle) -> Result<LockStatus, String> {
    let hello = hello_available().await;
    let on = enabled(&app_handle);
    Ok(LockStatus {
        locked: is_locked(),
        enabled: on,
        method: on.then(|| method(&app_handle)),
        has_pin: has_pin(&app_handle),
        hello,
        idle_minutes: idle_minutes(&app_handle),
        lock_on_hide: lock_on_hide(&app_handle),
    })
}

#[tauri::command]
pub async fn unlock_with_windows_hello(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    verify_windows(&window, "Verify your identity to unlock Nery").await?;
    unlock(&app_handle);
    Ok(())
}

#[tauri::command]
pub async fn unlock_with_pin(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    pin: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    verify_pin(&app_handle, pin).await?;
    unlock(&app_handle);
    Ok(())
}

#[tauri::command]
pub async fn set_local_pin(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    pin: String,
    current: Option<String>,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if !(4..=12).contains(&pin.len()) || !pin.chars().all(|c| c.is_ascii_digit()) {
        return Err("Use a PIN of 4 to 12 digits.".into());
    }
    if has_pin(&app_handle) {
        authorize(&window, &app_handle, current).await?;
    }
    let salt = SaltString::generate(&mut OsRng);
    let phc = Argon2::default()
        .hash_password(pin.as_bytes(), &salt)
        .map_err(|e| e.to_string())?
        .to_string();
    let sealed = vault::protect_secret(phc.as_bytes())?;
    put(&app_handle, "lock_pin", &to_hex(&sealed))?;
    put(&app_handle, "lock_fails", "0")?;
    put(&app_handle, "lock_until", "0")
}

#[tauri::command]
pub async fn clear_local_pin(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    current: Option<String>,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    authorize(&window, &app_handle, current).await?;
    put(&app_handle, "lock_pin", "")?;
    put(&app_handle, "lock_method", "hello")?;
    if !hello_available().await {
        put(&app_handle, "lock_enabled", "0")?;
    }
    Ok(())
}

#[tauri::command]
pub async fn set_lock_settings(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    enabled: bool,
    method: String,
    idle_minutes: u64,
    lock_on_hide: bool,
    current: Option<String>,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if !["hello", "pin"].contains(&method.as_str()) || !IDLE_CHOICES.contains(&idle_minutes) {
        return Err("Invalid lock setting.".into());
    }
    if enabled {
        if method == "pin" && !has_pin(&app_handle) {
            return Err("Set a PIN first.".into());
        }
        if method == "hello" && !hello_available().await {
            return Err("Windows Hello is not set up on this PC. Choose PIN.".into());
        }
    } else if self::enabled(&app_handle) {
        authorize(&window, &app_handle, current).await?;
    }
    put(&app_handle, "lock_method", &method)?;
    put(&app_handle, "lock_idle_minutes", &idle_minutes.to_string())?;
    put(
        &app_handle,
        "lock_on_hide",
        if lock_on_hide { "1" } else { "0" },
    )?;
    put(&app_handle, "lock_enabled", if enabled { "1" } else { "0" })?;
    UNLOCKED_AT.store(now(), Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
pub fn lock_now(window: tauri::WebviewWindow, app_handle: tauri::AppHandle) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    lock(&app_handle);
    Ok(())
}

#[cfg(windows)]
mod os {
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use windows::Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    use windows::core::{HSTRING, factory};
    use windows_future::IAsyncOperation;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::Credentials::{
        CREDUI_INFOW, CREDUIWIN_ENUMERATE_CURRENT_USER, CredUIPromptForWindowsCredentialsW,
        CredUnPackAuthenticationBufferW,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT,
        LogonUserW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    pub fn idle_secs() -> u64 {
        let mut info = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        unsafe {
            if GetLastInputInfo(&mut info) == 0 {
                return 0;
            }
            u64::from(GetTickCount().wrapping_sub(info.dwTime) / 1000)
        }
    }

    pub fn hello_available() -> bool {
        UserConsentVerifier::CheckAvailabilityAsync()
            .and_then(|op| op.get())
            .is_ok_and(|a| a == UserConsentVerifierAvailability::Available)
    }

    fn hello(hwnd: isize, message: &str) -> windows::core::Result<UserConsentVerificationResult> {
        let interop = factory::<UserConsentVerifier, IUserConsentVerifierInterop>()?;
        let op: IAsyncOperation<UserConsentVerificationResult> = unsafe {
            interop.RequestVerificationForWindowAsync(HWND(hwnd as _), &HSTRING::from(message))?
        };
        op.get()
    }

    pub fn verify(hwnd: isize, message: &str) -> Result<(), String> {
        if !hello_available() {
            return password(hwnd, message);
        }
        let result = hello(hwnd, message).map_err(|e| format!("Windows Hello failed: {e}"))?;
        match result {
            UserConsentVerificationResult::Verified => Ok(()),
            UserConsentVerificationResult::Canceled => Err("Verification canceled.".into()),
            UserConsentVerificationResult::RetriesExhausted => {
                Err("Too many attempts. Use your Nery PIN or try again later.".into())
            }
            UserConsentVerificationResult::DeviceBusy => {
                Err("Windows Hello is busy. Try again.".into())
            }
            UserConsentVerificationResult::DeviceNotPresent
            | UserConsentVerificationResult::NotConfiguredForUser
            | UserConsentVerificationResult::DisabledByPolicy => password(hwnd, message),
            _ => Err("Windows could not verify you.".into()),
        }
    }

    unsafe fn token_user(token: HANDLE) -> Option<Vec<u64>> {
        unsafe {
            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
            (ok != 0 && len > 0).then_some(buf)
        }
    }

    unsafe fn is_current_user(token: HANDLE) -> bool {
        unsafe {
            let mut own: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut own) == 0 {
                return false;
            }
            let mine = token_user(own);
            CloseHandle(own);
            match (mine, token_user(token)) {
                (Some(a), Some(b)) => {
                    let a = &*a.as_ptr().cast::<TOKEN_USER>();
                    let b = &*b.as_ptr().cast::<TOKEN_USER>();
                    EqualSid(a.User.Sid, b.User.Sid) != 0
                }
                _ => false,
            }
        }
    }

    fn password(hwnd: isize, message: &str) -> Result<(), String> {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let caption = wide("Nery");
        let text = wide(message);
        unsafe {
            let mut ui: CREDUI_INFOW = zeroed();
            ui.cbSize = size_of::<CREDUI_INFOW>() as u32;
            ui.hwndParent = hwnd as _;
            ui.pszCaptionText = caption.as_ptr();
            ui.pszMessageText = text.as_ptr();

            let mut package = 0u32;
            let mut blob = null_mut();
            let mut blob_len = 0u32;
            let code = CredUIPromptForWindowsCredentialsW(
                &ui,
                0,
                &mut package,
                null(),
                0,
                &mut blob,
                &mut blob_len,
                null_mut(),
                CREDUIWIN_ENUMERATE_CURRENT_USER,
            );
            if code != 0 {
                return Err("Verification canceled.".into());
            }

            let mut user = [0u16; 514];
            let mut domain = [0u16; 338];
            let mut secret = [0u16; 257];
            let (mut user_len, mut domain_len, mut secret_len) = (514u32, 338u32, 257u32);
            let unpacked = CredUnPackAuthenticationBufferW(
                1,
                blob,
                blob_len,
                user.as_mut_ptr(),
                &mut user_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                secret.as_mut_ptr(),
                &mut secret_len,
            );
            std::ptr::write_bytes(blob.cast::<u8>(), 0, blob_len as usize);
            CoTaskMemFree(blob);
            if unpacked == 0 {
                return Err("Windows could not read those credentials.".into());
            }

            let end = user.iter().position(|&c| c == 0).unwrap_or(0);
            let slash = user[..end].iter().position(|&c| c == u16::from(b'\\'));
            let (domain_ptr, user_ptr) = match slash {
                Some(i) => {
                    user[i] = 0;
                    (user.as_ptr(), user.as_ptr().add(i + 1))
                }
                None if domain[0] != 0 => (domain.as_ptr(), user.as_ptr()),
                None => (null(), user.as_ptr()),
            };

            let mut token: HANDLE = null_mut();
            let logged_on = LogonUserW(
                user_ptr,
                domain_ptr,
                secret.as_ptr(),
                LOGON32_LOGON_INTERACTIVE,
                LOGON32_PROVIDER_DEFAULT,
                &mut token,
            );
            secret.fill(0);
            if logged_on == 0 {
                return Err("Incorrect Windows password.".into());
            }
            let same = is_current_user(token);
            CloseHandle(token);
            if same {
                Ok(())
            } else {
                Err("That is a different Windows account.".into())
            }
        }
    }
}

#[cfg(not(windows))]
mod os {
    pub fn idle_secs() -> u64 {
        0
    }

    pub fn hello_available() -> bool {
        false
    }

    pub fn verify(_: isize, _: &str) -> Result<(), String> {
        Err("Windows verification is only available on Windows.".into())
    }
}
