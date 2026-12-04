mod audio;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::Emitter;
use tauri::Manager;
use tauri::State;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{PhysicalPosition, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use walkdir::WalkDir;

use rusty_tesseract::{Args, Image};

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

fn capture_tick(
    app: &tauri::AppHandle,
    last_hashes: &mut HashMap<usize, String>,
    base_capture_dir: &std::path::Path,
) {
    let Ok(monitors) = xcap::Monitor::all() else {
        return;
    };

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

        let mut hasher = Sha256::new();
        hasher.update(thumb.as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        if last_hashes.get(&idx) == Some(&hash) {
            continue;
        }
        last_hashes.insert(idx, hash);

        let now = chrono::Local::now();
        let day_dir = base_capture_dir.join(now.format("%Y-%m-%d").to_string());
        let _ = std::fs::create_dir_all(&day_dir);
        let filename = format!("monitor_{idx}_{}.jpg", now.format("%H-%M-%S"));
        let file_path = day_dir.join(&filename);
        if thumb.save(&file_path).is_err() {
            continue;
        }

        let path_str = file_path.to_string_lossy().to_string();
        let ocr_text = extract_text_ocr(&path_str).unwrap_or_default();
        let (kind, stored) = if ocr_text.trim().len() > 20 {
            ("text", ocr_text)
        } else {
            ("empty", String::new())
        };

        let Ok(conn) = init_db(app) else { continue };
        let _ = conn.execute(
            "INSERT OR IGNORE INTO screenshots (path, filename, ocr_text, kind, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![&path_str, &filename, &stored, kind, now.timestamp()],
        );

        if kind == "empty"
            && get_setting(&conn, "auto_describe").as_deref() == Some("1")
            && !DESCRIBING.swap(true, Ordering::SeqCst)
        {
            let app2 = app.clone();
            let path2 = path_str.clone();
            tauri::async_runtime::spawn(async move {
                if let Ok(desc) = analyze_image(&path2).await {
                    if let Ok(conn) = init_db(&app2) {
                        let _ = conn.execute(
                            "UPDATE screenshots SET kind = 'description', ai_description = ?1
                             WHERE path = ?2 AND kind = 'empty'",
                            rusqlite::params![&desc, &path2],
                        );
                    }
                }
                DESCRIBING.store(false, Ordering::SeqCst);
            });
        }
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
        let mut last_hashes: HashMap<usize, String> = HashMap::new();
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

fn extract_text_ocr(image_path: &str) -> Result<String, String> {
    let img = Image::from_path(image_path).map_err(|e| format!("image load: {e}"))?;

    let args = Args {
        lang: "eng".to_string(),
        ..Default::default()
    };

    rusty_tesseract::image_to_string(&img, &args).map_err(|e| format!("ocr: {e}"))
}

#[tauri::command]
fn toggle_capture(app_handle: tauri::AppHandle, start: bool) {
    set_screen_capture(&app_handle, start);
}

#[tauri::command]
fn is_capturing(state: State<'_, CaptureState>) -> bool {
    state.running.load(Ordering::SeqCst)
}

#[tauri::command]
async fn deep_index_empty(
    app_handle: tauri::AppHandle,
    state: State<'_, DeepIndexState>,
) -> Result<usize, String> {
    state.cancel.store(false, Ordering::SeqCst);
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;

    let empty_rows: Vec<(i32, String)> = {
        let mut stmt = conn
            .prepare("SELECT id, path FROM screenshots WHERE kind = 'empty'")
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

        let ai_future = analyze_image(&path);

        tokio::select! {
            result = ai_future => {
                match result {
                    Ok(desc) => {
                        let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
                        let _ = conn.execute(
                            "UPDATE screenshots SET kind = 'description', ai_description = ?1 WHERE id = ?2",
                            rusqlite::params![&desc, id],
                        );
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

fn init_db(app_handle: &tauri::AppHandle) -> rusqlite::Result<rusqlite::Connection> {
    let app_dir = app_handle.path().app_local_data_dir().unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    let db_path = app_dir.join("nery.db");

    let conn = rusqlite::Connection::open(db_path)?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS screenshots (
                id             INTEGER PRIMARY KEY,
                path           TEXT NOT NULL UNIQUE,
                filename       TEXT NOT NULL,
                ocr_text       TEXT DEFAULT '',      -- words OCR found
                ai_description TEXT DEFAULT '',      -- AI's description
                kind           TEXT DEFAULT 'empty', -- 'text' | 'description' | 'empty'
                created_at     INTEGER DEFAULT 0     -- Unix timestamp
            );",
        [],
    )?;

    let has_col: bool = conn
        .prepare("PRAGMA table_info(screenshots)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .flatten()
        .any(|name| name == "extracted_text");

    if !has_col {
        conn.execute(
            "ALTER TABLE screenshots ADD COLUMN extracted_text TEXT DEFAULT ''",
            [],
        )?;
        println!("Migrated: added extracted_text column");
    }

    conn.execute(
        "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT)",
        [],
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS embeddings (
        screenshot_id INTEGER PRIMARY KEY,
        vector        BLOB NOT NULL   -- normalized f32 little-endian; empty blob = nothing to embed
    )",
        [],
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS transcripts (
        id         INTEGER PRIMARY KEY,
        text       TEXT NOT NULL,
        created_at INTEGER DEFAULT 0
    )",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_transcripts_created ON transcripts(created_at)",
        [],
    )?;

    let has_audio_path: bool = conn
        .prepare("PRAGMA table_info(transcripts)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .flatten()
        .any(|name| name == "audio_path");
    if !has_audio_path {
        conn.execute(
            "ALTER TABLE transcripts ADD COLUMN audio_path TEXT DEFAULT ''",
            [],
        )?;
    }

    Ok(conn)
}

async fn is_port_in_use() -> bool {
    match tokio::net::TcpListener::bind("127.0.0.1:11435").await {
        Ok(_listener) => false,
        Err(_) => true,
    }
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
            .env("OLLAMA_HOST", "127.0.0.1:11435")
            .env("OLLAMA_MODELS", &models_path)
            .env("OLLAMA_LLM_LIBRARY", "cpu")
            .env("OLLAMA_ORIGINS", "*")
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
        match client.get("http://127.0.0.1:11435/api/tags").send().await {
            Ok(_) => break,
            Err(_) if attempt < 10 => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(format!("Ollama never came up: {e}")),
        }
    }

    let tags: serde_json::Value = client
        .get("http://127.0.0.1:11435/api/tags")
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
        .post("http://127.0.0.1:11435/api/pull")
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
const SEMANTIC_MIN_SIM: f32 = 0.55;

async fn embed_text(
    client: &reqwest::Client,
    prefix: &str,
    text: &str,
) -> Result<Vec<f32>, String> {
    let prompt = format!("{prefix}{}", text.chars().take(4000).collect::<String>());
    let res = client
        .post("http://127.0.0.1:11435/api/embeddings")
        .json(&serde_json::json!({ "model": EMBED_MODEL, "prompt": prompt }))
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

async fn embed_pending(app: &tauri::AppHandle, client: &reqwest::Client) -> usize {
    let rows: Vec<(i32, String)> = {
        let Ok(conn) = init_db(app) else { return 0 };
        let Ok(mut stmt) = conn.prepare(
            "SELECT s.id,
                    CASE WHEN s.kind = 'text' THEN s.ocr_text ELSE s.ai_description END
             FROM screenshots s
             LEFT JOIN embeddings e ON e.screenshot_id = s.id
             WHERE e.screenshot_id IS NULL AND s.kind IN ('text', 'description')
             LIMIT 20",
        ) else {
            return 0;
        };
        let Ok(it) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        }) else {
            return 0;
        };
        let v: Vec<(i32, String)> = it.flatten().collect();
        v
    };

    let mut handled = 0;
    for (id, text) in rows {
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
                "INSERT OR REPLACE INTO embeddings (screenshot_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, blob],
            );
            handled += 1;
        }
    }
    handled
}

#[tauri::command]
async fn semantic_search(
    app_handle: tauri::AppHandle,
    query: String,
) -> Result<Vec<Screenshot>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let q = embed_text(&client, "search_query: ", &query).await?;

    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;

    let mut scored: Vec<(i32, f32)> = {
        let mut stmt = conn
            .prepare("SELECT screenshot_id, vector FROM embeddings")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .map_err(|e| e.to_string())?;
        let v: Vec<(i32, f32)> = rows
            .flatten()
            .filter(|(_, b)| b.len() == q.len() * 4)
            .map(|(id, b)| {
                let sim: f32 = b
                    .chunks_exact(4)
                    .zip(q.iter())
                    .map(|(c, x)| f32::from_le_bytes([c[0], c[1], c[2], c[3]]) * x)
                    .sum();
                (id, sim)
            })
            .filter(|(_, sim)| *sim >= SEMANTIC_MIN_SIM)
            .collect();
        v
    };
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(50);

    let mut stmt = conn
        .prepare(
            "SELECT id, path, filename,
                CASE WHEN ocr_text != '' THEN ocr_text ELSE ai_description END,
                created_at
             FROM screenshots WHERE id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (id, _) in scored {
        if let Ok(s) = stmt.query_row([id], |r| {
            Ok(Screenshot {
                id: r.get(0)?,
                path: r.get(1)?,
                filename: r.get(2)?,
                extracted_text: r.get(3)?,
                created_at: r.get(4)?,
            })
        }) {
            out.push(s);
            if out.len() >= 20 {
                break;
            }
        }
    }
    Ok(out)
}

async fn analyze_image(image_path: &str) -> Result<String, String> {
    let img = image::open(image_path).map_err(|e| e.to_string())?;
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
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;

    let res = client
        .post("http://127.0.0.1:11435/api/generate")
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
    app_handle: tauri::AppHandle,
    folder_path: String,
) -> Result<Vec<Screenshot>, String> {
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

        let ocr_text = match extract_text_ocr(&path_str) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("  OCR failed {filename}: {e}");
                String::new()
            }
        };

        let (kind, stored) = if ocr_text.trim().len() > 20 {
            ("text", ocr_text.clone())
        } else {
            ("empty", String::new())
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
            "INSERT OR IGNORE INTO screenshots (path, filename, ocr_text, kind, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![&path_str, &filename, &ocr_text, kind, created_at],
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
    state.current.store(search_id, Ordering::SeqCst);
    let is_current = || state.current.load(Ordering::SeqCst) == search_id;

    let empty_rows: Vec<(i32, String, String, i64)> = {
        let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, path, filename, created_at
                 FROM screenshots WHERE kind = 'empty'
                 ORDER BY created_at DESC LIMIT {}",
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
                        let _ = conn.execute(
                            "UPDATE screenshots SET kind = 'description', ai_description = ?1 WHERE id = ?2",
                            rusqlite::params![&description, id],
                        );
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
    let img = image::open(image_path).map_err(|e| e.to_string())?;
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
        .post("http://127.0.0.1:11435/api/generate")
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
        "SELECT COUNT(*) FROM screenshots WHERE kind = 'empty'",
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
        let _ = conn.execute("DELETE FROM embeddings WHERE screenshot_id = ?1", [id]);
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

static DESCRIBING: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn get_auto_describe(app_handle: tauri::AppHandle) -> Result<bool, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    Ok(get_setting(&conn, "auto_describe").as_deref() == Some("1"))
}

#[tauri::command]
fn set_auto_describe(app_handle: tauri::AppHandle, enabled: bool) -> Result<(), String> {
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
fn set_retention_days(app_handle: tauri::AppHandle, days: i64) -> Result<(), String> {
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
async fn purge_captures(app_handle: tauri::AppHandle, days: i64) -> Result<usize, String> {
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

fn privacy_blocks(app: &tauri::AppHandle) -> bool {
    if app.state::<PrivacyState>().paused.load(Ordering::SeqCst) {
        return true;
    }
    let blocked: Vec<String> = init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "privacy_apps"))
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_lowercase())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let hit = if blocked.is_empty() {
        None
    } else {
        active_win_pos_rs::get_active_window().ok().and_then(|w| {
            let hay = format!("{} {}", w.app_name, w.title).to_lowercase();
            blocked.iter().find(|b| hay.contains(b.as_str())).cloned()
        })
    };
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
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default())
}

#[tauri::command]
fn set_privacy_apps(app_handle: tauri::AppHandle, apps: Vec<String>) -> Result<(), String> {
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
fn set_capture_monitors(app_handle: tauri::AppHandle, indices: Vec<usize>) -> Result<(), String> {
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

const AUDIO_BROWSE_LIMIT: i64 = 100;

#[derive(Serialize)]
struct Hit {
    kind: &'static str,
    id: i32,
    path: String,
    filename: String,
    extracted_text: String,
    created_at: i64,
}

#[tauri::command]
fn search_all(app_handle: tauri::AppHandle, query: String) -> Result<Vec<Hit>, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let pattern = format!("%{}%", query.trim());
    let mut hits: Vec<Hit> = Vec::new();

    {
        let mut stmt = conn
            .prepare(
                "SELECT id, path, filename,
                    CASE WHEN ocr_text != '' THEN ocr_text ELSE ai_description END,
                    created_at
                 FROM screenshots
                 WHERE ocr_text LIKE ?1 OR ai_description LIKE ?1 OR filename LIKE ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([&pattern], |r| {
                Ok(Hit {
                    kind: "screen",
                    id: r.get(0)?,
                    path: r.get(1)?,
                    filename: r.get(2)?,
                    extracted_text: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        hits.extend(rows.flatten());
    }

    {
        let limit: i64 = if query.trim().is_empty() {
            AUDIO_BROWSE_LIMIT
        } else {
            500
        };
        let mut stmt = conn
            .prepare(
                "SELECT id, text, created_at, audio_path FROM transcripts
                 WHERE text LIKE ?1 ORDER BY created_at DESC LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![&pattern, limit], |r| {
                Ok(Hit {
                    kind: "audio",
                    id: r.get(0)?,
                    path: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    filename: String::new(),
                    extracted_text: r.get(1)?,
                    created_at: r.get(2)?,
                })
            })
            .map_err(|e| e.to_string())?;
        hits.extend(rows.flatten());
    }

    hits.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(hits)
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
    app_handle: tauri::AppHandle,
    id: i32,
    text: String,
) -> Result<(), String> {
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
            "UPDATE screenshots SET ocr_text = '', ai_description = '', kind = 'empty' WHERE id = ?1",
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

    let _ = conn.execute("DELETE FROM embeddings WHERE screenshot_id = ?1", [id]);
    Ok(())
}

#[tauri::command]
fn delete_screenshot(app_handle: tauri::AppHandle, id: i32) -> Result<bool, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let path = shot_path(&conn, id)?;
    let removed = remove_own_file(&app_handle, &path);
    conn.execute("DELETE FROM screenshots WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    let _ = conn.execute("DELETE FROM embeddings WHERE screenshot_id = ?1", [id]);
    Ok(removed)
}

#[tauri::command]
fn export_screenshot(app_handle: tauri::AppHandle, id: i32, dest: String) -> Result<(), String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let path = shot_path(&conn, id)?;
    std::fs::copy(&path, &dest)
        .map(|_| ())
        .map_err(|e| format!("could not copy the image: {e}"))
}

#[tauri::command]
fn update_transcript(app_handle: tauri::AppHandle, id: i32, text: String) -> Result<(), String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("a transcript can't be empty, delete it instead".into());
    }
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE transcripts SET text = ?1 WHERE id = ?2",
        rusqlite::params![t, id],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_transcript(app_handle: tauri::AppHandle, id: i32) -> Result<(), String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let clip: String = conn
        .query_row(
            "SELECT COALESCE(audio_path, '') FROM transcripts WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !clip.is_empty() {
        remove_own_file(&app_handle, &clip);
    }
    conn.execute("DELETE FROM transcripts WHERE id = ?1", [id])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn export_audio_clip(app_handle: tauri::AppHandle, id: i32, dest: String) -> Result<(), String> {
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
    std::fs::copy(&clip, &dest)
        .map(|_| ())
        .map_err(|e| format!("could not copy the clip: {e}"))
}

#[tauri::command]
fn export_transcript(app_handle: tauri::AppHandle, id: i32, dest: String) -> Result<(), String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let text: String = conn
        .query_row("SELECT text FROM transcripts WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    std::fs::write(&dest, text).map_err(|e| format!("could not write the file: {e}"))
}

const NL_MIN_SCORE: f32 = 0.45;
const NL_MAX_RESULTS: usize = 12;

const NL_FILLER: &[&str] = &[
    "the",
    "and",
    "was",
    "were",
    "had",
    "have",
    "has",
    "did",
    "does",
    "can",
    "could",
    "would",
    "that",
    "this",
    "those",
    "these",
    "its",
    "you",
    "your",
    "our",
    "not",
    "just",
    "maybe",
    "kind",
    "sort",
    "know",
    "there",
    "then",
    "them",
    "they",
    "also",
    "while",
    "into",
    "onto",
    "over",
    "any",
    "one",
    "with",
    "for",
    "from",
    "like",
    "about",
    "regarding",
    "related",
    "concerning",
    "called",
    "named",
    "titled",
    "looking",
    "look",
    "looked",
    "article",
    "articles",
    "saw",
    "see",
    "seen",
    "read",
    "reading",
    "watching",
    "watched",
    "browsing",
    "viewing",
    "found",
    "find",
    "show",
    "something",
    "somewhere",
    "some",
    "thing",
    "things",
    "page",
    "website",
    "site",
    "web",
    "image",
    "picture",
    "screenshot",
    "screen",
    "video",
    "earlier",
    "yesterday",
    "today",
    "last",
    "week",
    "night",
    "morning",
    "remember",
    "remembered",
    "think",
    "what",
    "where",
    "when",
    "which",
    "who",
    "how",
    "text",
];

fn nl_keywords(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in query.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if w.chars().count() < 3 || NL_FILLER.contains(&w) || out.iter().any(|x| x == w) {
            continue;
        }
        out.push(w.to_string());
        if out.len() >= 6 {
            break;
        }
    }
    out
}

fn dot_blob(b: &[u8], q: &[f32]) -> f32 {
    b.chunks_exact(4)
        .zip(q.iter())
        .map(|(c, x)| f32::from_le_bytes([c[0], c[1], c[2], c[3]]) * x)
        .sum()
}

#[derive(Serialize)]
struct NaturalResult {
    topic: String,
    shots: Vec<Screenshot>,
}

#[tauri::command]
async fn natural_search(
    app_handle: tauri::AppHandle,
    query: String,
) -> Result<NaturalResult, String> {
    let full = query.trim().to_string();
    let keywords = nl_keywords(&full);
    let topic = if keywords.is_empty() {
        full.clone()
    } else {
        keywords.join(" ")
    };

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let mut qvecs: Vec<Vec<f32>> = Vec::new();
    if let Ok(v) = embed_text(&client, "search_query: ", &full).await {
        qvecs.push(v);
    }
    if topic != full {
        if let Ok(v) = embed_text(&client, "search_query: ", &topic).await {
            qvecs.push(v);
        }
    }
    if qvecs.is_empty() && keywords.is_empty() {
        return Err("the search model isn't ready yet".into());
    }

    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;

    let mut sims: HashMap<i32, f32> = HashMap::new();
    if let Some(first) = qvecs.first() {
        let want = first.len() * 4;
        let mut stmt = conn
            .prepare("SELECT screenshot_id, vector FROM embeddings")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .map_err(|e| e.to_string())?;
        for (id, b) in rows.flatten() {
            if b.len() != want {
                continue;
            }
            let best = qvecs
                .iter()
                .map(|q| dot_blob(&b, q))
                .fold(f32::MIN, f32::max);
            sims.insert(id, best);
        }
    }

    let mut cand: Vec<i32> = {
        let mut v: Vec<(i32, f32)> = sims.iter().map(|(k, s)| (*k, *s)).collect();
        v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        v.into_iter().take(60).map(|x| x.0).collect()
    };
    if !keywords.is_empty() {
        let clauses = keywords
            .iter()
            .map(|_| "(ocr_text LIKE ? OR ai_description LIKE ?)")
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!("SELECT id FROM screenshots WHERE {clauses} LIMIT 200");
        let pats: Vec<String> = keywords
            .iter()
            .flat_map(|k| {
                let p = format!("%{k}%");
                [p.clone(), p]
            })
            .collect();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(pats.iter()), |r| {
                r.get::<_, i32>(0)
            }) {
                for id in rows.flatten() {
                    if !cand.contains(&id) {
                        cand.push(id);
                    }
                }
            }
        }
    }

    let mut load = conn
        .prepare(
            "SELECT id, path, filename,
                CASE WHEN ocr_text != '' THEN ocr_text ELSE ai_description END,
                created_at
             FROM screenshots WHERE id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let mut scored: Vec<(f32, Screenshot)> = Vec::new();
    for id in cand {
        let Ok(shot) = load.query_row([id], |r| {
            Ok(Screenshot {
                id: r.get(0)?,
                path: r.get(1)?,
                filename: r.get(2)?,
                extracted_text: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                created_at: r.get(4)?,
            })
        }) else {
            continue;
        };
        let lower = shot.extracted_text.to_lowercase();
        let frac = if keywords.is_empty() {
            0.0
        } else {
            keywords
                .iter()
                .filter(|k| lower.contains(k.as_str()))
                .count() as f32
                / keywords.len() as f32
        };
        let base = sims.get(&id).copied().unwrap_or(0.30);
        let score = base + 0.30 * frac;
        if score >= NL_MIN_SCORE {
            scored.push((score, shot));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(NL_MAX_RESULTS);

    Ok(NaturalResult {
        topic,
        shots: scored.into_iter().map(|(_, s)| s).collect(),
    })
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
        .unwrap_or(tauri::PhysicalSize::new(300, 372));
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
        .inner_size(300.0, 372.0)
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
fn open_main_window(app_handle: tauri::AppHandle) {
    if let Some(t) = app_handle.get_webview_window("tray") {
        let _ = t.hide();
    }
    if let Some(w) = app_handle.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[tauri::command]
fn quit_app(app_handle: tauri::AppHandle) {
    app_handle.exit(0);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let summon = Shortcut::new(Some(mod_key() | Modifiers::ALT), Code::KeyN);
    let pause = Shortcut::new(Some(mod_key() | Modifiers::ALT), Code::KeyP);
    let (summon_h, pause_h) = (summon.clone(), pause.clone());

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
                    }
                })
                .build(),
        )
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
            let app_dir = app.path().app_local_data_dir().unwrap();
            let captures = app_dir.join("captures");
            let _ = std::fs::create_dir_all(&captures);

            let embed_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(60))
                    .build()
                    .unwrap();
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    while embed_pending(&embed_handle, &client).await > 0 {}
                }
            });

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

            for (name, sc) in [("summon", summon), ("pause", pause)] {
                if let Err(e) = app.global_shortcut().register(sc) {
                    eprintln!("Could not register {name} hotkey: {e}");
                }
            }

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if is_port_in_use().await {
                    println!("Ollama already running on 11435, reusing it.");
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

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            scan_folder,
            search_screenshots,
            search_all,
            lazy_ai_search,
            semantic_search,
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
            get_screenshot_info,
            update_screenshot_text,
            delete_screenshot,
            export_screenshot,
            update_transcript,
            delete_transcript,
            export_audio_clip,
            export_transcript,
            natural_search
        ])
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
