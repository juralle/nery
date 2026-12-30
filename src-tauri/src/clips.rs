//! Life of a captured speech clip.
//!
//!   VAD cuts a segment -> WAV saved -> row inserted as `transcribing` -> `transcript-created`
//!   -> one background worker runs Whisper -> row becomes `done` (or `failed`) -> `transcript-updated`.
//!
//! The worker only ever receives a row id. Audio is re-read from disk, so nothing is lost if
//! the app closes or crashes: on the next launch `recover` re-queues whatever was left open.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tauri::Emitter;

use super::schema::KIND_AUDIO;
use super::search::load_hit;
use super::{
    OUR_WINDOWS, captures_dir, current_window, init_db, license, llm, require_window, summary,
    textproc,
};

/// (start_ms, end_ms, text) pieces relative to the start of the clip.
pub type Seg = (i64, i64, String);

/// The speech-to-text engine (Whisper in the app, a stub in tests).
pub trait Engine {
    /// Load the model now so the first clip does not wait for it.
    fn warm(&mut self, app: &tauri::AppHandle) -> Result<(), String>;
    fn transcribe(
        &mut self,
        app: &tauri::AppHandle,
        audio: &[f32],
    ) -> Result<(String, Vec<Seg>), String>;
    /// Nothing queued for a while: free the model's memory.
    fn idle(&mut self);
}

/// A clip that crashed or failed Whisper this many times stops being retried automatically.
const MAX_AUTO_ATTEMPTS: i64 = 2;
/// Longest clip we will decode (the VAD caps segments near 27 s).
const MAX_CLIP_SAMPLES: usize = 90 * textproc::WAV_RATE as usize;
const IDLE_UNLOAD: Duration = Duration::from_secs(300);
const BEHIND_AT: usize = 6;

enum Msg {
    Job(i64),
    Warm,
}

static QUEUE: Mutex<Option<mpsc::Sender<Msg>>> = Mutex::new(None);
static WAITING: AtomicUsize = AtomicUsize::new(0);
static CLIP_N: AtomicU64 = AtomicU64::new(0);
static LAST_BEHIND_WARN: Mutex<Option<Instant>> = Mutex::new(None);

// ------------------------------------------------------------------ paths

fn audio_root(app: &tauri::AppHandle) -> PathBuf {
    captures_dir(app).join("audio")
}

fn pending_dir(app: &tauri::AppHandle) -> PathBuf {
    audio_root(app).join("pending")
}

/// The clip's file, but only if it really is a .wav inside Nery's own audio folder.
/// Database text is never trusted as a path to read or delete.
fn own_clip(app: &tauri::AppHandle, path: &str) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    let root = std::fs::canonicalize(audio_root(app)).ok()?;
    let p = std::fs::canonicalize(path).ok()?;
    let wav = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false);
    (p.starts_with(&root) && wav).then_some(p)
}

fn is_pending(app: &tauri::AppHandle, file: &Path) -> bool {
    std::fs::canonicalize(pending_dir(app))
        .map(|d| file.starts_with(d))
        .unwrap_or(false)
}

fn remove_clip(app: &tauri::AppHandle, path: &str) {
    if let Some(p) = own_clip(app, path) {
        let _ = std::fs::remove_file(p);
    }
}

// ------------------------------------------------------------------ events

fn emit_row(app: &tauri::AppHandle, conn: &Connection, id: i64, event: &str) {
    if let Some(h) = load_hit(conn, (KIND_AUDIO, id), &[]) {
        let _ = app.emit(event, h);
    }
}

/// Error text shown in the UI: one line, bounded, no control characters.
fn tidy_error(e: &str) -> String {
    let one: String = e
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    textproc::truncate_chars(one.trim(), 200)
}

// --------------------------------------------------------------- creating

