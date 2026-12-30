mod audio;
mod chat;
mod clips;
mod cloud;
mod license;
mod llm;
mod lock;
mod mcp;
mod schema;
mod search;
mod summary;
mod textproc;
mod vault;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use tauri::Emitter;
use tauri::Manager;
use tauri::State;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{PhysicalPosition, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use walkdir::WalkDir;

#[derive(Serialize, Deserialize, Clone)]
struct Screenshot {
    id: i32,
    path: String,
    filename: String,
    extracted_text: String,
    created_at: i64,
}

struct AiSearchState {
    current: AtomicU64,
}

struct CaptureState {
    running: AtomicBool,
    generation: AtomicU64,
}

fn selected_monitors(app: &tauri::AppHandle) -> Vec<usize> {
    let v: Vec<usize> = init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "capture_monitors"))
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_default();
    if v.is_empty() { vec![0] } else { v }
}

const TICK_SECS: i64 = 10;
/// A static screen is re-captured at least this often so slow edits are not missed.
const FORCE_CAPTURE_SECS: u64 = 45;
/// Mean per-pixel change (0-255) on a 160x90 greyscale copy that counts as "changed".
const CHANGE_THRESHOLD: f32 = 0.35;

struct LastFrame {
    gray: Vec<u8>,
    wkey: String,
    at: std::time::Instant,
}

fn gray_160x90(img: &image::DynamicImage) -> Vec<u8> {
    img.resize_exact(160, 90, image::imageops::FilterType::Triangle)
        .to_luma8()
        .into_raw()
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 255.0;
    }
    a.iter()
        .zip(b)
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as f32)
        .sum::<f32>()
        / a.len() as f32
}

/// App that was focused most recently (set by `privacy_blocks`, which runs every tick).
#[derive(Clone, Serialize)]
pub struct WinInfo {
    pub app: String,
    pub title: String,
    pub url: String,
    #[serde(skip)]
    pub cx: f64,
    #[serde(skip)]
    pub cy: f64,
}

static ACTIVE: std::sync::Mutex<Option<(std::time::Instant, WinInfo)>> =
    std::sync::Mutex::new(None);

pub fn current_window() -> Option<WinInfo> {
    let g = ACTIVE.lock().ok()?;
    let (t, w) = g.as_ref()?;
    (t.elapsed() < std::time::Duration::from_secs(30)).then(|| w.clone())
}

fn set_active_window(
    app: &tauri::AppHandle,
    win: Option<&active_win_pos_rs::ActiveWindow>,
    private: bool,
) {
    let info = win.map(|w| {
        if private {
            // never keep the name of a window the user asked Nery not to look at
            WinInfo {
                app: "(private)".into(),
                title: String::new(),
                url: String::new(),
                cx: 0.0,
                cy: 0.0,
            }
        } else {
            let title: String = w.title.chars().take(200).collect();
            let title = if llm::redact_enabled(app) {
                textproc::redact(&title)
            } else {
                title
            };
            WinInfo {
                app: textproc::clean_app(&w.app_name),
                title,
                url: String::new(),
                cx: w.position.x + w.position.width / 2.0,
                cy: w.position.y + w.position.height / 2.0,
            }
        }
    });
    if let Ok(mut g) = ACTIVE.lock() {
        *g = info.map(|i| (std::time::Instant::now(), i));
    }
}

fn capture_tick(
    app: &tauri::AppHandle,
    last: &mut HashMap<usize, LastFrame>,
    base_capture_dir: &std::path::Path,
) {
    let Ok(monitors) = xcap::Monitor::all() else {
        return;
    };
    let redact = llm::redact_enabled(app);
    let win = current_window();
    let (app_name, title) = match &win {
        Some(w) if w.app != "(private)" => (w.app.clone(), w.title.clone()),
        _ => (String::new(), String::new()),
    };

    // One row per tick: accurate time-per-app even when the screen did not change.
    if !app_name.is_empty() {
        if let Ok(conn) = init_db(app) {
            let _ = conn.execute(
                "INSERT INTO activity (ts, app, title, url) VALUES (?1, ?2, ?3, '')",
                rusqlite::params![chrono::Local::now().timestamp(), &app_name, &title],
            );
        }
    }

    // The focused window belongs to one monitor; other monitors get no app label.
    let owner: Option<usize> = win.as_ref().and_then(|w| {
        monitors.iter().position(|m| {
            let (x, y) = (m.x() as f64, m.y() as f64);
            let (mw, mh) = (m.width() as f64, m.height() as f64);
            w.cx >= x && w.cx < x + mw && w.cy >= y && w.cy < y + mh
        })
    });

    for idx in selected_monitors(app) {
        let Some(monitor) = monitors.get(idx) else {
            continue;
        };
        let Ok(image) = monitor.capture_image() else {
            continue;
        };

        let thumb = image::DynamicImage::ImageRgb8(
            image::DynamicImage::ImageRgba8(image)
                .resize(1920, 1080, image::imageops::FilterType::Nearest)
                .to_rgb8(),
        );

        // Cheap triage before any OCR: skip blank screens and unchanged frames.
        let gray = gray_160x90(&thumb);
        if textproc::is_blank_frame(&gray) {
            last.remove(&idx);
            continue;
        }
        let tag = owner.map(|o| o == idx).unwrap_or(true);
        let (cur_app, cur_title) = if tag {
            (app_name.as_str(), title.as_str())
        } else {
            ("", "")
        };
        let wkey = format!("{cur_app}|{cur_title}");
        if let Some(l) = last.get(&idx) {
            if l.wkey == wkey
                && l.at.elapsed() < std::time::Duration::from_secs(FORCE_CAPTURE_SECS)
                && mean_abs_diff(&l.gray, &gray) <= CHANGE_THRESHOLD
            {
                continue;
            }
        }
        last.insert(
            idx,
            LastFrame {
                gray,
                wkey,
                at: std::time::Instant::now(),
            },
        );

        let now = chrono::Local::now();
        let day_dir = base_capture_dir.join(now.format("%Y-%m-%d").to_string());
        let _ = std::fs::create_dir_all(&day_dir);
        let filename = format!("monitor_{idx}_{}.jpg", now.format("%H-%M-%S"));
        let file_path = day_dir.join(&filename);
        let mut jpeg = Vec::new();
        if thumb
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .is_err()
            || vault::write_file(&file_path, &jpeg).is_err()
        {
            continue;
        }

        // OCR first. Only frames with no/garbled text become candidates for the vision model.
        let path_str = file_path.to_string_lossy().to_string();
        let mut ocr_text = extract_text_ocr(&jpeg).unwrap_or_default();
        if redact {
            ocr_text = textproc::redact(&ocr_text);
        }
        let (kind, quality, stored) = match textproc::ocr_quality(&ocr_text) {
            textproc::Quality::Good => ("text", "good", ocr_text),
            textproc::Quality::Poor => ("text", "poor", ocr_text),
            textproc::Quality::None => ("empty", "none", String::new()),
        };
        let url = textproc::url_hint_from_text(cur_app, &stored).unwrap_or_default();

        let Ok(conn) = init_db(app) else { continue };
        let _ = conn.execute(
            "INSERT OR IGNORE INTO screenshots
                (path, filename, ocr_text, kind, created_at, app_name, window_title, url, quality)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                &path_str,
                &filename,
                &stored,
                kind,
                now.timestamp(),
                cur_app,
                cur_title,
                &url,
                quality
            ],
        );
    }
}

fn start_screen_capture(app_handle: tauri::AppHandle) {
    let my_gen = {
        let st = app_handle.state::<CaptureState>();
        if st.running.swap(true, Ordering::SeqCst) {
            return;
        }
        st.generation.fetch_add(1, Ordering::SeqCst) + 1
    };
    let app = app_handle.clone();

    tauri::async_runtime::spawn(async move {
        let base_capture_dir = captures_dir(&app);
        let mut last_hashes: HashMap<usize, LastFrame> = HashMap::new();
        println!("Screen capture started.");

        loop {
            let alive = {
                let st = app.state::<CaptureState>();
                st.running.load(Ordering::SeqCst) && st.generation.load(Ordering::SeqCst) == my_gen
            };
            if !alive {
                println!("Screen capture stopped.");
                break;
            }

            if !license::has_access(&app) {
                app.state::<CaptureState>()
                    .running
                    .store(false, Ordering::SeqCst);
                broadcast_state(&app);
                break;
            }

            if !privacy_blocks(&app) {
                let (a, d) = (app.clone(), base_capture_dir.clone());
                let mut hashes = std::mem::take(&mut last_hashes);
                last_hashes = tauri::async_runtime::spawn_blocking(move || {
                    capture_tick(&a, &mut hashes, &d);
                    hashes
                })
                .await
                .unwrap_or_default();
            }

            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
    });
}

fn set_screen_capture(app: &tauri::AppHandle, start: bool) {
    if start {
        start_screen_capture(app.clone());
    } else {
        app.state::<CaptureState>()
            .running
            .store(false, Ordering::SeqCst);
    }
    broadcast_state(app);
}

/// Folder holding the bundled tesseract.exe (+ DLLs + tessdata), found once at startup.
static TESSERACT_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn find_tesseract_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(d) = app
        .path()
        .resolve("binaries/tesseract", tauri::path::BaseDirectory::Resource)
    {
        candidates.push(d); // installed app
    }
    candidates.push(PathBuf::from("binaries/tesseract")); // cargo tauri dev (cwd = src-tauri)
    candidates.push(PathBuf::from("src-tauri/binaries/tesseract"));
    candidates
        .into_iter()
        .find(|d| d.join("tesseract.exe").exists())
}

