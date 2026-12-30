//! Pure helpers with no Tauri / SQLite dependency, so they are unit-testable:
//! query parsing, FTS query building, score fusion, URL/secret handling,
//! OCR-quality triage, image fingerprints, VAD features, activity maths.
#![allow(dead_code)]

use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike, Weekday};
use regex::Regex;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::OnceLock;

// ---------------------------------------------------------------- keywords

const FILLER: &[&str] = &[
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
    "doing",
    "worked",
    "working",
    "talking",
    "said",
    "say",
];

/// Meaningful lowercase words of a natural-language query (max 6, unique).
pub fn nl_keywords(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in query.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if w.chars().count() < 3 || FILLER.contains(&w) || out.iter().any(|x| x == w) {
            continue;
        }
        out.push(w.to_string());
        if out.len() >= 6 {
            break;
        }
    }
    out
}

// -------------------------------------------------------------- FTS5 query

/// Keeps letters/digits only, so user text can never inject FTS5 syntax.
pub fn fts_token(t: &str) -> String {
    t.chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

/// `"a" AND "b"*` (AND) or `"a" OR "b"*` (OR). The last token is a prefix match
/// so results update while typing.
pub fn fts_match(terms: &[String], or: bool) -> Option<String> {
    let toks: Vec<String> = terms
        .iter()
        .map(|t| fts_token(t))
        .filter(|t| !t.is_empty())
        .take(16)
        .collect();
    if toks.is_empty() {
        return None;
    }
    let last = toks.len() - 1;
    let parts: Vec<String> = toks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if i == last {
                format!("\"{t}\"*")
            } else {
                format!("\"{t}\"")
            }
        })
        .collect();
    Some(parts.join(if or { " OR " } else { " AND " }))
}

// ------------------------------------------------------------ score fusion

/// Reciprocal Rank Fusion. Each list is (ranked keys best-first, weight).
pub fn rrf<K: Hash + Eq + Clone>(lists: &[(Vec<K>, f32)], k: f32) -> Vec<(K, f32)> {
    let mut score: HashMap<K, f32> = HashMap::new();
    for (list, w) in lists {
        for (rank, key) in list.iter().enumerate() {
            *score.entry(key.clone()).or_insert(0.0) += w / (k + rank as f32 + 1.0);
        }
    }
    let mut v: Vec<(K, f32)> = score.into_iter().collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v
}

/// Quantise a normalised embedding to i8 (4x less RAM for the in-memory index).
pub fn q8(v: &[f32]) -> Vec<i8> {
    v.iter()
        .map(|x| (x.clamp(-1.0, 1.0) * 127.0).round() as i8)
        .collect()
}

pub fn dot_q8(a: &[i8], q: &[f32]) -> f32 {
    a.iter().zip(q).map(|(x, y)| *x as f32 * y).sum::<f32>() / 127.0
}

pub fn blob_to_f32(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

// -------------------------------------------------------------- time words

#[derive(Debug, Clone, PartialEq)]
pub struct TimeSpec {
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// the query with the time phrase removed
    pub cleaned: String,
}

fn day_start(d: DateTime<Local>) -> DateTime<Local> {
    d.date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|n| Local.from_local_datetime(&n).earliest())
        .unwrap_or(d)
}

fn at_hour(day: DateTime<Local>, h: i64) -> i64 {
    day_start(day).timestamp() + h * 3600
}

fn weekday_of(w: &str) -> Option<Weekday> {
    Some(match w {
        "monday" => Weekday::Mon,
        "tuesday" => Weekday::Tue,
        "wednesday" => Weekday::Wed,
        "thursday" => Weekday::Thu,
        "friday" => Weekday::Fri,
        "saturday" => Weekday::Sat,
        "sunday" => Weekday::Sun,
        _ => return None,
    })
}