/// Saves the clip, inserts a `transcribing` row, tells the UI and queues the job.
/// `samples` are 16 kHz mono and already cleaned up. Returns the new row id.
pub fn create_clip(
    app: &tauri::AppHandle,
    samples: &[f32],
    start_ts: i64,
    end_ts: i64,
    source: &str,
    keep_clip: bool,
) -> Result<i64, String> {
    // With "Keep audio clips" off the file lives in `pending` and is deleted once transcribed.
    let dir = if keep_clip {
        audio_root(app).join(chrono::Local::now().format("%Y-%m-%d").to_string())
    } else {
        pending_dir(app)
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create the audio folder: {e}"))?;
    let n = CLIP_N.fetch_add(1, Ordering::Relaxed);
    let file = dir.join(format!("audio_{start_ts}_{n}.wav"));
    std::fs::write(&file, textproc::wav_encode(samples))
        .map_err(|e| format!("could not save the audio clip: {e}"))?;
    let path = file.to_string_lossy().to_string();

    // What was in focus while this was said (meeting app, browser tab, ...).
    let (app_name, title) = match current_window() {
        Some(w) if w.app != "(private)" => (w.app, w.title),
        _ => (String::new(), String::new()),
    };

    let id = (|| -> Result<i64, String> {
        let conn = init_db(app).map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO transcripts (text, created_at, audio_path, end_ts, source, app_name, segs, status, error, attempts)
             VALUES ('', ?1, ?2, ?3, ?4, ?5, '', 'transcribing', '', 0)",
            rusqlite::params![start_ts, &path, end_ts, source, &app_name],
        )
        .map_err(|e| e.to_string())?;
        let tid = conn.last_insert_rowid();
        // Same grouping as before: a pause under 3 minutes keeps the same session.
        // The word count is added once the text exists.
        let sid = summary::assign_session(&conn, start_ts, end_ts, source, &app_name, &title, 0);
        let _ = conn.execute(
            "UPDATE transcripts SET session_id = ?1 WHERE id = ?2",
            rusqlite::params![sid, tid],
        );
        emit_row(app, &conn, tid, "transcript-created");
        Ok(tid)
    })();
    match id {
        Ok(tid) => {
            enqueue(app, Msg::Job(tid));
            Ok(tid)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            Err(e)
        }
    }
}

// ------------------------------------------------------------------ queue

fn spawn_worker(app: &tauri::AppHandle) -> mpsc::Sender<Msg> {
    let (tx, rx) = mpsc::channel::<Msg>();
    let app = app.clone();
    std::thread::spawn(move || worker(app, rx));
    tx
}

fn enqueue(app: &tauri::AppHandle, msg: Msg) {
    let is_job = matches!(msg, Msg::Job(_));
    let mut g = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(spawn_worker(app));
    }
    let mut msg = Some(msg);
    // a dead worker is replaced once, then the job is sent again
    for _ in 0..2 {
        let Some(tx) = g.as_ref() else { break };
        match tx.send(msg.take().unwrap_or(Msg::Warm)) {
            Ok(()) => {
                if is_job {
                    let waiting = WAITING.fetch_add(1, Ordering::SeqCst) + 1;
                    if waiting > BEHIND_AT {
                        warn_behind(app);
                    }
                }
                return;
            }
            Err(mpsc::SendError(m)) => {
                msg = Some(m);
                *g = Some(spawn_worker(app));
            }
        }
    }
}

fn warn_behind(app: &tauri::AppHandle) {
    let mut last = LAST_BEHIND_WARN.lock().unwrap_or_else(|e| e.into_inner());
    if last
        .map(|t| t.elapsed() > Duration::from_secs(60))
        .unwrap_or(true)
    {
        *last = Some(Instant::now());
        let _ = app.emit(
            "audio-warning",
            "Transcription is behind. Your clips are saved and will be transcribed in order. A faster speech model in Settings helps.",
        );
    }
}

/// Loads the speech model in the background (call when audio capture starts).
pub fn warm(app: &tauri::AppHandle) {
    enqueue(app, Msg::Warm);
}