/// Runs Tesseract directly (bundled copy first, system PATH as a fallback) so we can
/// hide the console window that would otherwise flash on every capture.
fn extract_text_ocr(image: &[u8]) -> Result<String, String> {
    let mut cmd = match TESSERACT_DIR.get() {
        Some(dir) => {
            let mut c = std::process::Command::new(dir.join("tesseract.exe"));
            c.arg("stdin")
                .arg("stdout")
                .args(["-l", "eng"])
                .arg("--tessdata-dir")
                .arg(dir.join("tessdata"));
            c
        }
        None => {
            let mut c = std::process::Command::new("tesseract");
            c.arg("stdin").arg("stdout").args(["-l", "eng"]);
            c
        }
    };
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    // the image goes through a pipe, so no decrypted copy is written to disk
    use std::io::Write;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ocr: could not run tesseract: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("ocr: no input pipe")?;
    let bytes = image.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let out = child
        .wait_with_output()
        .map_err(|e| format!("ocr: could not run tesseract: {e}"))?;
    let _ = writer.join();
    if !out.status.success() {
        return Err(format!(
            "ocr: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[tauri::command]
fn toggle_capture(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    start: bool,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if start {
        license::require_access(&app_handle)?;
    }
    set_screen_capture(&app_handle, start);
    Ok(())
}

#[tauri::command]
fn is_capturing(state: State<'_, CaptureState>) -> bool {
    state.running.load(Ordering::SeqCst)
}

#[tauri::command]
async fn deep_index_empty(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    state: State<'_, DeepIndexState>,
) -> Result<usize, String> {
    require_window(&window, OUR_WINDOWS)?;
    license::require_access(&app_handle)?;
    state.cancel.store(false, Ordering::SeqCst);
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;

    let empty_rows: Vec<(i32, String)> = {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, path FROM screenshots WHERE {}",
                schema::VISION_CANDIDATE
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };

    let total = empty_rows.len();
    println!("Deep index: {} images to process", total);
    let mut done = 0;

    for (id, path) in empty_rows {
        if state.cancel.load(Ordering::SeqCst) {
            println!("Cancelled before starting image.");
            break;
        }

        println!("  analyzing {}", path);

        let ai_future = describe_for_index(&app_handle, &path);

        tokio::select! {
            result = ai_future => {
                match result {
                    Ok(desc) => {
                        let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
                        store_description(&conn, id, &desc);
                        done += 1;
                        let _ = app_handle.emit(
                            "deep-progress",
                            serde_json::json!({ "done": done, "total": total }),
                        );
                    }
                    Err(e) => eprintln!("  failed: {e}"),
                }
            }
            _ = async {
                loop {
                    if state.cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            } => {
                println!("Cancelled during AI processing.");
                break;
            }
        }

        if state.cancel.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }

    Ok(done)
}

#[tauri::command]
fn cancel_deep_index(state: State<'_, DeepIndexState>) {
    state.cancel.store(true, Ordering::SeqCst);
}

static DB_READY: AtomicBool = AtomicBool::new(false);
static DB_MIGRATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Opens the encrypted database. The schema is migrated once per launch; later calls only
/// tune the connection.
fn init_db(app_handle: &tauri::AppHandle) -> rusqlite::Result<rusqlite::Connection> {
    let app_dir = app_handle.path().app_local_data_dir().unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    let db = app_dir.join("nery.db");
    let fail = |e: String| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(e),
        )
    };
    if !DB_READY.load(Ordering::SeqCst) {
        let _g = DB_MIGRATE.lock().unwrap_or_else(|e| e.into_inner());
        if !DB_READY.load(Ordering::SeqCst) {
            vault::prepare(&app_dir, &db).map_err(fail)?;
            let conn = vault::open_db(&db).map_err(fail)?;
            schema::migrate(&conn)?;
            DB_READY.store(true, Ordering::SeqCst);
            return Ok(conn);
        }
    }
    let conn = vault::open_db(&db).map_err(fail)?;
    schema::tune(&conn);
    Ok(conn)
}

/// Converts screenshots and clips saved by older versions. Runs in the background.
fn encrypt_old_captures(app: &tauri::AppHandle) {
    let (mut done, mut failed) = (0usize, 0usize);
    for e in WalkDir::new(captures_dir(app))
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !e.file_type().is_file() {
            continue;
        }
        let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("");
        if !matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "wav"
        ) {
            continue;
        }
        match vault::encrypt_in_place(e.path()) {
            Ok(true) => done += 1,
            Ok(false) => {}
            Err(_) => failed += 1,
        }
    }
    if done + failed > 0 {
        println!("Encrypted {done} older captures, {failed} left for the next launch.");
    }
}

/// Serves screenshots and clips to Nery's own windows, decrypting them in memory.
/// Only files the database lists can be requested.
fn serve_media(
    app: &tauri::AppHandle,
    request: &tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{Response, StatusCode, header};

    let empty = |code: StatusCode| {
        let mut r = Response::new(Vec::new());
        *r.status_mut() = code;
        r
    };
    let raw = request.uri().path().trim_start_matches('/');
    let Ok(path) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
        return empty(StatusCode::BAD_REQUEST);
    };
    if lock::is_locked() {
        return empty(StatusCode::FORBIDDEN);
    }
    let listed = init_db(app)
        .and_then(|c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM screenshots WHERE path = ?1)
                     OR EXISTS(SELECT 1 FROM transcripts WHERE audio_path = ?1)",
                [path.as_ref()],
                |r| r.get::<_, bool>(0),
            )
        })
        .unwrap_or(false);
    if !listed {
        return empty(StatusCode::NOT_FOUND);
    }
    let Ok(data) = vault::read_file(path.as_ref()) else {
        return empty(StatusCode::NOT_FOUND);
    };
    let mime = match path
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    };
    let total = data.len();
    // the audio player asks for byte ranges when you jump around in a clip
    let range = request
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'))
        .and_then(|(a, b)| {
            let start: usize = a.parse().ok()?;
            let end: usize = b.parse().unwrap_or(total.saturating_sub(1));
            let end = end.min(total.checked_sub(1)?);
            (start <= end).then_some((start, end))
        });
    // never let the web view keep a decrypted copy in its disk cache
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::ACCEPT_RANGES, "bytes");
    let built = match range {
        Some((a, b)) => builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{total}"))
            .body(data[a..=b].to_vec()),
        None => builder.body(data),
    };
    built.unwrap_or_else(|_| empty(StatusCode::INTERNAL_SERVER_ERROR))
}

/// Port of the bundled Ollama. Picked at random on every launch so no other
/// program (or website) can rely on a well-known port.
static OLLAMA_PORT: AtomicU16 = AtomicU16::new(11435);

fn ollama_url(path: &str) -> String {
    format!(
        "http://127.0.0.1:{}{}",
        OLLAMA_PORT.load(Ordering::SeqCst),
        path
    )
}

fn pick_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(11435)
}

/// The webview never talks to Ollama directly (so no CORS / OLLAMA_ORIGINS needed).
#[tauri::command]
async fn list_models() -> Result<Vec<String>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = client
        .get(ollama_url("/api/tags"))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default())
}