/// Understands "today", "yesterday", "this morning", "yesterday afternoon", "last night",
/// "monday", "last week", "this week", "2 hours ago", "past hour", "earlier".
pub fn parse_time_range(query: &str, now: DateTime<Local>) -> TimeSpec {
    let lower = query.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let mut used = vec![false; words.len()];
    let norm = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    let w: Vec<String> = words.iter().map(|x| norm(x)).collect();

    let mut day: Option<DateTime<Local>> = None;
    let mut part: Option<(i64, i64)> = None; // hour range
    let mut span: Option<(i64, i64)> = None;

    let mut i = 0;
    while i < w.len() {
        let cur = w[i].as_str();
        let nxt = w.get(i + 1).map(|s| s.as_str()).unwrap_or("");
        match cur {
            "today" => {
                day = Some(now);
                used[i] = true;
            }
            "yesterday" => {
                day = Some(now - Duration::days(1));
                used[i] = true;
            }
            "earlier" => {
                span = Some((day_start(now).timestamp(), now.timestamp()));
                used[i] = true;
            }
            "tonight" => {
                day = Some(now);
                part = Some((18, 24));
                used[i] = true;
            }
            "morning" | "afternoon" | "evening" | "night" => {
                let prev = if i > 0 { w[i - 1].as_str() } else { "" };
                let r = match cur {
                    "morning" => (5, 12),
                    "afternoon" => (12, 18),
                    "evening" => (18, 24),
                    _ => (20, 29), // 20:00 -> 05:00 next day
                };
                part = Some(r);
                used[i] = true;
                if prev == "this" || prev == "last" {
                    used[i - 1] = true;
                    if prev == "last" && cur == "night" {
                        day = Some(now - Duration::days(1));
                    } else if day.is_none() {
                        day = Some(now);
                    }
                }
            }
            "past" | "last" if matches!(nxt, "hour" | "minute") => {
                let secs = if nxt == "hour" { 3600 } else { 60 };
                span = Some((now.timestamp() - secs, now.timestamp()));
                used[i] = true;
                used[i + 1] = true;
            }
            "last" | "past" | "this" if matches!(nxt, "week" | "month") => {
                let (a, b) = match (cur, nxt) {
                    ("this", "week") => (
                        day_start(
                            now - Duration::days(now.weekday().num_days_from_monday() as i64),
                        )
                        .timestamp(),
                        now.timestamp(),
                    ),
                    ("last", "week") => {
                        let mon = day_start(
                            now - Duration::days(now.weekday().num_days_from_monday() as i64),
                        );
                        ((mon - Duration::days(7)).timestamp(), mon.timestamp())
                    }
                    (_, "week") => ((now - Duration::days(7)).timestamp(), now.timestamp()),
                    (_, _) => ((now - Duration::days(30)).timestamp(), now.timestamp()),
                };
                span = Some((a, b));
                used[i] = true;
                used[i + 1] = true;
            }
            _ => {
                if let Some(wd) = weekday_of(cur) {
                    let mut d = now;
                    for _ in 0..7 {
                        if d.weekday() == wd {
                            break;
                        }
                        d = d - Duration::days(1);
                    }
                    day = Some(d);
                    used[i] = true;
                    if i > 0 && matches!(w[i - 1].as_str(), "on" | "last") {
                        used[i - 1] = true;
                    }
                } else if let (Ok(n), true) = (
                    cur.parse::<i64>(),
                    matches!(
                        nxt,
                        "minute" | "minutes" | "min" | "mins" | "hour" | "hours" | "day" | "days"
                    ) && w.get(i + 2).map(|s| s.as_str()) == Some("ago"),
                ) {
                    let unit = if nxt.starts_with("min") {
                        60
                    } else if nxt.starts_with("hour") {
                        3600
                    } else {
                        86_400
                    };
                    let centre = now.timestamp() - n.clamp(0, 3650) * unit;
                    let pad = unit.max(600) / 2 + 300;
                    span = Some((centre - pad, centre + pad));
                    used[i] = true;
                    used[i + 1] = true;
                    used[i + 2] = true;
                }
            }
        }
        i += 1;
    }

    let (from, to) = if let Some(s) = span {
        (Some(s.0), Some(s.1))
    } else if let Some(d) = day {
        match part {
            Some((a, b)) => (Some(at_hour(d, a)), Some(at_hour(d, b))),
            None => (
                Some(day_start(d).timestamp()),
                Some(day_start(d).timestamp() + 86_400),
            ),
        }
    } else if let Some((a, b)) = part {
        (Some(at_hour(now, a)), Some(at_hour(now, b)))
    } else {
        (None, None)
    };

    let cleaned = words
        .iter()
        .enumerate()
        .filter(|(i, _)| !used[*i])
        .map(|(_, w)| *w)
        .collect::<Vec<_>>()
        .join(" ");
    TimeSpec { from, to, cleaned }
}

