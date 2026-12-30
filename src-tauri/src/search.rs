//! Hybrid search and "Ask Nery".
//!
//! Search = three ranked lists fused with Reciprocal Rank Fusion:
//!   A. FTS5 keywords (AND, prefix on the last word)  - exact, fast
//!   B. FTS5 keywords + terms the local LLM expanded   - recall for synonyms
//!   C. nomic-embed vectors (in-memory int8 index)      - meaning
//! plus gentle boosts for recency and for an app named in the query.
//! Time words ("yesterday afternoon") become a hard date filter.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::Serialize;

use super::schema::{KIND_AUDIO, KIND_MEETING, KIND_SCREEN, KIND_SUMMARY, kind_name};
use super::{embed_text, init_db, license, llm, textproc};

const SEMANTIC_MIN_SIM: f32 = 0.52;
const RRF_K: f32 = 60.0;

#[derive(Serialize, Clone, Default)]
pub struct Hit {
    pub kind: &'static str,
    pub id: i64,
    pub path: String,
    pub filename: String,
    pub extracted_text: String,
    pub created_at: i64,
    pub end_ts: i64,
    pub app: String,
    pub title: String,
    pub url: String,
    pub session_id: i64,
    pub snippet: String,
    pub score: f32,
    /// audio only: JSON [[start_ms, end_ms, text], ...]
    pub segs: String,
    pub source: String,
    /// audio only: transcribing | done | failed ("" for everything else)
    pub status: String,
    pub error: String,
}

#[derive(Serialize)]
pub struct SearchOut {
    pub hits: Vec<Hit>,
    pub topic: String,
    pub expanded: Vec<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub took_ms: u64,
    pub semantic: bool,
}

type Key = (i64, i64); // (kind, id)

#[derive(Clone)]
pub struct Filters {
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub kinds: Vec<i64>,
}