fn spawn_ollama(app: &tauri::AppHandle) -> Option<std::process::Child> {
    let app_data_dir = app.path().app_local_data_dir().ok()?;
    let models_path = app_data_dir.join("models");
    let _ = std::fs::create_dir_all(&models_path);

    let binaries_dir = app
        .path()
        .resolve("binaries", tauri::path::BaseDirectory::Resource)
        .unwrap_or_else(|_| PathBuf::from("src-tauri/binaries"));

    let ollama_exe = binaries_dir.join("ollama-x86_64-pc-windows-msvc.exe");
    let ollama_lib_dir = binaries_dir.join("lib").join("ollama");

    if !ollama_exe.exists() {
        eprintln!("Ollama not found at {:?}", ollama_exe);
        return None;
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        let mut paths = std::env::var_os("PATH").unwrap_or_default();
        paths.push(";");
        paths.push(&binaries_dir);
        paths.push(";");
        paths.push(&ollama_lib_dir);

        let mut command = std::process::Command::new(&ollama_exe);
        command
            .current_dir(&binaries_dir)
            .arg("serve")
            .env("PATH", paths)
            .env(
                "OLLAMA_HOST",
                format!("127.0.0.1:{}", OLLAMA_PORT.load(Ordering::SeqCst)),
            )
            .env("OLLAMA_MODELS", &models_path)
            .env("OLLAMA_LLM_LIBRARY", "cpu")
            .creation_flags(0x08000000);

        match command.spawn() {
            Ok(child) => {
                println!("Ollama spawned successfully (pid {})", child.id());
                Some(child)
            }
            Err(e) => {
                eprintln!("Failed to spawn Ollama: {e}");
                None
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

async fn ensure_model_downloaded(app: &tauri::AppHandle, model: &str) -> Result<(), String> {
    use std::time::{Duration, Instant};

    let client = reqwest::Client::new();

    for attempt in 1..=10 {
        match client.get(ollama_url("/api/tags")).send().await {
            Ok(_) => break,
            Err(_) if attempt < 10 => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(format!("Ollama never came up: {e}")),
        }
    }

    let tags: serde_json::Value = client
        .get(ollama_url("/api/tags"))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let have = tags["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .any(|m| m["name"].as_str().unwrap_or("").starts_with(model))
        })
        .unwrap_or(false);

    if have {
        println!("Model {model} already present.");
        return Ok(());
    }

    println!("Pulling {model} (this can take several minutes)...");
    let mut res = client
        .post(ollama_url("/api/pull"))
        .json(&serde_json::json!({ "name": model, "stream": true }))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(format!("Pull failed ({status}): {body}"));
    }

    let mut buf: Vec<u8> = Vec::new();
    let mut layers: HashMap<String, (u64, u64)> = HashMap::new();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        buf.extend_from_slice(&chunk);

        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };

            if let Some(err) = v["error"].as_str() {
                return Err(format!("Pull failed: {err}"));
            }

            let status = v["status"].as_str().unwrap_or("").to_string();

            if let (Some(digest), Some(total)) = (v["digest"].as_str(), v["total"].as_u64()) {
                let completed = v["completed"].as_u64().unwrap_or(0);
                layers.insert(digest.to_string(), (completed, total));
            }

            if last_emit.elapsed() >= Duration::from_millis(150) || status == "success" {
                last_emit = Instant::now();
                let (completed, total) = layers
                    .values()
                    .fold((0u64, 0u64), |a, l| (a.0 + l.0, a.1 + l.1));
                let _ = app.emit(
                    "model-progress",
                    serde_json::json!({
                        "status": status,
                        "completed": completed,
                        "total": total,
                        "model": model
                    }),
                );
            }
        }
    }

    println!("Model {model} pulled successfully.");
    Ok(())
}

async fn ensure_models(app: &tauri::AppHandle) -> Result<(), String> {
    for m in [EMBED_MODEL, VISION_MODEL] {
        ensure_model_downloaded(app, m).await?;
    }
    let _ = app.emit("model-ready", serde_json::json!({}));
    Ok(())
}

#[tauri::command]
fn cancel_ai_search(state: State<'_, AiSearchState>) {
    state.current.store(0, Ordering::SeqCst);
}

const VISION_MODEL: &str = "qwen3.5:2b";
const EMBED_MODEL: &str = "nomic-embed-text";

async fn embed_text(
    client: &reqwest::Client,
    prefix: &str,
    text: &str,
) -> Result<Vec<f32>, String> {
    let prompt = format!("{prefix}{}", text.chars().take(4000).collect::<String>());
    let res = client
        .post(ollama_url("/api/embeddings"))
        .json(&serde_json::json!({ "model": EMBED_MODEL, "prompt": prompt, "keep_alive": "30m" }))
        .send()
        .await
        .map_err(|e| format!("embed request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(format!("embed {status}: {body}"));
    }
    let json: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    let mut v: Vec<f32> = json["embedding"]
        .as_array()
        .ok_or("no embedding in response")?
        .iter()
        .filter_map(|x| x.as_f64())
        .map(|x| x as f32)
        .collect();
    if v.is_empty() {
        return Err("empty embedding".into());
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    Ok(v)
}

/// Embeds a few not-yet-embedded items of every kind (screens, speech, summaries, meetings).
async fn embed_pending(app: &tauri::AppHandle, client: &reqwest::Client) -> usize {
    let rows: Vec<(i64, i64, String)> = {
        let Ok(conn) = init_db(app) else { return 0 };
        let Ok(mut stmt) = conn.prepare(
            "SELECT * FROM (SELECT 0, s.id,
                    trim(s.app_name || ' ' || s.window_title || ' ' || s.ocr_text || ' ' || s.ai_description)
                 FROM screenshots s LEFT JOIN vec v ON v.kind = 0 AND v.ref_id = s.id
                 WHERE v.id IS NULL AND s.kind IN ('text', 'description') LIMIT 12)
             UNION ALL
             SELECT * FROM (SELECT 1, t.id, t.text
                 FROM transcripts t LEFT JOIN vec v ON v.kind = 1 AND v.ref_id = t.id
                 WHERE v.id IS NULL AND t.status = 'done' LIMIT 12)
             UNION ALL
             SELECT * FROM (SELECT 2, m.id, m.text
                 FROM summaries m LEFT JOIN vec v ON v.kind = 2 AND v.ref_id = m.id
                 WHERE v.id IS NULL LIMIT 4)
             UNION ALL
             SELECT * FROM (SELECT 3, e.id, e.title || ' ' || e.summary
                 FROM sessions e LEFT JOIN vec v ON v.kind = 3 AND v.ref_id = e.id
                 WHERE v.id IS NULL AND e.summary <> '' LIMIT 4)",
        ) else {
            return 0;
        };
        let Ok(it) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        }) else {
            return 0;
        };
        let v: Vec<(i64, i64, String)> = it.flatten().collect();
        v
    };

    let mut handled = 0;
    for (kind, id, text) in rows {
        let blob: Vec<u8> = if text.trim().is_empty() {
            Vec::new()
        } else {
            match embed_text(client, "search_document: ", &text).await {
                Ok(v) => v.iter().flat_map(|f| f.to_le_bytes()).collect(),
                Err(_) => return handled,
            }
        };
        if let Ok(conn) = init_db(app) {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO vec (kind, ref_id, vector) VALUES (?1, ?2, ?3)",
                rusqlite::params![kind, id, blob],
            );
            handled += 1;
        }
    }
    handled
}

fn jpeg_for_model(image_path: &str) -> Result<String, String> {
    let img = image::load_from_memory(&vault::read_file(image_path)?).map_err(|e| e.to_string())?;
    let resized = image::DynamicImage::ImageRgb8(
        img.resize(1024, 1024, image::imageops::FilterType::Lanczos3)
            .to_rgb8(),
    );
    let mut buffer = Vec::new();
    resized
        .write_to(
            &mut std::io::Cursor::new(&mut buffer),
            image::ImageFormat::Jpeg,
        )
        .map_err(|e| e.to_string())?;
    Ok(BASE64.encode(&buffer))
}

async fn describe_for_index(app: &tauri::AppHandle, path: &str) -> Result<String, String> {
    if cloud::deep_wanted(app) {
        match cloud::describe(app, &jpeg_for_model(path)?).await {
            Ok(text) => return Ok(text),
            Err(e) => eprintln!("cloud deep index unavailable, using local AI: {e}"),
        }
    }
    analyze_image(path).await
}

async fn analyze_image(image_path: &str) -> Result<String, String> {
    let b64 = jpeg_for_model(image_path)?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;

    let res = client
        .post(ollama_url("/api/generate"))
        .json(&serde_json::json!({
            "model": VISION_MODEL,
            "prompt": "Describe this image in detail. What text is visible? What is the context? Focus on anything related to software, coding, or errors.",
            "images": [b64],
            "stream": false,
            "think": false,
            "options": { "num_predict": 200, "temperature": 0.1 }
        }))
        .send()
        .await
        .map_err(|e| format!("request: {e}"))?;

    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(format!("ollama {status}: {body}"));
    }

    let json: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(json["response"].as_str().unwrap_or("").to_string())
}