pub fn hour_floor(ts: i64) -> i64 {
    let d = Local
        .timestamp_opt(ts, 0)
        .earliest()
        .unwrap_or_else(Local::now);
    d.date_naive()
        .and_hms_opt(d.hour(), 0, 0)
        .and_then(|n| Local.from_local_datetime(&n).earliest())
        .map(|x| x.timestamp())
        .unwrap_or(ts - ts.rem_euclid(3600))
}

pub fn day_floor(ts: i64) -> i64 {
    let d = Local
        .timestamp_opt(ts, 0)
        .earliest()
        .unwrap_or_else(Local::now);
    day_start(d).timestamp()
}

// --------------------------------------------------------------- app / url

pub fn is_browser(app: &str) -> bool {
    let a = app.to_lowercase();
    [
        "chrome", "msedge", "edge", "firefox", "brave", "opera", "vivaldi", "arc", "safari",
    ]
    .iter()
    .any(|b| a.contains(b))
}

pub fn is_meeting_app(app: &str, title: &str) -> bool {
    let a = app.to_lowercase();
    let t = title.to_lowercase();
    ["zoom", "teams", "webex", "skype", "whereby", "gotomeeting"]
        .iter()
        .any(|m| a.contains(m))
        || ((a.contains("slack") || a.contains("discord"))
            && (t.contains("huddle") || t.contains("call")))
        || t.contains("meet.google.com")
        || t.starts_with("meet -")
        || t.contains("google meet")
}

/// Friendly app name: `chrome.exe` -> `chrome`.
pub fn clean_app(app: &str) -> String {
    let a = app.trim();
    a.strip_suffix(".exe")
        .or_else(|| a.strip_suffix(".EXE"))
        .unwrap_or(a)
        .chars()
        .take(80)
        .collect()
}

/// Keeps `host/path` only: no scheme credentials, query string or fragment
/// (those often carry tokens and session ids).
pub fn sanitize_url(s: &str) -> Option<String> {
    let mut u = s.trim();
    for p in ["https://", "http://"] {
        if let Some(r) = u.strip_prefix(p) {
            u = r;
        }
    }
    let u = u.split(['?', '#']).next().unwrap_or("");
    let u = u.rsplit_once('@').map(|(_, r)| r).unwrap_or(u); // drop user:pass@
    let host = u.split('/').next().unwrap_or("");
    if host.is_empty()
        || !host.contains('.')
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':')
    {
        return None;
    }
    Some(u.trim_end_matches('/').chars().take(200).collect())
}

const TLDS: &[&str] = &[
    "com", "org", "net", "io", "dev", "app", "ai", "co", "edu", "gov", "me", "tv", "ph", "us",
    "uk", "de", "fr", "jp", "info", "xyz", "tech", "cloud", "gg", "so", "sh",
];

/// Best-effort page address read from the OCR text of a browser window (address bar).
pub fn url_hint_from_text(app: &str, text: &str) -> Option<String> {
    if !is_browser(app) {
        return None;
    }
    let head: String = text.chars().take(1500).collect();
    for tok in head.split_whitespace() {
        let t = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '/');
        let host = t
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or("");
        let tld = host.rsplit('.').next().unwrap_or("");
        if host.matches('.').count() >= 1 && TLDS.contains(&tld.to_lowercase().as_str()) {
            if let Some(u) = sanitize_url(t) {
                return Some(u);
            }
        }
    }
    None
}

// ---------------------------------------------------------------- redaction