impl Filters {
    fn kinds_sql(&self) -> String {
        self.kinds
            .iter()
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

// ------------------------------------------------------------- lexical

fn fts_rank(conn: &Connection, m: &str, f: &Filters, limit: i64) -> Vec<Key> {
    let sql = format!(
        "SELECT kind, ref FROM fts
         WHERE fts MATCH ?1 AND ts >= ?2 AND ts <= ?3 AND kind IN ({})
         ORDER BY bm25(fts, 1.0, 0.3, 0.6, 0.6, 0, 0, 0) LIMIT ?4",
        f.kinds_sql()
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    stmt.query_map(
        rusqlite::params![m, f.from.unwrap_or(0), f.to.unwrap_or(i64::MAX), limit],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )
    .map(|it| it.flatten().collect())
    .unwrap_or_default()
}

fn recent_keys(conn: &Connection, f: &Filters, limit: i64) -> Vec<Key> {
    let mut parts: Vec<String> = Vec::new();
    if f.kinds.contains(&KIND_SCREEN) {
        parts.push("SELECT 0 AS k, id, created_at AS t FROM screenshots WHERE created_at BETWEEN ?1 AND ?2".into());
    }
    if f.kinds.contains(&KIND_AUDIO) {
        parts.push(
            "SELECT 1, id, created_at FROM transcripts WHERE created_at BETWEEN ?1 AND ?2".into(),
        );
    }
    if f.kinds.contains(&KIND_SUMMARY) {
        parts.push("SELECT 2, id, start_ts FROM summaries WHERE start_ts BETWEEN ?1 AND ?2".into());
    }
    if f.kinds.contains(&KIND_MEETING) {
        parts.push("SELECT 3, id, start_ts FROM sessions WHERE summary <> '' AND start_ts BETWEEN ?1 AND ?2".into());
    }
    if parts.is_empty() {
        return Vec::new();
    }
    let sql = format!("{} ORDER BY 3 DESC LIMIT ?3", parts.join(" UNION ALL "));
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    stmt.query_map(
        rusqlite::params![f.from.unwrap_or(0), f.to.unwrap_or(i64::MAX), limit],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )
    .map(|it| it.flatten().collect())
    .unwrap_or_default()
}

/// Last-resort substring match on screens (old behaviour), for words FTS cannot see.
fn like_fallback(conn: &Connection, raw: &str, f: &Filters) -> Vec<Key> {
    if !f.kinds.contains(&KIND_SCREEN) || raw.trim().is_empty() {
        return Vec::new();
    }
    let esc: String = raw
        .trim()
        .chars()
        .flat_map(|c| match c {
            '%' | '_' | '\\' => vec!['\\', c],
            _ => vec![c],
        })
        .collect();
    let pat = format!("%{esc}%");
    let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM screenshots
         WHERE (ocr_text LIKE ?1 ESCAPE '\\' OR ai_description LIKE ?1 ESCAPE '\\' OR filename LIKE ?1 ESCAPE '\\')
           AND created_at BETWEEN ?2 AND ?3
         ORDER BY created_at DESC LIMIT 60",
    ) else {
        return Vec::new();
    };
    stmt.query_map(
        rusqlite::params![pat, f.from.unwrap_or(0), f.to.unwrap_or(i64::MAX)],
        |r| Ok((KIND_SCREEN, r.get::<_, i64>(0)?)),
    )
    .map(|it| it.flatten().collect())
    .unwrap_or_default()
}

// ------------------------------------------------------------ vector index

struct VecIndex {
    stamp: (i64, i64),
    dim: usize,
    keys: Vec<Key>,
    data: Vec<i8>,
}

static VEC: Mutex<Option<VecIndex>> = Mutex::new(None);

fn vec_top(conn: &Connection, q: &[f32], n: usize) -> Vec<(Key, f32)> {
    let stamp: (i64, i64) = conn
        .query_row("SELECT COUNT(*), COALESCE(MAX(id), 0) FROM vec", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap_or((0, 0));
    let Ok(mut guard) = VEC.lock() else {
        return Vec::new();
    };
    let stale = guard
        .as_ref()
        .map(|i| i.stamp != stamp || i.dim != q.len())
        .unwrap_or(true);
    if stale {
        let mut idx = VecIndex {
            stamp,
            dim: q.len(),
            keys: Vec::new(),
            data: Vec::new(),
        };
        if let Ok(mut stmt) =
            conn.prepare("SELECT kind, ref_id, vector FROM vec WHERE length(vector) = ?1")
        {
            if let Ok(rows) = stmt.query_map([(q.len() * 4) as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            }) {
                for (k, id, b) in rows.flatten() {
                    idx.keys.push((k, id));
                    idx.data.extend(textproc::q8(&textproc::blob_to_f32(&b)));
                }
            }
        }
        *guard = Some(idx);
    }
    let Some(idx) = guard.as_ref() else {
        return Vec::new();
    };
    let mut scored: Vec<(Key, f32)> = idx
        .keys
        .iter()
        .enumerate()
        .map(|(i, k)| {
            (
                *k,
                textproc::dot_q8(&idx.data[i * idx.dim..(i + 1) * idx.dim], q),
            )
        })
        .filter(|(_, s)| *s >= SEMANTIC_MIN_SIM)
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(n);
    scored
}

// ------------------------------------------------------------ known apps

static APPS: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);

fn known_apps(conn: &Connection) -> Vec<String> {
    if let Ok(g) = APPS.lock() {
        if let Some((t, v)) = g.as_ref() {
            if t.elapsed() < Duration::from_secs(60) {
                return v.clone();
            }
        }
    }
    let v: Vec<String> = conn
        .prepare("SELECT DISTINCT app_name FROM screenshots WHERE app_name <> '' LIMIT 300")
        .and_then(|mut s| {
            let r: Vec<String> = s.query_map([], |r| r.get(0))?.flatten().collect();
            Ok(r)
        })
        .unwrap_or_default();
    if let Ok(mut g) = APPS.lock() {
        *g = Some((Instant::now(), v.clone()));
    }
    v
}

// ------------------------------------------------------------- loading

fn ts_of(conn: &Connection, k: Key) -> i64 {
    let sql = match k.0 {
        KIND_SCREEN => "SELECT created_at FROM screenshots WHERE id = ?1",
        KIND_AUDIO => "SELECT created_at FROM transcripts WHERE id = ?1",
        KIND_SUMMARY => "SELECT start_ts FROM summaries WHERE id = ?1",
        _ => "SELECT start_ts FROM sessions WHERE id = ?1",
    };
    conn.query_row(sql, [k.1], |r| r.get(0)).unwrap_or(0)
}

pub fn load_hit(conn: &Connection, k: Key, terms: &[String]) -> Option<Hit> {
    let mut h = Hit {
        kind: kind_name(k.0),
        id: k.1,
        ..Default::default()
    };
    match k.0 {
        KIND_SCREEN => {
            let (path, filename, ocr, ai, created, app, title, url): (
                String,
                String,
                Option<String>,
                Option<String>,
                i64,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = conn
                .query_row(
                    "SELECT path, filename, ocr_text, ai_description, created_at, app_name, window_title, url
                     FROM screenshots WHERE id = ?1",
                    [k.1],
                    |r| {
                        Ok((
                            r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
                            r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?,
                        ))
                    },
                )
                .ok()?;
            let (ocr, ai) = (ocr.unwrap_or_default(), ai.unwrap_or_default());
            h.path = path;
            h.filename = filename;
            h.extracted_text = if !ocr.is_empty() { ocr } else { ai };
            h.created_at = created;
            h.app = app.unwrap_or_default();
            h.title = title.unwrap_or_default();
            h.url = url.unwrap_or_default();
        }
        KIND_AUDIO => {
            let row: (String, i64, Option<String>, i64, Option<String>, Option<String>, i64, Option<String>, String, Option<String>) = conn
                .query_row(
                    "SELECT text, created_at, audio_path, end_ts, source, app_name, session_id, segs, status, error
                     FROM transcripts WHERE id = ?1",
                    [k.1],
                    |r| {
                        Ok((
                            r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
                            r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?,
                            r.get(8)?, r.get(9)?,
                        ))
                    },
                )
                .ok()?;
            h.extracted_text = row.0;
            h.created_at = row.1;
            h.path = row.2.unwrap_or_default();
            h.end_ts = row.3;
            h.source = row.4.unwrap_or_default();
            h.app = row.5.unwrap_or_default();
            h.session_id = row.6;
            h.segs = row.7.unwrap_or_default();
            h.status = row.8;
            h.error = row.9.unwrap_or_default();
        }
        KIND_SUMMARY => {
            let (period, text, s, e): (String, String, i64, i64) = conn
                .query_row(
                    "SELECT period, text, start_ts, end_ts FROM summaries WHERE id = ?1",
                    [k.1],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .ok()?;
            h.filename = period;
            h.extracted_text = text;
            h.created_at = s;
            h.end_ts = e;
        }
        _ => {
            let (title, text, s, e, app): (String, String, i64, i64, String) = conn
                .query_row(
                    "SELECT title, summary, start_ts, end_ts, app_name FROM sessions WHERE id = ?1",
                    [k.1],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .ok()?;
            h.title = title;
            h.extracted_text = text;
            h.created_at = s;
            h.end_ts = e;
            h.app = app;
            h.session_id = k.1;
        }
    }
    h.snippet = textproc::snippet_around(&h.extracted_text, terms, 220);
    Some(h)
}

// ------------------------------------------------------------ retrieval

pub struct Retrieval {
    pub hits: Vec<Hit>,
    pub topic: String,
    pub expanded: Vec<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub semantic: bool,
    pub took_ms: u64,
    /// true when the query was only a time phrase ("what did I do yesterday")
    pub time_only: bool,
}

fn spread<T: Clone>(v: &[T], n: usize) -> Vec<T> {
    if v.len() <= n || n == 0 {
        return v.to_vec();
    }
    (0..n).map(|i| v[i * v.len() / n].clone()).collect()
}

pub async fn retrieve(
    app: &tauri::AppHandle,
    query: &str,
    kinds: &[i64],
    limit: usize,
    use_ai: bool,
) -> Result<Retrieval, String> {
    let t0 = Instant::now();
    let query = query.trim();
    let spec = textproc::parse_time_range(query, chrono::Local::now());
    let mut terms = textproc::nl_keywords(&spec.cleaned);
    if terms.is_empty() {
        terms = spec
            .cleaned
            .split_whitespace()
            .map(textproc::fts_token)
            .filter(|t| t.chars().count() >= 2)
            .take(6)
            .collect();
    }
    let f = Filters {
        from: spec.from,
        to: spec.to,
        kinds: kinds.to_vec(),
    };
    let time_only = terms.is_empty() && spec.from.is_some();

    // The two slow, independent steps run together.
    let (qvec, expanded) = if use_ai && !terms.is_empty() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| e.to_string())?;
        let semantic_text = if spec.cleaned.trim().is_empty() {
            query.to_string()
        } else {
            spec.cleaned.clone()
        };
        let exp_q = terms.join(" ");
        tokio::join!(
            async {
                embed_text(&client, "search_query: ", &semantic_text)
                    .await
                    .ok()
            },
            llm::expand_query(app, &exp_q)
        )
    } else {
        (None, Vec::new())
    };
    let expanded: Vec<String> = expanded
        .into_iter()
        .filter(|e| !terms.contains(e))
        .collect();

    let conn = init_db(app).map_err(|e| e.to_string())?;
    let mut lists: Vec<(Vec<Key>, f32)> = Vec::new();

    if time_only {
        let all = recent_keys(&conn, &f, 400);
        lists.push((spread(&all, limit.max(12)), 1.0));
    } else {
        if let Some(m) = textproc::fts_match(&terms, false) {
            lists.push((fts_rank(&conn, &m, &f, 80), 1.2));
        }
        let mut wide = terms.clone();
        wide.extend(expanded.iter().cloned());
        if wide.len() > terms.len() || terms.len() > 1 {
            if let Some(m) = textproc::fts_match(&wide, true) {
                lists.push((fts_rank(&conn, &m, &f, 80), 0.8));
            }
        }
    }
    let semantic = qvec.is_some();
    if let Some(q) = &qvec {
        let mut v: Vec<Key> = Vec::new();
        for (k, _) in vec_top(&conn, q, 150) {
            if !f.kinds.contains(&k.0) {
                continue;
            }
            if f.from.is_some() || f.to.is_some() {
                let t = ts_of(&conn, k);
                if t < f.from.unwrap_or(0) || t > f.to.unwrap_or(i64::MAX) {
                    continue;
                }
            }
            v.push(k);
            if v.len() >= 60 {
                break;
            }
        }
        lists.push((v, 1.0));
    }
    if lists.iter().all(|(l, _)| l.is_empty()) && !terms.is_empty() {
        lists.push((like_fallback(&conn, &spec.cleaned, &f), 0.5));
    }

    let mut fused = textproc::rrf(&lists, RRF_K);

    // Boosts: mentioned app, and a mild preference for recent things.
    let now = chrono::Local::now().timestamp();
    let q_lower = query.to_lowercase();
    let apps: Vec<String> = known_apps(&conn)
        .into_iter()
        .map(|a| a.to_lowercase())
        .filter(|a| a.len() >= 3 && q_lower.contains(a.as_str()))
        .collect();
    let mut scored: Vec<(Key, f32)> = Vec::with_capacity(fused.len());
    for (k, s) in fused.drain(..) {
        let mut s = s;
        if !time_only {
            let age_days = ((now - ts_of(&conn, k)).max(0) as f32) / 86_400.0;
            s *= 1.0 + 0.15 * (-age_days / 14.0).exp();
        }
        scored.push((k, s));
    }
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut snippet_terms = terms.clone();
    snippet_terms.extend(expanded.iter().cloned());
    let mut hits: Vec<Hit> = Vec::new();
    for (k, s) in scored.into_iter().take(limit * 2) {
        if let Some(mut h) = load_hit(&conn, k, &snippet_terms) {
            if !apps.is_empty()
                && apps
                    .iter()
                    .any(|a| h.app.to_lowercase().contains(a.as_str()))
            {
                h.score = s * 1.25;
            } else {
                h.score = s;
            }
            hits.push(h);
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    if time_only {
        hits.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    }

    Ok(Retrieval {
        hits,
        topic: terms.join(" "),
        expanded,
        from: spec.from,
        to: spec.to,
        semantic,
        took_ms: t0.elapsed().as_millis() as u64,
        time_only,
    })
}

// ---------------------------------------------------------- commands

fn kinds_for_ui() -> Vec<i64> {
    vec![KIND_SCREEN, KIND_AUDIO]
}

/// Instant, no-AI results (keywords + time words). Empty query = newest items.
#[tauri::command]
pub fn search_all(app_handle: tauri::AppHandle, query: String) -> Result<Vec<Hit>, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let q = query.trim();
    let kinds = kinds_for_ui();
    if q.is_empty() {
        let f = Filters {
            from: None,
            to: None,
            kinds: kinds.clone(),
        };
        let screens = Filters {
            kinds: vec![KIND_SCREEN],
            ..f.clone()
        };
        let voices = Filters {
            kinds: vec![KIND_AUDIO],
            ..f
        };
        let mut out: Vec<Hit> = Vec::new();
        for k in recent_keys(&conn, &screens, 300)
            .into_iter()
            .chain(recent_keys(&conn, &voices, 100))
        {
            if let Some(h) = load_hit(&conn, k, &[]) {
                out.push(h);
            }
        }
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        return Ok(out);
    }

    let spec = textproc::parse_time_range(q, chrono::Local::now());
    let mut terms: Vec<String> = spec
        .cleaned
        .split_whitespace()
        .map(textproc::fts_token)
        .filter(|t| !t.is_empty())
        .take(8)
        .collect();
    let f = Filters {
        from: spec.from,
        to: spec.to,
        kinds,
    };
    if terms.is_empty() {
        return Ok(recent_keys(&conn, &f, 200)
            .into_iter()
            .filter_map(|k| load_hit(&conn, k, &[]))
            .collect());
    }
    let mut keys = textproc::fts_match(&terms, false)
        .map(|m| fts_rank(&conn, &m, &f, 200))
        .unwrap_or_default();
    if keys.is_empty() {
        keys = textproc::fts_match(&terms, true)
            .map(|m| fts_rank(&conn, &m, &f, 200))
            .unwrap_or_default();
    }
    if keys.is_empty() {
        keys = like_fallback(&conn, &spec.cleaned, &f);
    }
    Ok(keys
        .into_iter()
        .filter_map(|k| load_hit(&conn, k, &terms))
        .collect())
}

#[tauri::command]
pub async fn hybrid_search(
    app_handle: tauri::AppHandle,
    query: String,
) -> Result<SearchOut, String> {
    let ai_ok = license::has_access(&app_handle);
    let r = retrieve(&app_handle, &query, &kinds_for_ui(), 60, ai_ok).await?;
    Ok(SearchOut {
        hits: r.hits,
        topic: r.topic,
        expanded: r.expanded,
        from: r.from,
        to: r.to,
        took_ms: r.took_ms,
        semantic: r.semantic,
    })
}

// -------------------------------------------------------------- Ask Nery

pub(super) static ASK_CURRENT: AtomicU64 = AtomicU64::new(0);

#[tauri::command]
pub fn cancel_ask() {
    ASK_CURRENT.store(0, Ordering::SeqCst);
}

// quick lookup used by the UI when a source from Ask should be opened
#[tauri::command]
pub fn get_hit(app_handle: tauri::AppHandle, kind: String, id: i64) -> Result<Option<Hit>, String> {
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let k = match kind.as_str() {
        "screen" => KIND_SCREEN,
        "audio" => KIND_AUDIO,
        "summary" => KIND_SUMMARY,
        "meeting" => KIND_MEETING,
        _ => return Ok(None),
    };
    Ok(load_hit(&conn, (k, id), &[]))
}