#[tauri::command]
async fn scan_folder(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    folder_path: String,
) -> Result<Vec<Screenshot>, String> {
    require_window(&window, OUR_WINDOWS)?;
    license::require_access(&app_handle)?;
    let root = PathBuf::from(&folder_path);

    if !root.exists() {
        return Err(format!("Folder not found: {folder_path}"));
    }

    if let Err(e) = app_handle
        .asset_protocol_scope()
        .allow_directory(&folder_path, true)
    {
        eprintln!("Failed to allow directory for assets: {}", e);
    }

    let image_paths: Vec<PathBuf> = WalkDir::new(&root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            matches!(
                e.path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_lowercase()),
                Some(ext) if ext == "png" || ext == "jpg" || ext == "jpeg"
            )
        })
        .map(|e| e.path().to_path_buf())
        .collect();

    println!("Found {} images in {}", image_paths.len(), folder_path);

    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;

    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT)",
        [],
    );
    let _ = conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('last_folder', ?1)",
        [&folder_path],
    );

    let mut existing = std::collections::HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT path FROM screenshots")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for r in rows.flatten() {
            existing.insert(r);
        }
    }

    let mut results = Vec::new();
    let total = image_paths.len();

    for (i, p) in image_paths.into_iter().enumerate() {
        let path_str = p.to_string_lossy().to_string();
        let filename = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        if existing.contains(&path_str) {
            let mut stmt = conn
                .prepare(
                    "SELECT id, path, filename,
                        CASE WHEN ocr_text != '' THEN ocr_text
                             ELSE ai_description END as extracted_text,
                        created_at
                     FROM screenshots WHERE path = ?1",
                )
                .map_err(|e| e.to_string())?;
            let row = stmt
                .query_row([&path_str], |r| {
                    Ok(Screenshot {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        filename: r.get(2)?,
                        extracted_text: r.get(3)?,
                        created_at: r.get(4)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            results.push(row);
            continue;
        }

        println!("OCR [{}/{}] {}", i + 1, total, filename);
        app_handle
            .emit(
                "scan-progress",
                serde_json::json!({
                    "current": i + 1,
                    "total": total,
                    "filename": filename,
                }),
            )
            .ok();

        let ocr_text = match vault::read_file(&p).and_then(|b| extract_text_ocr(&b)) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("  OCR failed {filename}: {e}");
                String::new()
            }
        };

        let ocr_text = if llm::redact_enabled(&app_handle) {
            textproc::redact(&ocr_text)
        } else {
            ocr_text
        };
        let (kind, quality, stored) = match textproc::ocr_quality(&ocr_text) {
            textproc::Quality::Good => ("text", "good", ocr_text.clone()),
            textproc::Quality::Poor => ("text", "poor", ocr_text.clone()),
            textproc::Quality::None => ("empty", "none", String::new()),
        };

        let created_at = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .and_then(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
            })
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if let Err(e) = conn.execute(
            "INSERT OR IGNORE INTO screenshots (path, filename, ocr_text, kind, created_at, quality)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![&path_str, &filename, &stored, kind, created_at, quality],
        ) {
            eprintln!("  DB insert failed {filename}: {e}");
            continue;
        }

        let id: i32 = conn
            .query_row(
                "SELECT id FROM screenshots WHERE path = ?1",
                [&path_str],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;

        results.push(Screenshot {
            id,
            path: path_str,
            filename,
            extracted_text: stored,
            created_at,
        });
    }

    app_handle.emit("scan-finished", serde_json::json!({})).ok();
    Ok(results)
}

#[tauri::command]
fn search_screenshots(
    app_handle: tauri::AppHandle,
    query: String,
) -> Result<Vec<Screenshot>, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let pattern = format!("%{}%", query);
    let mut stmt = conn
        .prepare(
            "SELECT id, path, filename,
                CASE WHEN ocr_text != '' THEN ocr_text
                     ELSE ai_description END as extracted_text,
                created_at
         FROM screenshots
         WHERE ocr_text LIKE ?1 OR ai_description LIKE ?1 OR filename LIKE ?1
         ORDER BY created_at DESC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map([&pattern], |row| {
            Ok(Screenshot {
                id: row.get(0)?,
                path: row.get(1)?,
                filename: row.get(2)?,
                extracted_text: row.get(3)?,
                created_at: row.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;

    Ok(rows.flatten().collect())
}

const AI_MAX_IMAGES: usize = 200;
const AI_BATCH: usize = 10;
const AI_ENOUGH: usize = 10;

#[tauri::command]
async fn lazy_ai_search(
    app_handle: tauri::AppHandle,
    state: State<'_, AiSearchState>,
    query: String,
    existing_ids: Vec<i32>,
    search_id: u64,
) -> Result<usize, String> {
    license::require_access(&app_handle)?;
    state.current.store(search_id, Ordering::SeqCst);
    let is_current = || state.current.load(Ordering::SeqCst) == search_id;

    let empty_rows: Vec<(i32, String, String, i64)> = {
        let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, path, filename, created_at
                 FROM screenshots WHERE {}
                 ORDER BY created_at DESC LIMIT {}",
                schema::VISION_CANDIDATE,
                AI_MAX_IMAGES
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| e.to_string())?;
        let v: Vec<_> = rows.flatten().collect();
        v
    };

    let words: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let total = empty_rows.len();
    let mut found = 0;
    let mut done = 0;

    'outer: for batch in empty_rows.chunks(AI_BATCH) {
        for (id, path, filename, created_at) in batch {
            if !is_current() {
                break 'outer;
            }
            done += 1;
            if existing_ids.contains(id) {
                continue;
            }
            let _ = app_handle.emit(
                "ai-search-progress",
                serde_json::json!({ "searchId": search_id, "done": done, "total": total }),
            );

            let result = tokio::select! {
                r = ask_ai_about_image(path) => r,
                _ = async {
                    while is_current() {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                } => break 'outer,
            };

            match result {
                Ok(description) => {
                    {
                        let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
                        store_description(&conn, *id, &description);
                    }

                    let d = description.to_lowercase();
                    if !words.is_empty()
                        && words.iter().all(|w| d.contains(w.as_str()))
                        && is_current()
                    {
                        found += 1;
                        let _ = app_handle.emit(
                            "ai-search-match",
                            serde_json::json!({
                                "searchId": search_id,
                                "shot": Screenshot {
                                    id: *id,
                                    path: path.clone(),
                                    filename: filename.clone(),
                                    extracted_text: description,
                                    created_at: *created_at,
                                }
                            }),
                        );
                    }
                }
                Err(e) => eprintln!("  AI failed: {e}"),
            }
        }
        if found >= AI_ENOUGH {
            break;
        }
    }

    Ok(found)
}

async fn ask_ai_about_image(image_path: &str) -> Result<String, String> {
    let img = image::load_from_memory(&vault::read_file(image_path)?).map_err(|e| e.to_string())?;
    let resized = image::DynamicImage::ImageRgb8(
        img.resize(1024, 1024, image::imageops::FilterType::Lanczos3)
            .to_rgb8(),
    );

    let mut buffer = Vec::new();
    resized
        .write_to(
            &mut std::io::Cursor::new(&mut buffer),
            image::ImageFormat::Jpeg,
        )
        .map_err(|e| e.to_string())?;

    let b64 = BASE64.encode(&buffer);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;

    let res = client
        .post(ollama_url("/api/generate"))
        .json(&serde_json::json!({
            "model": VISION_MODEL,
            "prompt": "Describe the contents of this image in 1-2 sentences. Focus on objects, people, animals, and visual details. Do not use any formatting.",
            "images": [b64],
            "stream": false,
            "think": false,
            "options": { "num_predict": 50, "temperature": 0.1 }
        }))
        .send()
        .await
        .map_err(|e| format!("request: {e}"))?;

    let json: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(json["response"].as_str().unwrap_or("").to_string())
}

#[tauri::command]
fn count_empty(app_handle: tauri::AppHandle) -> Result<i64, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM screenshots WHERE {}",
            schema::VISION_CANDIDATE
        ),
        [],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

fn get_setting(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .ok()
}

fn set_setting(conn: &rusqlite::Connection, key: &str, value: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        [key, value],
    )
}

fn captures_dir(app: &tauri::AppHandle) -> PathBuf {
    app.path().app_local_data_dir().unwrap().join("captures")
}

fn purge_older_than(app: &tauri::AppHandle, days: i64) -> Result<usize, String> {
    if days <= 0 {
        return Ok(0);
    }
    let conn = init_db(app).map_err(|e| e.to_string())?;
    let prefix = captures_dir(app).to_string_lossy().to_string();
    let cutoff = chrono::Local::now().timestamp() - days * 86_400;

    let rows: Vec<(i32, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, path FROM screenshots
                 WHERE instr(path, ?1) = 1 AND created_at > 0 AND created_at < ?2",
            )
            .map_err(|e| e.to_string())?;
        let it = stmt
            .query_map(rusqlite::params![&prefix, cutoff], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(|e| e.to_string())?;
        it.flatten().collect()
    };

    for (id, path) in &rows {
        let p = PathBuf::from(path);
        let _ = std::fs::remove_file(&p);
        if let Some(dir) = p.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        let _ = conn.execute("DELETE FROM screenshots WHERE id = ?1", [id]);
        let _ = conn.execute("DELETE FROM vec WHERE kind = 0 AND ref_id = ?1", [id]);
    }

    let clips: Vec<String> = conn
        .prepare(
            "SELECT audio_path FROM transcripts
             WHERE created_at > 0 AND created_at < ?1 AND audio_path != ''",
        )
        .and_then(|mut stmt| {
            let v: Vec<String> = stmt
                .query_map([cutoff], |r| r.get::<_, String>(0))?
                .flatten()
                .collect();
            Ok(v)
        })
        .unwrap_or_default();
    for c in &clips {
        let p = PathBuf::from(c);
        let _ = std::fs::remove_file(&p);
        if let Some(dir) = p.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
    let _ = conn.execute(
        "DELETE FROM transcripts WHERE created_at > 0 AND created_at < ?1",
        [cutoff],
    );
    // summaries, meetings and activity are derived from what was just deleted
    let _ = conn.execute("DELETE FROM summaries WHERE end_ts < ?1", [cutoff]);
    let _ = conn.execute("DELETE FROM sessions WHERE end_ts < ?1", [cutoff]);
    let _ = conn.execute("DELETE FROM activity WHERE ts < ?1", [cutoff]);
    let _ = conn.execute("DELETE FROM chat_messages WHERE created_at < ?1", [cutoff]);
    let _ = conn.execute("DELETE FROM chats WHERE updated_at < ?1", [cutoff]);
    let _ = conn.execute(
        "DELETE FROM vec WHERE
            (kind = 1 AND ref_id NOT IN (SELECT id FROM transcripts)) OR
            (kind = 2 AND ref_id NOT IN (SELECT id FROM summaries)) OR
            (kind = 3 AND ref_id NOT IN (SELECT id FROM sessions))",
        [],
    );
    Ok(rows.len())
}

fn run_retention(app: &tauri::AppHandle) {
    let days = init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "retention_days"))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(30);

    if days <= 0 {
        return;
    }
    match purge_older_than(app, days) {
        Ok(n) if n > 0 => println!("Retention: removed {n} captures older than {days} days"),
        Ok(_) => {}
        Err(e) => eprintln!("Retention failed: {e}"),
    }
}

#[derive(Serialize)]
struct StorageStats {
    total_images: i64,
    total_bytes: u64,
    oldest: Option<i64>,
    newest: Option<i64>,
}

/// Saves a vision-model description next to the OCR text and queues the row for re-embedding.
fn store_description(conn: &rusqlite::Connection, id: i32, desc: &str) {
    let desc = textproc::redact(desc.trim());
    let _ = conn.execute(
        "UPDATE screenshots SET ai_description = ?1, quality = 'vision',
                kind = CASE WHEN kind = 'text' THEN 'text' ELSE 'description' END
         WHERE id = ?2",
        rusqlite::params![&desc, id],
    );
    let _ = conn.execute("DELETE FROM vec WHERE kind = 0 AND ref_id = ?1", [id]);
}

/// Background vision pass over recent frames OCR could not read. Opt-in (auto_describe),
/// one image at a time, and only while the user is not searching or asking.
fn spawn_vision_worker(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let on = init_db(&app)
                .ok()
                .and_then(|c| get_setting(&c, "auto_describe"))
                .as_deref()
                == Some("1");
            if !on || !license::has_access(&app) || !llm::background_allowed() {
                continue;
            }
            let _gate = llm::BG_GATE.lock().await;
            let cutoff = chrono::Local::now().timestamp() - 86_400;
            let next: Option<(i32, String)> = init_db(&app).ok().and_then(|c| {
                c.query_row(
                    &format!(
                        "SELECT id, path FROM screenshots WHERE {} AND created_at > ?1
                         ORDER BY created_at DESC LIMIT 1",
                        schema::VISION_CANDIDATE
                    ),
                    [cutoff],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok()
            });
            let Some((id, path)) = next else { continue };
            if !std::path::Path::new(&path).exists() {
                if let Ok(c) = init_db(&app) {
                    let _ = c.execute(
                        "UPDATE screenshots SET quality = 'blank' WHERE id = ?1",
                        [id],
                    );
                }
                continue;
            }
            if let Ok(desc) = analyze_image(&path).await {
                if let Ok(c) = init_db(&app) {
                    store_description(&c, id, &desc);
                }
            }
        }
    });
}