fn patterns() -> &'static Vec<(Regex, &'static str)> {
    static P: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    P.get_or_init(|| {
        let mk = |p: &str, r: &'static str| (Regex::new(p).expect("regex"), r);
        vec![
            mk(
                r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(-----END [A-Z ]*PRIVATE KEY-----|$)",
                "[redacted key]",
            ),
            mk(r"\bAKIA[0-9A-Z]{16}\b", "[redacted key]"),
            mk(r"\bgh[pousr]_[A-Za-z0-9]{30,}\b", "[redacted token]"),
            mk(r"\bsk-[A-Za-z0-9_\-]{20,}\b", "[redacted key]"),
            mk(
                r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\b",
                "[redacted token]",
            ),
            mk(r"(?i)\bbearer\s+[A-Za-z0-9._\-]{20,}", "Bearer [redacted]"),
            mk(
                r"(?i)\b(pass(?:word|wd)?|secret|api[_\- ]?key|token)(\s*[:=]\s*)\S{6,}",
                "${1}${2}[redacted]",
            ),
        ]
    })
}

fn luhn(digits: &str) -> bool {
    let d: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    if d.len() < 13 || d.len() > 19 {
        return false;
    }
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &x)| {
            if i % 2 == 1 {
                let y = x * 2;
                if y > 9 { y - 9 } else { y }
            } else {
                x
            }
        })
        .sum();
    sum % 10 == 0
}

/// Masks API keys, tokens, private keys, "password: ..." values and card numbers
/// before text is stored or indexed.
pub fn redact(text: &str) -> String {
    let mut s = text.to_string();
    for (re, rep) in patterns() {
        s = re.replace_all(&s, *rep).into_owned();
    }
    static CARD: OnceLock<Regex> = OnceLock::new();
    let card = CARD.get_or_init(|| Regex::new(r"\b(?:\d[ \-]?){13,19}\b").expect("regex"));
    card.replace_all(&s, |c: &regex::Captures| {
        if luhn(&c[0]) {
            "[redacted card]".to_string()
        } else {
            c[0].to_string()
        }
    })
    .into_owned()
}

// ------------------------------------------------------------ OCR triage

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    None,
    Poor,
    Good,
}

impl Quality {
    pub fn as_str(self) -> &'static str {
        match self {
            Quality::None => "none",
            Quality::Poor => "poor",
            Quality::Good => "good",
        }
    }
}

pub fn ocr_quality(text: &str) -> Quality {
    let non_ws: usize = text.chars().filter(|c| !c.is_whitespace()).count();
    if non_ws < 12 {
        return Quality::None;
    }
    let alnum = text.chars().filter(|c| c.is_alphanumeric()).count();
    let ratio = alnum as f32 / non_ws as f32;
    let real_words = text
        .split_whitespace()
        .filter(|w| {
            let n = w.chars().count();
            let letters = w.chars().filter(|c| c.is_alphabetic()).count();
            n >= 3 && letters * 10 >= n * 7
        })
        .count();
    if real_words >= 6 && ratio >= 0.55 {
        Quality::Good
    } else if real_words >= 2 {
        Quality::Poor
    } else {
        Quality::None
    }
}

/// Flat or black frames (locked screen, blank monitor) are not worth a vision pass.
pub fn is_blank_frame(gray: &[u8]) -> bool {
    if gray.is_empty() {
        return true;
    }
    let n = gray.len() as f32;
    let mean = gray.iter().map(|&p| p as f32).sum::<f32>() / n;
    let var = gray.iter().map(|&p| (p as f32 - mean).powi(2)).sum::<f32>() / n;
    var.sqrt() < 6.0
}

/// Difference hash of a 9x8 greyscale thumbnail.
pub fn dhash(gray9x8: &[u8]) -> u64 {
    let mut h = 0u64;
    if gray9x8.len() < 72 {
        return h;
    }
    for y in 0..8 {
        for x in 0..8 {
            h <<= 1;
            if gray9x8[y * 9 + x] > gray9x8[y * 9 + x + 1] {
                h |= 1;
            }
        }
    }
    h
}

pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

// ------------------------------------------------------------------ VAD

/// (rms, zero-crossing rate) of one frame.
pub fn frame_features(f: &[f32]) -> (f32, f32) {
    if f.len() < 2 {
        return (0.0, 0.0);
    }
    let rms = (f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32).sqrt();
    let zc = f
        .windows(2)
        .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
        .count();
    (rms, zc as f32 / (f.len() - 1) as f32)
}

/// Speech is louder than the noise floor AND not hiss-like. Fans, rain and static
/// have a very high zero-crossing rate; voiced speech sits well below it.
pub fn is_speech_frame(rms: f32, zcr: f32, threshold: f32) -> bool {
    rms > threshold && zcr < 0.42
}

// ------------------------------------------------------------- activity

/// Seconds per app: the gap to the next capture is credited to the earlier one (capped).
pub fn app_durations(rows: &[(i64, String)], cap: i64, tail: i64) -> Vec<(String, i64)> {
    let mut acc: HashMap<String, i64> = HashMap::new();
    for (i, (ts, app)) in rows.iter().enumerate() {
        if app.is_empty() {
            continue;
        }
        let gap = rows.get(i + 1).map(|n| n.0 - ts).unwrap_or(tail);
        *acc.entry(app.clone()).or_insert(0) += gap.clamp(0, cap);
    }
    let mut v: Vec<(String, i64)> = acc.into_iter().filter(|(_, s)| *s > 0).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

pub fn fmt_dur(secs: i64) -> String {
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}m", (secs / 60).max(1))
    }
}

// --------------------------------------------------------------- snippets

pub fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n).collect();
        t.push('…');
        t
    }
}

/// A window of text around the first matching term (falls back to the start).
pub fn snippet_around(text: &str, terms: &[String], width: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = flat.to_lowercase();
    let pos = terms
        .iter()
        .filter(|t| !t.is_empty())
        .filter_map(|t| lower.find(t.as_str()))
        .min();
    let chars: Vec<char> = flat.chars().collect();
    match pos {
        Some(byte) if lower.len() == flat.len() => {
            let ci = flat[..byte].chars().count();
            let start = ci.saturating_sub(width / 3);
            let end = (start + width).min(chars.len());
            let mut s: String = chars[start..end].iter().collect();
            if start > 0 {
                s.insert(0, '…');
            }
            if end < chars.len() {
                s.push('…');
            }
            s
        }
        _ => truncate_chars(&flat, width),
    }
}

// -------------------------------------------------- LLM expansion parsing

/// Pulls search terms out of a small model's (possibly messy) JSON answer.
pub fn parse_expansion(raw: &str) -> Vec<String> {
    let (Some(a), Some(b)) = (raw.find('{'), raw.rfind('}')) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw[a..=b]) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for key in ["keywords", "synonyms", "related"] {
        if let Some(arr) = v[key].as_array() {
            for x in arr.iter().filter_map(|x| x.as_str()) {
                for w in x.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
                    if w.chars().count() >= 3 && !FILLER.contains(&w) && !out.iter().any(|o| o == w)
                    {
                        out.push(w.to_string());
                    }
                }
            }
        }
    }
    out.truncate(12);
    out
}

// ------------------------------------------------------------ sessions

pub const SESSION_GAP_SECS: i64 = 180;

pub fn continues_session(prev_end: i64, new_start: i64, same_source: bool) -> bool {
    same_source && new_start - prev_end <= SESSION_GAP_SECS
}

pub fn session_title(app: &str, is_meeting: bool, start: i64) -> String {
    let t = Local
        .timestamp_opt(start, 0)
        .earliest()
        .map(|d| d.format("%H:%M").to_string())
        .unwrap_or_default();
    let kind = if is_meeting {
        "Meeting"
    } else {
        "Conversation"
    };
    if app.is_empty() {
        format!("{kind} at {t}")
    } else {
        format!("{kind} in {app} at {t}")
    }
}

// ------------------------------------------------------------------ WAV

pub const WAV_RATE: u32 = 16_000;