fn worker(app: tauri::AppHandle, rx: mpsc::Receiver<Msg>) {
    let mut engine = super::audio::new_engine();
    loop {
        match rx.recv_timeout(IDLE_UNLOAD) {
            Ok(Msg::Warm) => {
                if let Err(e) = engine.warm(&app) {
                    let _ = app.emit("audio-warning", tidy_error(&e));
                }
            }
            Ok(Msg::Job(id)) => {
                let _ = WAITING.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    Some(n.saturating_sub(1))
                });
                process(&app, engine.as_mut(), id);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                engine.idle();
                // a temp clip that was still open in the player when it was transcribed
                // (Windows cannot delete open files) is removed here
                if let Ok(conn) = init_db(&app) {
                    sweep_pending(&app, &conn);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

// ------------------------------------------------------------- processing

fn process(app: &tauri::AppHandle, engine: &mut dyn Engine, id: i64) {
    let Ok(conn) = init_db(app) else { return };
    let row: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT COALESCE(audio_path, ''), status, COALESCE(session_id, 0) FROM transcripts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    // deleted while waiting, or already handled: nothing to do
    let Some((path, status, sid)) = row else {
        return;
    };
    if status != "transcribing" {
        return;
    }
    let _ = conn.execute(
        "UPDATE transcripts SET attempts = COALESCE(attempts, 0) + 1 WHERE id = ?1",
        [id],
    );

    let Some(file) = own_clip(app, &path) else {
        fail(
            app,
            &conn,
            id,
            "The audio clip is missing, so it cannot be transcribed.",
        );
        return;
    };
    let samples = match std::fs::read(&file)
        .map_err(|e| format!("could not read the audio clip: {e}"))
        .and_then(|b| textproc::wav_decode(&b, MAX_CLIP_SAMPLES))
    {
        Ok(s) => s,
        Err(e) => {
            fail(app, &conn, id, &e);
            return;
        }
    };

    match engine.transcribe(app, &samples) {
        Ok((text, segs)) if !text.trim().is_empty() => {
            finish(app, &conn, id, sid, &file, text, segs)
        }
        Ok(_) => discard(app, &conn, id, sid, &file),
        Err(e) => fail(app, &conn, id, &e),
    }
}

fn finish(
    app: &tauri::AppHandle,
    conn: &Connection,
    id: i64,
    sid: i64,
    file: &Path,
    text: String,
    segs: Vec<Seg>,
) {
    // secrets are masked before the text is stored or indexed
    let (text, segs) = if llm::redact_enabled(app) {
        (
            textproc::redact(&text),
            segs.into_iter()
                .map(|(a, b, t)| (a, b, textproc::redact(&t)))
                .collect(),
        )
    } else {
        (text, segs)
    };
    let words = text.split_whitespace().count() as i64;
    let segs_json = serde_json::to_string(&segs).unwrap_or_default();

    // a temporary clip (Keep audio clips off) is deleted now that it has been transcribed
    let temp = is_pending(app, file);
    let changed = conn
        .execute(
            "UPDATE transcripts SET text = ?1, segs = ?2, status = 'done', error = '',
                    audio_path = CASE WHEN ?3 = 1 THEN '' ELSE audio_path END
             WHERE id = ?4 AND status = 'transcribing'",
            rusqlite::params![&text, &segs_json, temp as i64, id],
        )
        .unwrap_or(0);
    if temp {
        let _ = std::fs::remove_file(file);
    }
    if changed == 0 {
        return; // the row was deleted while Whisper was running
    }
    let _ = conn.execute("DELETE FROM vec WHERE kind = 1 AND ref_id = ?1", [id]);
    if sid > 0 {
        // a session that was waiting to be given up on becomes summarisable again
        let _ = conn.execute(
            "UPDATE sessions SET word_count = word_count + ?1,
                    summary_state = CASE WHEN summary_state = 2 AND word_count + ?1 >= 40 THEN 0 ELSE summary_state END
             WHERE id = ?2",
            rusqlite::params![words, sid],
        );
    }
    emit_row(app, conn, id, "transcript-updated");
}

/// Whisper heard no speech (silence, music, a known hallucination): the clip is dropped, as
/// before this change, and the placeholder disappears from the UI.
fn discard(app: &tauri::AppHandle, conn: &Connection, id: i64, sid: i64, file: &Path) {
    let _ = std::fs::remove_file(file);
    let _ = conn.execute(
        "DELETE FROM transcripts WHERE id = ?1 AND status = 'transcribing'",
        [id],
    );
    let _ = conn.execute("DELETE FROM vec WHERE kind = 1 AND ref_id = ?1", [id]);
    if sid > 0 {
        let _ = conn.execute(
            "UPDATE sessions SET seg_count = MAX(0, seg_count - 1) WHERE id = ?1",
            [sid],
        );
        let _ = conn.execute(
            "DELETE FROM sessions WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM transcripts WHERE session_id = ?1)",
            [sid],
        );
    }
    let _ = app.emit("transcript-removed", serde_json::json!({ "id": id }));
}

/// The clip stays on disk so Retry still works, even when "Keep audio clips" is off.
fn fail(app: &tauri::AppHandle, conn: &Connection, id: i64, error: &str) {
    let msg = tidy_error(error);
    let changed = conn
        .execute(
            "UPDATE transcripts SET status = 'failed', error = ?1 WHERE id = ?2 AND status = 'transcribing'",
            rusqlite::params![&msg, id],
        )
        .unwrap_or(0);
    if changed > 0 {
        emit_row(app, conn, id, "transcript-updated");
    }
}

// --------------------------------------------------------------- recovery

/// Run once after launch: re-queue clips left `transcribing` by a close or crash.
pub fn recover(app: &tauri::AppHandle) {
    let Ok(conn) = init_db(app) else { return };
    let rows: Vec<(i64, String, i64)> = conn
        .prepare(
            "SELECT id, COALESCE(audio_path, ''), COALESCE(attempts, 0) FROM transcripts
             WHERE status = 'transcribing' ORDER BY created_at",
        )
        .and_then(|mut s| {
            let r: Vec<(i64, String, i64)> = s
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .flatten()
                .collect();
            Ok(r)
        })
        .unwrap_or_default();
    for (id, path, attempts) in rows {
        if own_clip(app, &path).is_none() {
            fail(
                app,
                &conn,
                id,
                "The audio clip is missing, so it cannot be transcribed.",
            );
        } else if attempts >= MAX_AUTO_ATTEMPTS {
            // it was in progress when Nery stopped more than once: do not loop on a bad clip
            fail(
                app,
                &conn,
                id,
                "Transcription was interrupted repeatedly. Press Retry to try again.",
            );
        } else {
            enqueue(app, Msg::Job(id));
        }
    }
    sweep_pending(app, &conn);
}

/// Deletes temporary clips that no row points to any more (older than 10 minutes).
fn sweep_pending(app: &tauri::AppHandle, conn: &Connection) {
    let Ok(dir) = std::fs::read_dir(pending_dir(app)) else {
        return;
    };
    let used: Vec<std::ffi::OsString> = conn
        .prepare("SELECT audio_path FROM transcripts WHERE audio_path <> ''")
        .and_then(|mut s| {
            let r: Vec<String> = s.query_map([], |r| r.get(0))?.flatten().collect();
            Ok(r)
        })
        .unwrap_or_default()
        .iter()
        .filter_map(|p| Path::new(p).file_name().map(|n| n.to_os_string()))
        .collect();
    for e in dir.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d > Duration::from_secs(600))
            .unwrap_or(false);
        if old && !used.contains(&e.file_name()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// ------------------------------------------------------------------ retry

#[tauri::command]
pub fn retry_transcription(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    id: i64,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    license::require_access(&app_handle)?;
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    let (status, path): (String, String) = conn
        .query_row(
            "SELECT status, COALESCE(audio_path, '') FROM transcripts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| "That transcript no longer exists.".to_string())?;
    if status != "failed" {
        return Err("Only a failed transcription can be retried.".into());
    }
    if own_clip(&app_handle, &path).is_none() {
        return Err(
            "The audio clip for this transcript no longer exists, so it cannot be retried.".into(),
        );
    }
    let changed = conn
        .execute(
            "UPDATE transcripts SET status = 'transcribing', error = '', attempts = 0
             WHERE id = ?1 AND status = 'failed'",
            [id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 1 {
        emit_row(&app_handle, &conn, id, "transcript-updated");
        enqueue(&app_handle, Msg::Job(id));
    }
    Ok(())
}