#[tauri::command]
fn get_ai_settings(app_handle: tauri::AppHandle) -> serde_json::Value {
    serde_json::json!({
        "expand": llm::expand_enabled(&app_handle),
        "redact": llm::redact_enabled(&app_handle),
        "chat_model": llm::chat_model(&app_handle),
    })
}

#[tauri::command]
fn set_ai_settings(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    expand: bool,
    redact: bool,
    chat_model: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let m = chat_model.trim();
    if m.len() > 80
        || !m
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_' | '/'))
    {
        return Err("invalid model name".into());
    }
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let put = |k: &str, v: &str| {
        set_setting(&conn, k, v)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    put("ai_expand", if expand { "1" } else { "0" })?;
    put("redact_secrets", if redact { "1" } else { "0" })?;
    put("chat_model", m)
}

#[tauri::command]
fn get_auto_describe(app_handle: tauri::AppHandle) -> Result<bool, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    Ok(get_setting(&conn, "auto_describe").as_deref() == Some("1"))
}

#[tauri::command]
fn set_auto_describe(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    enabled: bool,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    set_setting(&conn, "auto_describe", if enabled { "1" } else { "0" })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_retention_days(app_handle: tauri::AppHandle) -> Result<i64, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    Ok(get_setting(&conn, "retention_days")
        .and_then(|v| v.parse().ok())
        .unwrap_or(30))
}

#[tauri::command]
fn set_retention_days(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    days: i64,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if days < 0 {
        return Err("days must be 0 (forever) or positive".into());
    }
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    set_setting(&conn, "retention_days", &days.to_string())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_storage_stats(app_handle: tauri::AppHandle) -> Result<StorageStats, String> {
    let dir = captures_dir(&app_handle);
    let prefix = dir.to_string_lossy().to_string();
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;

    let (total_images, oldest, newest) = conn
        .query_row(
            "SELECT COUNT(*), MIN(NULLIF(created_at, 0)), MAX(NULLIF(created_at, 0))
             FROM screenshots WHERE instr(path, ?1) = 1",
            [&prefix],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .map_err(|e| e.to_string())?;

    let total_bytes: u64 = WalkDir::new(&dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();

    Ok(StorageStats {
        total_images,
        total_bytes,
        oldest,
        newest,
    })
}

#[tauri::command]
async fn purge_captures(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    days: i64,
) -> Result<usize, String> {
    require_window(&window, OUR_WINDOWS)?;
    if days <= 0 {
        return Err("days must be positive".into());
    }
    purge_older_than(&app_handle, days)
}

struct PrivacyState {
    paused: AtomicBool,
    auto_reason: std::sync::Mutex<Option<String>>,
}

fn emit_privacy(app: &tauri::AppHandle) {
    let st = app.state::<PrivacyState>();
    let reason = st.auto_reason.lock().ok().and_then(|g| g.clone());
    let _ = app.emit(
        "privacy-status",
        serde_json::json!({ "paused": st.paused.load(Ordering::SeqCst), "reason": reason }),
    );
}

fn set_auto_reason(app: &tauri::AppHandle, reason: Option<String>) {
    let st = app.state::<PrivacyState>();
    let changed = match st.auto_reason.lock() {
        Ok(mut g) if *g != reason => {
            *g = reason;
            true
        }
        _ => false,
    };
    if changed {
        emit_privacy(app);
    }
}

fn apply_pause(app: &tauri::AppHandle, paused: bool) {
    app.state::<PrivacyState>()
        .paused
        .store(paused, Ordering::SeqCst);
    emit_privacy(app);
}

fn toggle_pause(app: &tauri::AppHandle) {
    let now = !app.state::<PrivacyState>().paused.load(Ordering::SeqCst);
    apply_pause(app, now);
}

/// Used until the user saves their own list (an empty saved list means "block nothing").
const DEFAULT_PRIVACY_APPS: &str = "1Password\nBitwarden\nKeePass\nLastPass\nDashlane\nIncognito\nInPrivate\nPrivate Browsing\nPrivate Window";

fn privacy_blocks(app: &tauri::AppHandle) -> bool {
    if app.state::<PrivacyState>().paused.load(Ordering::SeqCst) {
        return true;
    }
    let blocked: Vec<String> = init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "privacy_apps"))
        .or_else(|| Some(DEFAULT_PRIVACY_APPS.to_string()))
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_lowercase())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // Always look at the focused window: it labels captures and speech with the app in use.
    let win = active_win_pos_rs::get_active_window().ok();
    let hit = win.as_ref().and_then(|w| {
        let hay = format!("{} {}", w.app_name, w.title).to_lowercase();
        blocked.iter().find(|b| hay.contains(b.as_str())).cloned()
    });
    set_active_window(app, win.as_ref(), hit.is_some());
    set_auto_reason(app, hit.clone());
    hit.is_some()
}