/// 16 kHz / mono / 16-bit PCM file bytes (the only format Nery writes).
pub fn wav_encode(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + samples.len() * 2);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&WAV_RATE.to_le_bytes());
    b.extend_from_slice(&(WAV_RATE * 2).to_le_bytes()); // byte rate
    b.extend_from_slice(&2u16.to_le_bytes()); // block align
    b.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

/// Reads back what `wav_encode` wrote. Strict on purpose: the bytes come from a file
/// on disk, so the format is checked and the size is capped before anything is decoded.
pub fn wav_decode(b: &[u8], max_samples: usize) -> Result<Vec<f32>, String> {
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut p = 12usize;
    let mut fmt_ok = false;
    while p.checked_add(8).map(|e| e <= b.len()).unwrap_or(false) {
        let id = &b[p..p + 4];
        let size = u32_at(p + 4) as usize;
        let body = p + 8;
        if id == b"fmt " {
            if size < 16 || body + 16 > b.len() {
                return Err("bad WAV header".into());
            }
            fmt_ok = u16_at(body) == 1
                && u16_at(body + 2) == 1
                && u32_at(body + 4) == WAV_RATE
                && u16_at(body + 14) == 16;
            if !fmt_ok {
                return Err("unsupported audio format".into());
            }
        } else if id == b"data" {
            if !fmt_ok {
                return Err("bad WAV header".into());
            }
            let end = body.saturating_add(size).min(b.len());
            let data = &b[body..end];
            if data.len() / 2 > max_samples {
                return Err("audio clip is too long".into());
            }
            return Ok(data
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / i16::MAX as f32)
                .collect());
        }
        p = match body.checked_add(size).and_then(|e| e.checked_add(size & 1)) {
            Some(n) => n,
            None => break,
        };
    }
    Err("no audio data in file".into())
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, 30, 0).unwrap()
    }

    #[test]
    fn keywords_drop_filler() {
        assert_eq!(
            nl_keywords("the article about solar panels I read"),
            vec!["solar", "panels"]
        );
    }

    #[test]
    fn fts_is_injection_safe() {
        let q = fts_match(&["a\" OR 1=1 --".into(), "solar".into()], false).unwrap();
        assert_eq!(q, "\"aor11\" AND \"solar\"*");
        assert!(fts_match(&["!!!".into()], true).is_none());
    }

    #[test]
    fn rrf_prefers_agreement() {
        let r = rrf(&[(vec![1, 2, 3], 1.0), (vec![2, 3, 9], 1.0)], 60.0);
        assert_eq!(r[0].0, 2);
    }

    #[test]
    fn time_yesterday_afternoon() {
        let now = at(2026, 12, 18, 10);
        let t = parse_time_range("budget sheet yesterday afternoon", now);
        assert_eq!(t.cleaned, "budget sheet");
        let (f, to) = (t.from.unwrap(), t.to.unwrap());
        assert_eq!(to - f, 6 * 3600);
        assert_eq!(
            Local.timestamp_opt(f, 0).unwrap().date_naive(),
            (now - Duration::days(1)).date_naive()
        );
    }

    #[test]
    fn time_ago_and_none() {
        let now = at(2026, 12, 18, 10);
        let t = parse_time_range("zoom call 2 hours ago", now);
        assert_eq!(t.cleaned, "zoom call");
        assert!(t.from.unwrap() < now.timestamp() - 3600);
        let n = parse_time_range("solar panels", now);
        assert!(n.from.is_none() && n.cleaned == "solar panels");
    }

    #[test]
    fn urls() {
        assert_eq!(
            sanitize_url("https://user:pw@github.com/a/b?token=abc#x").as_deref(),
            Some("github.com/a/b")
        );
        assert!(sanitize_url("not a url").is_none());
        assert_eq!(
            url_hint_from_text("chrome.exe", "Tab  github.com/juralle/nery  Search").as_deref(),
            Some("github.com/juralle/nery")
        );
        assert!(url_hint_from_text("Code.exe", "github.com/x").is_none());
        assert!(url_hint_from_text("chrome", "see main.rs and index.js").is_none());
    }

    #[test]
    fn redaction() {
        let s = redact(
            "password: hunter22x key sk-abcdefghijklmnopqrstuv card 4111 1111 1111 1111 ok 1234 5678",
        );
        assert!(!s.contains("hunter22x") && !s.contains("sk-abc") && !s.contains("4111"));
        assert!(s.contains("1234 5678"));
        assert!(
            redact("-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----")
                .contains("[redacted key]")
        );
    }

    #[test]
    fn ocr_triage() {
        assert_eq!(ocr_quality("ok"), Quality::None);
        assert_eq!(
            ocr_quality("The quick brown fox jumps over the lazy dog today"),
            Quality::Good
        );
        assert_eq!(
            ocr_quality("Settings ~~ |||| ### ;;; Home /// \\\\\\ ..."),
            Quality::Poor
        );
        assert!(is_blank_frame(&vec![0u8; 100]));
        let noisy: Vec<u8> = (0..100).map(|i| (i * 7 % 255) as u8).collect();
        assert!(!is_blank_frame(&noisy));
    }

    #[test]
    fn vad_rejects_hiss() {
        let sr = 16_000.0f32;
        let voice: Vec<f32> = (0..480)
            .map(|i| 0.1 * (2.0 * std::f32::consts::PI * 180.0 * i as f32 / sr).sin())
            .collect();
        let mut x = 12345u32;
        let hiss: Vec<f32> = (0..480)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                ((x >> 8) as f32 / 8_388_608.0 - 1.0) * 0.1
            })
            .collect();
        let (r1, z1) = frame_features(&voice);
        let (r2, z2) = frame_features(&hiss);
        assert!(is_speech_frame(r1, z1, 0.01));
        assert!(!is_speech_frame(r2, z2, 0.01));
    }

    #[test]
    fn durations_and_snippet() {
        let rows = vec![
            (0, "a".to_string()),
            (30, "b".to_string()),
            (1000, "a".to_string()),
        ];
        let d = app_durations(&rows, 60, 10);
        assert_eq!(d[0], ("b".to_string(), 60));
        assert_eq!(d[1], ("a".to_string(), 40));
        let s = snippet_around(
            &("x ".repeat(200) + " solar panel end"),
            &["solar".into()],
            40,
        );
        assert!(s.contains("solar"));
    }

    #[test]
    fn expansion_parse() {
        let v = parse_expansion(
            "sure! {\"keywords\":[\"solar panel\"],\"synonyms\":[\"photovoltaic\",\"the\"]} done",
        );
        assert_eq!(v, vec!["solar", "panel", "photovoltaic"]);
        assert!(parse_expansion("no json").is_empty());
    }

    #[test]
    fn sessions() {
        assert!(continues_session(100, 250, true));
        assert!(!continues_session(100, 500, true));
        assert!(!continues_session(100, 120, false));
        assert_eq!(dhash(&[0u8; 72]), 0);
        assert!(hour_floor(1_800_000_123) <= 1_800_000_123);
    }

    #[test]
    fn wav_round_trip_and_limits() {
        let x: Vec<f32> = (0..1600).map(|i| (i as f32 / 100.0).sin() * 0.5).collect();
        let b = wav_encode(&x);
        let y = wav_decode(&b, 100_000).unwrap();
        assert_eq!(y.len(), x.len());
        assert!(x.iter().zip(&y).all(|(a, b)| (a - b).abs() < 1e-3));
        assert!(wav_decode(&b, 100).is_err(), "size cap");
        assert!(wav_decode(&b[..30], 100_000).is_err(), "truncated header");
        assert!(wav_decode(b"hello world, definitely not a wav file at all....", 10).is_err());
        let mut bad = b.clone();
        bad[24] = 0x44; // wrong sample rate
        assert!(wav_decode(&bad, 100_000).is_err());
        // a lying data size must not read past the buffer
        let mut lie = b.clone();
        lie[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(wav_decode(&lie, 100_000).unwrap().len(), x.len());
    }
}
