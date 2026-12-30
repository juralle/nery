//! Everything that talks to the bundled Ollama for text work. One model (the same one
//! used for vision) handles expansion, summaries and Q&A so it stays loaded in RAM
//! and nothing thrashes between models.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{VISION_MODEL, get_setting, init_db, ollama_url, textproc};

/// Foreground work (search expansion, Ask) beats background work (summaries, vision
/// backfill). Background jobs wait until the user has been quiet for a while.
static FG_AT_MS: AtomicU64 = AtomicU64::new(0);
const BG_QUIET_MS: u64 = 20_000;

/// Only one background LLM job at a time.
pub static BG_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn mark_foreground() {
    FG_AT_MS.store(now_ms(), Ordering::Relaxed);
}

pub fn background_allowed() -> bool {
    now_ms().saturating_sub(FG_AT_MS.load(Ordering::Relaxed)) > BG_QUIET_MS
}

pub fn expand_enabled(app: &tauri::AppHandle) -> bool {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "ai_expand"))
        .as_deref()
        != Some("0")
}

pub fn redact_enabled(app: &tauri::AppHandle) -> bool {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "redact_secrets"))
        .as_deref()
        != Some("0")
}

/// Text model: user's choice if it is a plain model name, else the built-in one.
pub fn chat_model(app: &tauri::AppHandle) -> String {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "chat_model"))
        .filter(|m| {
            !m.is_empty()
                && m.len() <= 80
                && m.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_' | '/'))
        })
        .unwrap_or_else(|| VISION_MODEL.to_string())
}

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

/// One-shot completion. `json` asks Ollama to constrain the output to valid JSON.
pub async fn generate(
    model: &str,
    system: &str,
    prompt: &str,
    max_tokens: u32,
    num_ctx: u32,
    json: bool,
    timeout: Duration,
) -> Result<String, String> {
    let mut body = serde_json::json!({
        "model": model,
        "system": system,
        "prompt": prompt,
        "stream": false,
        "think": false,
        "keep_alive": "10m",
        "options": { "num_predict": max_tokens, "temperature": 0.1, "num_ctx": num_ctx }
    });
    if json {
        body["format"] = serde_json::Value::String("json".into());
    }
    let res = client(timeout)?
        .post(ollama_url("/api/generate"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("llm request: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("llm {}", res.status()));
    }
    let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(v["response"].as_str().unwrap_or("").trim().to_string())
}

/// Streams a chat answer token by token. `on_token` returns false to stop early.
pub async fn chat_stream(
    model: &str,
    system: &str,
    user: &str,
    max_tokens: u32,
    mut on_token: impl FnMut(&str) -> bool,
) -> Result<String, String> {
    let mut res = client(Duration::from_secs(180))?
        .post(ollama_url("/api/chat"))
        .json(&serde_json::json!({
            "model": model,
            "stream": true,
            "think": false,
            "keep_alive": "10m",
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user }
            ],
            "options": { "num_predict": max_tokens, "temperature": 0.2, "num_ctx": 6144 }
        }))
        .send()
        .await
        .map_err(|e| format!("llm request: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("llm {}", res.status()));
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut full = String::new();
    'read: while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };
            if let Some(e) = v["error"].as_str() {
                return Err(e.to_string());
            }
            if let Some(t) = v["message"]["content"].as_str() {
                if !t.is_empty() {
                    full.push_str(t);
                    if !on_token(t) {
                        break 'read;
                    }
                }
            }
            if v["done"].as_bool() == Some(true) {
                break 'read;
            }
        }
    }
    Ok(full)
}

// ------------------------------------------------------------ query expansion

static EXP_CACHE: Mutex<Option<HashMap<String, Vec<String>>>> = Mutex::new(None);

const EXPAND_SYSTEM: &str = "You help search a personal screen and audio history. \
Given a search query, answer ONLY with JSON: {\"keywords\":[...],\"synonyms\":[...]}. \
keywords: the 1-4 most important words from the query. synonyms: up to 6 other words \
that the same text on a screen might contain (related terms, product names, abbreviations). \
Single lowercase words only. No explanations.";

/// Extra search terms for a query, from the local model. Cached, and gives up quickly
/// so search never waits on it for long. Returns [] on any problem.
pub async fn expand_query(app: &tauri::AppHandle, query: &str) -> Vec<String> {
    let key = query.trim().to_lowercase();
    if key.is_empty() || !expand_enabled(app) {
        return Vec::new();
    }
    if let Ok(g) = EXP_CACHE.lock() {
        if let Some(v) = g.as_ref().and_then(|m| m.get(&key)) {
            return v.clone();
        }
    }
    mark_foreground();
    let model = chat_model(app);
    let prompt = format!("Query: {}", textproc::truncate_chars(&key, 200));
    let out = tokio::time::timeout(
        Duration::from_millis(2500),
        generate(
            &model,
            EXPAND_SYSTEM,
            &prompt,
            80,
            1024,
            true,
            Duration::from_secs(3),
        ),
    )
    .await;
    let terms = match out {
        Ok(Ok(raw)) => textproc::parse_expansion(&raw),
        _ => return Vec::new(),
    };
    if let Ok(mut g) = EXP_CACHE.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() > 300 {
            m.clear();
        }
        m.insert(key, terms.clone());
    }
    terms
}