#[tauri::command]
fn set_capture_paused(app_handle: tauri::AppHandle, paused: bool) {
    apply_pause(&app_handle, paused);
}

#[tauri::command]
fn get_privacy_status(app_handle: tauri::AppHandle) -> serde_json::Value {
    let st = app_handle.state::<PrivacyState>();
    let reason = st.auto_reason.lock().ok().and_then(|g| g.clone());
    serde_json::json!({ "paused": st.paused.load(Ordering::SeqCst), "reason": reason })
}

#[tauri::command]
fn get_privacy_apps(app_handle: tauri::AppHandle) -> Result<Vec<String>, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    Ok(get_setting(&conn, "privacy_apps")
        .or_else(|| Some(DEFAULT_PRIVACY_APPS.to_string()))
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default())
}

#[tauri::command]
fn set_privacy_apps(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    apps: Vec<String>,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    set_setting(&conn, "privacy_apps", &apps.join("\n"))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn mod_key() -> Modifiers {
    if cfg!(target_os = "macos") {
        Modifiers::SUPER
    } else {
        Modifiers::CONTROL
    }
}

fn summon_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        let _ = app.emit("focus-search", serde_json::json!({}));
    }
}

#[tauri::command]
async fn monitor_count() -> usize {
    xcap::Monitor::all().map(|m| m.len()).unwrap_or(1)
}

#[tauri::command]
fn get_capture_monitors(app_handle: tauri::AppHandle) -> Vec<usize> {
    selected_monitors(&app_handle)
}

#[tauri::command]
fn set_capture_monitors(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    indices: Vec<usize>,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if indices.is_empty() {
        return Err("Select at least one monitor".into());
    }
    let joined = indices
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    set_setting(&conn, "capture_monitors", &joined)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct ShotInfo {
    id: i32,
    text: String,
    source: &'static str,
    in_captures: bool,
    created_at: i64,
}

fn shot_path(conn: &rusqlite::Connection, id: i32) -> Result<String, String> {
    conn.query_row("SELECT path FROM screenshots WHERE id = ?1", [id], |r| {
        r.get(0)
    })
    .map_err(|e| e.to_string())
}

fn remove_own_file(app: &tauri::AppHandle, path: &str) -> bool {
    let p = PathBuf::from(path);
    let root = captures_dir(app);
    if !p.starts_with(&root) {
        return false;
    }
    let ok = std::fs::remove_file(&p).is_ok();
    if let Some(dir) = p.parent() {
        if dir != root {
            let _ = std::fs::remove_dir(dir);
        }
    }
    ok
}

#[tauri::command]
fn get_screenshot_info(app_handle: tauri::AppHandle, id: i32) -> Result<ShotInfo, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let (path, ocr, ai, created_at): (String, Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT path, ocr_text, ai_description, created_at FROM screenshots WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| e.to_string())?;
    let ocr = ocr.unwrap_or_default();
    let ai = ai.unwrap_or_default();
    let (text, source) = if !ocr.trim().is_empty() {
        (ocr, "ocr")
    } else if !ai.trim().is_empty() {
        (ai, "ai")
    } else {
        (String::new(), "none")
    };
    Ok(ShotInfo {
        id,
        text,
        source,
        in_captures: std::path::Path::new(&path).starts_with(captures_dir(&app_handle)),
        created_at,
    })
}

#[tauri::command]
fn update_screenshot_text(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
    text: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let t = text.trim().to_string();
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let kind: String = conn
        .query_row(
            "SELECT COALESCE(kind, 'empty') FROM screenshots WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;

    let res = if t.is_empty() {
        conn.execute(
            "UPDATE screenshots SET ocr_text = '', ai_description = '', kind = 'empty', quality = 'blank' WHERE id = ?1",
            [id],
        )
    } else if kind == "text" {
        conn.execute(
            "UPDATE screenshots SET ocr_text = ?1 WHERE id = ?2",
            rusqlite::params![&t, id],
        )
    } else {
        conn.execute(
            "UPDATE screenshots SET ocr_text = '', ai_description = ?1, kind = 'description' WHERE id = ?2",
            rusqlite::params![&t, id],
        )
    };
    res.map_err(|e| e.to_string())?;

    let _ = conn.execute("DELETE FROM vec WHERE kind = 0 AND ref_id = ?1", [id]);
    Ok(())
}

#[tauri::command]
fn delete_screenshot(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
) -> Result<bool, String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let path = shot_path(&conn, id)?;
    let removed = remove_own_file(&app_handle, &path);
    conn.execute("DELETE FROM screenshots WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    let _ = conn.execute("DELETE FROM vec WHERE kind = 0 AND ref_id = ?1", [id]);
    Ok(removed)
}

#[tauri::command]
fn export_screenshot(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
    dest: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let path = shot_path(&conn, id)?;
    // the copy the user asks for is a normal image
    std::fs::write(&dest, vault::read_file(&path)?)
        .map_err(|e| format!("could not copy the image: {e}"))
}

#[tauri::command]
fn update_transcript(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
    text: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let t = text.trim();
    if t.is_empty() {
        return Err("a transcript can't be empty, delete it instead".into());
    }
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE transcripts SET text = ?1, segs = '' WHERE id = ?2",
        rusqlite::params![t, id],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute("DELETE FROM vec WHERE kind = 1 AND ref_id = ?1", [id]);
    Ok(())
}

#[tauri::command]
fn delete_transcript(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let (clip, sid): (String, i64) = conn
        .query_row(
            "SELECT COALESCE(audio_path, ''), COALESCE(session_id, 0) FROM transcripts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    if !clip.is_empty() {
        remove_own_file(&app_handle, &clip);
    }
    conn.execute("DELETE FROM transcripts WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    let _ = conn.execute("DELETE FROM vec WHERE kind = 1 AND ref_id = ?1", [id]);
    let _ = conn.execute(
        "DELETE FROM sessions WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM transcripts WHERE session_id = ?1)",
        [sid],
    );
    Ok(())
}

#[tauri::command]
fn export_audio_clip(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
    dest: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let clip: String = conn
        .query_row(
            "SELECT COALESCE(audio_path, '') FROM transcripts WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if clip.is_empty() {
        return Err("no audio clip was saved for this transcript".into());
    }
    std::fs::write(&dest, vault::read_file(&clip)?)
        .map_err(|e| format!("could not copy the clip: {e}"))
}

#[tauri::command]
fn export_transcript(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i32,
    dest: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let text: String = conn
        .query_row("SELECT text FROM transcripts WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    std::fs::write(&dest, text).map_err(|e| format!("could not write the file: {e}"))
}

static TRAY_HID_AT: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn current_state(app: &tauri::AppHandle) -> serde_json::Value {
    let p = app.state::<PrivacyState>();
    let reason = p.auto_reason.lock().ok().and_then(|g| g.clone());
    serde_json::json!({
        "screen": app.state::<CaptureState>().running.load(Ordering::SeqCst),
        "audio": app.state::<audio::AudioState>().running.load(Ordering::SeqCst),
        "paused": p.paused.load(Ordering::SeqCst),
        "reason": reason,
    })
}

fn broadcast_state(app: &tauri::AppHandle) {
    let s = current_state(app);
    let on = |k: &str| {
        if s[k].as_bool().unwrap_or(false) {
            "on"
        } else {
            "off"
        }
    };
    let tip = format!("Nery · screen {} · audio {}", on("screen"), on("audio"));
    let _ = app.emit("capture-state", s.clone());
    if let Some(tray) = app.tray_by_id("nery") {
        let _ = tray.set_tooltip(Some(tip));
    }
}

fn toggle_tray_panel(app: &tauri::AppHandle, click: PhysicalPosition<f64>) {
    let Some(win) = app.get_webview_window("tray") else {
        return;
    };
    if win.is_visible().unwrap_or(false) {
        let _ = win.hide();
        return;
    }
    if now_ms().saturating_sub(TRAY_HID_AT.load(Ordering::SeqCst)) < 300 {
        return;
    }

    let size = win
        .outer_size()
        .unwrap_or(tauri::PhysicalSize::new(300, 440));
    let (pw, ph) = (size.width as f64, size.height as f64);

    let monitors = win.available_monitors().unwrap_or_default();
    let (mx, my, mw, mh) = monitors
        .iter()
        .map(|m| {
            let (p, s) = (m.position(), m.size());
            (p.x as f64, p.y as f64, s.width as f64, s.height as f64)
        })
        .find(|(x, y, w, h)| {
            click.x >= *x && click.x < *x + *w && click.y >= *y && click.y < *y + *h
        })
        .unwrap_or((0.0, 0.0, 1920.0, 1080.0));

    let (gap_x, gap_y) = (12.0, 40.0);
    let x = (click.x - pw / 2.0).clamp(mx + gap_x, (mx + mw - pw - gap_x).max(mx + gap_x));
    let y = if click.y > my + mh / 2.0 {
        click.y - ph - gap_y
    } else {
        click.y + gap_y
    }
    .clamp(my, (my + mh - ph).max(my));

    let _ = win.set_position(PhysicalPosition::new(x as i32, y as i32));
    let _ = win.show();
    let _ = win.set_focus();
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let panel = WebviewWindowBuilder::new(app, "tray", WebviewUrl::App("index.html".into()))
        .title("Nery")
        .inner_size(300.0, 440.0)
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .shadow(true)
        .build()?;

    let p = panel.clone();
    panel.on_window_event(move |e| {
        if let tauri::WindowEvent::Focused(false) = e {
            if p.is_visible().unwrap_or(false) {
                TRAY_HID_AT.store(now_ms(), Ordering::SeqCst);
                let _ = p.hide();
            }
        }
    });

    let handle = app.handle().clone();
    TrayIconBuilder::with_id("nery")
        .icon(app.default_window_icon().cloned().expect("no window icon"))
        .tooltip("Nery · screen off · audio off")
        .on_tray_icon_event(move |_tray, event| {
            if let TrayIconEvent::Click {
                button,
                button_state: MouseButtonState::Up,
                position,
                ..
            } = event
            {
                if button == MouseButton::Left || button == MouseButton::Right {
                    toggle_tray_panel(&handle, position);
                }
            }
        })
        .build(app)?;
    Ok(())
}

#[tauri::command]
fn get_tray_state(app_handle: tauri::AppHandle) -> serde_json::Value {
    current_state(&app_handle)
}

#[tauri::command]
fn open_main_window(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if let Some(t) = app_handle.get_webview_window("tray") {
        let _ = t.hide();
    }
    if let Some(w) = app_handle.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    Ok(())
}

#[tauri::command]
fn quit_app(window: tauri::WebviewWindow, app_handle: tauri::AppHandle) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    app_handle.exit(0);
    Ok(())
}

// ---------------------------------------------------------------------------
// Floating controls: a small always-on-top pill (pause / stop / screen / audio /
// open / hide) that can be dragged anywhere.
// ---------------------------------------------------------------------------

const FLOAT_W: f64 = 244.0; // expanded pill
const FLOAT_H: f64 = 38.0;
const FLOAT_ORB: f64 = 38.0; // minimized: a small round button
const OUR_WINDOWS: &[&str] = &["main", "tray", "float"];
static FLOAT_MOVE_GEN: AtomicU64 = AtomicU64::new(0);

/// Defense in depth: commands that control capture or quit the app only
/// answer to Nery's own windows, never to any other webview.
fn require_window(window: &tauri::WebviewWindow, allowed: &[&str]) -> Result<(), String> {
    if allowed.contains(&window.label()) {
        Ok(())
    } else {
        Err("not allowed from this window".into())
    }
}

/// On by default; only an explicit "0" turns it off.
fn float_enabled(app: &tauri::AppHandle) -> bool {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "float_enabled"))
        .as_deref()
        != Some("0")
}

/// Saved position, but only if it still lands on a connected monitor
/// (a monitor may have been unplugged since).
fn saved_float_pos(
    app: &tauri::AppHandle,
    win: &tauri::WebviewWindow,
) -> Option<PhysicalPosition<i32>> {
    let s = init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "float_pos"))?;
    let (x, y) = s.split_once(',')?;
    let (x, y) = (x.trim().parse::<i32>().ok()?, y.trim().parse::<i32>().ok()?);
    let visible = win.available_monitors().ok()?.iter().any(|m| {
        let (p, sz) = (m.position(), m.size());
        x >= p.x && x < p.x + sz.width as i32 - 40 && y >= p.y && y < p.y + sz.height as i32 - 20
    });
    visible.then(|| PhysicalPosition::new(x, y))
}

fn default_float_pos(win: &tauri::WebviewWindow) -> PhysicalPosition<i32> {
    if let Ok(Some(m)) = win.primary_monitor() {
        let (p, sz, sf) = (m.position(), m.size(), m.scale_factor());
        let x = p.x + sz.width as i32 - (FLOAT_W * sf) as i32 - (24.0 * sf) as i32;
        let y = p.y + sz.height as i32 - (FLOAT_H * sf) as i32 - (96.0 * sf) as i32;
        return PhysicalPosition::new(x, y);
    }
    PhysicalPosition::new(100, 100)
}

fn show_float(app: &tauri::AppHandle, show: bool) {
    let Some(win) = app.get_webview_window("float") else {
        return;
    };
    if show {
        if !win.is_visible().unwrap_or(false) {
            let pos = saved_float_pos(app, &win).unwrap_or_else(|| default_float_pos(&win));
            let _ = win.set_position(pos);
        }
        let _ = win.show();
    } else {
        let _ = win.hide();
    }
}

fn toggle_float(app: &tauri::AppHandle) {
    let now = !app
        .get_webview_window("float")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    if let Ok(c) = init_db(app) {
        let _ = set_setting(&c, "float_enabled", if now { "1" } else { "0" });
    }
    show_float(app, now);
}

fn setup_float(app: &tauri::App) -> tauri::Result<()> {
    let win = WebviewWindowBuilder::new(app, "float", WebviewUrl::App("index.html".into()))
        .title("Nery controls")
        .inner_size(FLOAT_W, FLOAT_H)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .focused(false)
        .shadow(false)
        // Ask the OS to leave this window out of screen captures, so Nery
        // never records its own controls.
        .content_protected(true)
        .build()?;

    // Remember where the user dropped it (debounced: one write after dragging stops).
    let w = win.clone();
    let handle = app.handle().clone();
    win.on_window_event(move |e| {
        if let tauri::WindowEvent::Moved(pos) = e {
            if !w.is_visible().unwrap_or(false) {
                return;
            }
            let pos = *pos;
            let generation = FLOAT_MOVE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            let h = handle.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if FLOAT_MOVE_GEN.load(Ordering::SeqCst) == generation {
                    if let Ok(c) = init_db(&h) {
                        let _ = set_setting(&c, "float_pos", &format!("{},{}", pos.x, pos.y));
                    }
                }
            });
        }
    });

    show_float(app.handle(), float_enabled(app.handle()));
    Ok(())
}

/// Dragging is started from Rust so the float window needs no extra
/// window permissions in the capabilities file.
#[tauri::command]
fn float_start_drag(window: tauri::WebviewWindow) -> Result<(), String> {
    require_window(&window, &["float"])?;
    window.start_dragging().map_err(|e| e.to_string())
}

/// Switches the float window between the small orb and the full pill.
/// When expanding near a screen edge the pill is nudged back on screen.
#[tauri::command]
fn float_set_collapsed(window: tauri::WebviewWindow, collapsed: bool) -> Result<(), String> {
    require_window(&window, &["float"])?;
    let w = if collapsed { FLOAT_ORB } else { FLOAT_W };
    window
        .set_size(tauri::LogicalSize::new(w, FLOAT_H))
        .map_err(|e| e.to_string())?;
    if !collapsed {
        if let (Ok(pos), Ok(Some(m))) = (window.outer_position(), window.current_monitor()) {
            let sf = m.scale_factor();
            let (mp, ms) = (m.position(), m.size());
            let right = mp.x + ms.width as i32 - (8.0 * sf) as i32;
            let width = (FLOAT_W * sf) as i32;
            if pos.x + width > right {
                let _ =
                    window.set_position(PhysicalPosition::new((right - width).max(mp.x), pos.y));
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn get_float_enabled(app_handle: tauri::AppHandle) -> bool {
    float_enabled(&app_handle)
}

#[tauri::command]
fn set_float_enabled(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    enabled: bool,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    set_setting(&conn, "float_enabled", if enabled { "1" } else { "0" })
        .map_err(|e| e.to_string())?;
    show_float(&app_handle, enabled);
    Ok(())
}

/// Stops screen AND audio capture and clears any manual pause.
#[tauri::command]
fn stop_all_capture(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    stop_everything(&app_handle);
    Ok(())
}

fn stop_everything(app: &tauri::AppHandle) {
    app.state::<audio::AudioState>()
        .running
        .store(false, Ordering::SeqCst);
    apply_pause(app, false);
    set_screen_capture(app, false);
}

fn halt_if_running(app: &tauri::AppHandle) {
    let s = current_state(app);
    if s["screen"].as_bool().unwrap_or(false) || s["audio"].as_bool().unwrap_or(false) {
        stop_everything(app);
    }
}

pub fn mcp_bridge() {
    mcp::bridge()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let summon = Shortcut::new(Some(mod_key() | Modifiers::ALT), Code::KeyN);
    let pause = Shortcut::new(Some(mod_key() | Modifiers::ALT), Code::KeyP);
    let float_sc = Shortcut::new(Some(mod_key() | Modifiers::ALT), Code::KeyF);
    let lock_sc = Shortcut::new(Some(mod_key() | Modifiers::ALT), Code::KeyL);
    let (summon_h, pause_h, float_h) = (summon.clone(), pause.clone(), float_sc.clone());
    let lock_h = lock_sc.clone();

    let handler: Box<dyn Fn(tauri::ipc::Invoke) -> bool + Send + Sync> =
        Box::new(tauri::generate_handler![
            scan_folder,
            search_screenshots,
            lazy_ai_search,
            deep_index_empty,
            cancel_deep_index,
            cancel_ai_search,
            count_empty,
            toggle_capture,
            is_capturing,
            audio::toggle_audio_capture,
            audio::is_audio_capturing,
            audio::get_audio_settings,
            audio::set_audio_settings,
            clips::retry_transcription,
            get_retention_days,
            set_retention_days,
            get_storage_stats,
            purge_captures,
            get_auto_describe,
            set_auto_describe,
            monitor_count,
            get_capture_monitors,
            set_capture_monitors,
            set_capture_paused,
            get_privacy_status,
            get_privacy_apps,
            set_privacy_apps,
            get_tray_state,
            open_main_window,
            quit_app,
            float_start_drag,
            float_set_collapsed,
            get_float_enabled,
            set_float_enabled,
            stop_all_capture,
            get_screenshot_info,
            update_screenshot_text,
            delete_screenshot,
            export_screenshot,
            update_transcript,
            delete_transcript,
            export_audio_clip,
            export_transcript,
            list_models,
            get_ai_settings,
            set_ai_settings,
            search::search_all,
            search::hybrid_search,
            chat::send_chat,
            chat::list_chats,
            chat::get_chat,
            chat::delete_chat,
            search::cancel_ask,
            search::get_hit,
            summary::get_now,
            summary::get_day_recap,
            summary::get_session_lines,
            summary::summarize_now,
            license::get_license_status,
            license::activate_license,
            license::deactivate_license,
            license::verify_license,
            license::open_checkout,
            lock::get_lock_status,
            lock::unlock_with_windows_hello,
            lock::unlock_with_pin,
            lock::set_local_pin,
            lock::clear_local_pin,
            lock::set_lock_settings,
            lock::lock_now,
            cloud::get_cloud_status,
            cloud::refresh_cloud_pass,
            cloud::activate_cloud_pass,
            cloud::deactivate_cloud_pass,
            cloud::set_cloud_options,
            cloud::open_cloud_checkout,
            cloud::get_chat_usage,
            mcp::rotate_mcp_token
        ]);

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    if shortcut == &summon_h {
                        summon_window(app);
                    } else if shortcut == &pause_h {
                        toggle_pause(app);
                    } else if shortcut == &float_h {
                        toggle_float(app);
                    } else if shortcut == &lock_h {
                        lock::lock(app);
                    }
                })
                .build(),
        )
        .register_asynchronous_uri_scheme_protocol("nery", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            let ours = OUR_WINDOWS.contains(&ctx.webview_label());
            std::thread::spawn(move || {
                if ours {
                    responder.respond(serve_media(&app, &request));
                } else {
                    let mut r = tauri::http::Response::new(Vec::new());
                    *r.status_mut() = tauri::http::StatusCode::FORBIDDEN;
                    responder.respond(r);
                }
            });
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .manage(CaptureState {
            running: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        })
        .manage(PrivacyState {
            paused: AtomicBool::new(false),
            auto_reason: std::sync::Mutex::new(None),
        })
        .manage(audio::AudioState::default())
        .manage(DeepIndexState {
            cancel: AtomicBool::new(false),
        })
        .manage(AiSearchState {
            current: AtomicU64::new(0),
        })
        .setup(move |app| {
            app.manage(license::LicenseState::new(license::load(app.handle())));
            license::spawn_background(app.handle().clone());

            let app_dir = app.path().app_local_data_dir().unwrap();
            let captures = app_dir.join("captures");
            let _ = std::fs::create_dir_all(&captures);

            match find_tesseract_dir(app.handle()) {
                Some(d) => {
                    println!("Using bundled Tesseract at {:?}", d);
                    let _ = TESSERACT_DIR.set(d);
                }
                None => eprintln!("Bundled Tesseract not found; falling back to system PATH."),
            }

            // Open (and if needed convert) the encrypted database before anything else.
            match init_db(app.handle()) {
                Ok(_) => {
                    let h = app.handle().clone();
                    std::thread::spawn(move || encrypt_old_captures(&h));
                }
                Err(e) => {
                    use tauri_plugin_dialog::DialogExt;
                    app.dialog()
                        .message(format!(
                            "Nery could not open its encrypted data, so nothing will be saved.\n\n{e}"
                        ))
                        .title("Nery")
                        .show(|_| {});
                }
            }

            lock::init(app.handle());
            mcp::sync(app.handle());

            // Debug builds may reuse a dev Ollama on 11435; release builds always
            // start their own on a random local port.
            let reuse_dev =
                cfg!(debug_assertions) && std::net::TcpStream::connect("127.0.0.1:11435").is_ok();
            if !reuse_dev {
                OLLAMA_PORT.store(pick_free_port(), Ordering::SeqCst);
            }

            let embed_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(60))
                    .build()
                    .unwrap();
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if license::has_access(&embed_handle) {
                        while embed_pending(&embed_handle, &client).await > 0 {}
                    }
                }
            });

            summary::spawn_background(app.handle().clone());

            // clips left "transcribing" by a close or crash: re-queue them a little after
            // startup, so Whisper doesn't compete with the window opening
            let recover_handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(15));
                clips::recover(&recover_handle);
            });
            spawn_vision_worker(app.handle().clone());

            let retention_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    run_retention(&retention_handle);
                    tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
                }
            });

            if let Ok(conn) = init_db(app.handle()) {
                if let Some(last_folder) = get_setting(&conn, "last_folder") {
                    let _ = app
                        .asset_protocol_scope()
                        .allow_directory(&last_folder, true);
                }
            }
            if let Err(e) = app.asset_protocol_scope().allow_directory(&captures, true) {
                eprintln!("Failed to allow captures directory for assets: {}", e);
            }

            for (name, sc) in [
                ("summon", summon),
                ("pause", pause),
                ("float", float_sc),
                ("lock", lock_sc),
            ] {
                if let Err(e) = app.global_shortcut().register(sc) {
                    eprintln!("Could not register {name} hotkey: {e}");
                }
            }

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if reuse_dev {
                    println!("Dev build: reusing Ollama on 11435.");
                    if let Err(e) = ensure_models(&handle).await {
                        eprintln!("Model setup failed: {e}");
                        let _ = handle.emit("model-error", e);
                    }
                    return;
                }
                if let Some(child) = spawn_ollama(&handle) {
                    handle.manage(OllamaChild(std::sync::Mutex::new(Some(child))));
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if let Err(e) = ensure_models(&handle).await {
                    eprintln!("Model setup failed: {e}");
                    let _ = handle.emit("model-error", e);
                }
            });

            setup_tray(app)?;
            setup_float(app)?;

            Ok(())
        })
        .invoke_handler(move |invoke| {
            if lock::blocks(invoke.message.command()) {
                invoke.resolver.reject("LOCKED");
                return true;
            }
            handler(invoke)
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app_handle.try_state::<OllamaChild>() {
                    if let Ok(mut guard) = state.0.lock() {
                        if let Some(mut child) = guard.take() {
                            let _ = child.kill();
                            println!("Ollama killed on exit");
                        }
                    }
                }
            }
        });
}

struct DeepIndexState {
    cancel: AtomicBool,
}
struct OllamaChild(std::sync::Mutex<Option<std::process::Child>>);
