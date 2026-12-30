//! Database schema and migrations. Idempotent: safe to run on every launch.
//!
//! Full-text index: one FTS5 table (`fts`) shared by every searchable thing. Its rowid
//! is `id * 4 + kind` (0 screen, 1 audio, 2 summary, 3 meeting) so triggers can update
//! it by primary key instead of scanning.

use rusqlite::Connection;

pub const KIND_SCREEN: i64 = 0;
pub const KIND_AUDIO: i64 = 1;
pub const KIND_SUMMARY: i64 = 2;
pub const KIND_MEETING: i64 = 3;

pub fn kind_name(k: i64) -> &'static str {
    match k {
        KIND_SCREEN => "screen",
        KIND_AUDIO => "audio",
        KIND_SUMMARY => "summary",
        _ => "meeting",
    }
}

fn has_col(conn: &Connection, table: &str, col: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |r| r.get::<_, String>(1))?
        .flatten()
        .any(|n| n == col))
}

fn add_col(conn: &Connection, table: &str, col: &str, decl: &str) -> rusqlite::Result<()> {
    if !has_col(conn, table, col)? {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
    }
    Ok(())
}

/// Per-connection settings (cheap).
pub fn tune(conn: &Connection) {
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    let _ = conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;");
}

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
    tune(conn);

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS screenshots (
            id             INTEGER PRIMARY KEY,
            path           TEXT NOT NULL UNIQUE,
            filename       TEXT NOT NULL,
            ocr_text       TEXT DEFAULT '',
            ai_description TEXT DEFAULT '',
            kind           TEXT DEFAULT 'empty',
            created_at     INTEGER DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE IF NOT EXISTS transcripts (
            id         INTEGER PRIMARY KEY,
            text       TEXT NOT NULL,
            created_at INTEGER DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_transcripts_created ON transcripts(created_at);",
    )?;

    add_col(conn, "screenshots", "extracted_text", "TEXT DEFAULT ''")?;
    add_col(conn, "screenshots", "app_name", "TEXT DEFAULT ''")?;
    add_col(conn, "screenshots", "window_title", "TEXT DEFAULT ''")?;
    add_col(conn, "screenshots", "url", "TEXT DEFAULT ''")?;
    // good | poor | none | blank | vision | '' (legacy)
    add_col(conn, "screenshots", "quality", "TEXT DEFAULT ''")?;

    add_col(conn, "transcripts", "audio_path", "TEXT DEFAULT ''")?;
    add_col(conn, "transcripts", "end_ts", "INTEGER DEFAULT 0")?;
    add_col(conn, "transcripts", "source", "TEXT DEFAULT ''")?;
    add_col(conn, "transcripts", "app_name", "TEXT DEFAULT ''")?;
    add_col(conn, "transcripts", "session_id", "INTEGER DEFAULT 0")?;
    // JSON [[start_ms, end_ms, "text"], ...] relative to the start of the clip
    add_col(conn, "transcripts", "segs", "TEXT DEFAULT ''")?;
    // transcribing | done | failed. Existing rows are finished transcripts, so they default to done.
    add_col(
        conn,
        "transcripts",
        "status",
        "TEXT NOT NULL DEFAULT 'done'",
    )?;
    add_col(conn, "transcripts", "error", "TEXT DEFAULT ''")?;
    // how many times Whisper has started on this clip (guards against crash loops)
    add_col(conn, "transcripts", "attempts", "INTEGER DEFAULT 0")?;

    conn.execute_batch(
        "UPDATE screenshots SET quality = CASE kind
             WHEN 'text' THEN 'good' WHEN 'description' THEN 'vision' ELSE 'none' END
         WHERE quality = '' OR quality IS NULL;
         UPDATE transcripts SET end_ts = created_at WHERE end_ts = 0 OR end_ts IS NULL;

         CREATE INDEX IF NOT EXISTS idx_shots_created ON screenshots(created_at);
         CREATE INDEX IF NOT EXISTS idx_shots_app ON screenshots(app_name, created_at);
         CREATE INDEX IF NOT EXISTS idx_tr_session ON transcripts(session_id);
         CREATE INDEX IF NOT EXISTS idx_tr_open ON transcripts(status) WHERE status <> 'done';

         CREATE TABLE IF NOT EXISTS sessions (
            id            INTEGER PRIMARY KEY,
            start_ts      INTEGER NOT NULL,
            end_ts        INTEGER NOT NULL,
            source        TEXT DEFAULT '',
            app_name      TEXT DEFAULT '',
            title         TEXT DEFAULT '',
            is_meeting    INTEGER DEFAULT 0,
            seg_count     INTEGER DEFAULT 0,
            word_count    INTEGER DEFAULT 0,
            summary       TEXT DEFAULT '',
            summary_state INTEGER DEFAULT 0   -- 0 pending, 1 done, 2 gave up
         );
         CREATE INDEX IF NOT EXISTS idx_sessions_start ON sessions(start_ts);

         CREATE TABLE IF NOT EXISTS summaries (
            id         INTEGER PRIMARY KEY,
            period     TEXT NOT NULL,        -- 'hour' | 'day'
            start_ts   INTEGER NOT NULL,
            end_ts     INTEGER NOT NULL,
            text       TEXT NOT NULL,
            model      TEXT DEFAULT '',
            created_at INTEGER DEFAULT 0,
            UNIQUE(period, start_ts)
         );

         CREATE TABLE IF NOT EXISTS chats (
            id         INTEGER PRIMARY KEY,
            title      TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS chat_messages (
            id         INTEGER PRIMARY KEY,
            chat_id    INTEGER NOT NULL,
            role       TEXT NOT NULL,
            content    TEXT NOT NULL,
            engine     TEXT DEFAULT '',
            sources    TEXT DEFAULT '',
            created_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_chat_messages ON chat_messages(chat_id, id);

         CREATE TABLE IF NOT EXISTS activity (   -- one row per capture tick: what was in focus
            ts    INTEGER NOT NULL,
            app   TEXT NOT NULL,
            title TEXT DEFAULT '',
            url   TEXT DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_activity_ts ON activity(ts);

         CREATE TABLE IF NOT EXISTS vec (
            id     INTEGER PRIMARY KEY,
            kind   INTEGER NOT NULL,
            ref_id INTEGER NOT NULL,
            vector BLOB NOT NULL,            -- normalised f32 LE; empty = nothing to embed
            UNIQUE(kind, ref_id)
         );",
    )?;

    // legacy embeddings table -> vec
    let legacy: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='embeddings'",
        [],
        |r| r.get::<_, i64>(0),
    )? > 0;
    if legacy {
        conn.execute_batch(
            "INSERT OR IGNORE INTO vec (kind, ref_id, vector)
                SELECT 0, screenshot_id, vector FROM embeddings;
             DROP TABLE embeddings;",
        )?;
    }

    let fts_new: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name='fts'",
        [],
        |r| r.get::<_, i64>(0),
    )? == 0;
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(
            text, app, title, url,
            kind UNINDEXED, ref UNINDEXED, ts UNINDEXED,
            tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
         );",
    )?;

    conn.execute_batch(
        "DROP TRIGGER IF EXISTS trg_shot_ai;
         DROP TRIGGER IF EXISTS trg_shot_au;
         DROP TRIGGER IF EXISTS trg_shot_ad;
         DROP TRIGGER IF EXISTS trg_tr_ai;
         DROP TRIGGER IF EXISTS trg_tr_au;
         DROP TRIGGER IF EXISTS trg_tr_ad;
         DROP TRIGGER IF EXISTS trg_sum_ai;
         DROP TRIGGER IF EXISTS trg_sum_ad;
         DROP TRIGGER IF EXISTS trg_ses_au;
         DROP TRIGGER IF EXISTS trg_ses_ad;

         CREATE TRIGGER trg_shot_ai AFTER INSERT ON screenshots BEGIN
           INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
           VALUES (new.id*4, trim(coalesce(new.ocr_text,'')||' '||coalesce(new.ai_description,'')),
                   coalesce(new.app_name,''),
                   coalesce(nullif(new.window_title,''), new.filename),
                   coalesce(new.url,''), 0, new.id, new.created_at);
         END;
         CREATE TRIGGER trg_shot_au AFTER UPDATE OF ocr_text, ai_description, app_name, window_title, url ON screenshots BEGIN
           DELETE FROM fts WHERE rowid = old.id*4;
           INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
           VALUES (new.id*4, trim(coalesce(new.ocr_text,'')||' '||coalesce(new.ai_description,'')),
                   coalesce(new.app_name,''),
                   coalesce(nullif(new.window_title,''), new.filename),
                   coalesce(new.url,''), 0, new.id, new.created_at);
         END;
         CREATE TRIGGER trg_shot_ad AFTER DELETE ON screenshots BEGIN
           DELETE FROM fts WHERE rowid = old.id*4;
         END;

         CREATE TRIGGER trg_tr_ai AFTER INSERT ON transcripts BEGIN
           INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
           VALUES (new.id*4+1, new.text, coalesce(new.app_name,''), '', '', 1, new.id, new.created_at);
         END;
         CREATE TRIGGER trg_tr_au AFTER UPDATE OF text, app_name ON transcripts BEGIN
           DELETE FROM fts WHERE rowid = old.id*4+1;
           INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
           VALUES (new.id*4+1, new.text, coalesce(new.app_name,''), '', '', 1, new.id, new.created_at);
         END;
         CREATE TRIGGER trg_tr_ad AFTER DELETE ON transcripts BEGIN
           DELETE FROM fts WHERE rowid = old.id*4+1;
         END;

         CREATE TRIGGER trg_sum_ai AFTER INSERT ON summaries BEGIN
           INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
           VALUES (new.id*4+2, new.text, '', new.period||' summary', '', 2, new.id, new.start_ts);
         END;
         CREATE TRIGGER trg_sum_ad AFTER DELETE ON summaries BEGIN
           DELETE FROM fts WHERE rowid = old.id*4+2;
         END;

         CREATE TRIGGER trg_ses_au AFTER UPDATE OF summary, title ON sessions BEGIN
           DELETE FROM fts WHERE rowid = old.id*4+3;
           INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
           SELECT new.id*4+3, new.summary, new.app_name, new.title, '', 3, new.id, new.start_ts
           WHERE new.summary <> '';
         END;
         CREATE TRIGGER trg_ses_ad AFTER DELETE ON sessions BEGIN
           DELETE FROM fts WHERE rowid = old.id*4+3;
         END;",
    )?;

    if fts_new {
        conn.execute_batch(
            "INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
               SELECT id*4, trim(coalesce(ocr_text,'')||' '||coalesce(ai_description,'')),
                      coalesce(app_name,''), coalesce(nullif(window_title,''), filename),
                      coalesce(url,''), 0, id, created_at FROM screenshots;
             INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
               SELECT id*4+1, text, coalesce(app_name,''), '', '', 1, id, created_at FROM transcripts;
             INSERT INTO fts(rowid, text, app, title, url, kind, ref, ts)
               SELECT id*4+2, text, '', period||' summary', '', 2, id, start_ts FROM summaries;",
        )?;
    }
    Ok(())
}

/// Screens that could still benefit from a vision-model pass: nothing readable but
/// visually busy, or OCR came out garbled. Blank frames are never candidates.
pub const VISION_CANDIDATE: &str =
    "((kind = 'empty' AND quality <> 'blank') OR (quality = 'poor' AND ai_description = ''))";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_and_searches() {
        let c = Connection::open_in_memory().unwrap();
        // legacy DB with data and an old embeddings table
        c.execute_batch(
            "CREATE TABLE screenshots (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, filename TEXT NOT NULL,
               ocr_text TEXT DEFAULT '', ai_description TEXT DEFAULT '', kind TEXT DEFAULT 'empty', created_at INTEGER DEFAULT 0);
             INSERT INTO screenshots(path,filename,ocr_text,kind,created_at) VALUES ('a','a.jpg','solar panel efficiency report','text',100);
             CREATE TABLE embeddings (screenshot_id INTEGER PRIMARY KEY, vector BLOB NOT NULL);
             INSERT INTO embeddings VALUES (1, x'00');",
        )
        .unwrap();
        migrate(&c).unwrap();
        migrate(&c).unwrap(); // idempotent

        c.execute(
            "INSERT INTO screenshots(path,filename,ocr_text,kind,created_at,app_name,window_title,url,quality)
             VALUES ('b','b.jpg','quarterly budget spreadsheet','text',200,'excel','Budget.xlsx','', 'good')",
            [],
        ).unwrap();
        c.execute("INSERT INTO transcripts(text,created_at,app_name) VALUES ('we discussed the solar rollout',300,'zoom')", []).unwrap();

        let hit = |q: &str, extra: &str| -> Vec<i64> {
            let sql = format!(
                "SELECT rowid FROM fts WHERE fts MATCH ?1 {extra} ORDER BY bm25(fts,1.0,0.3,0.6,0.6,0,0,0) LIMIT 10"
            );
            c.prepare(&sql)
                .unwrap()
                .query_map([q], |r| r.get(0))
                .unwrap()
                .flatten()
                .collect()
        };
        let mut r = hit("\"solar\"*", "");
        r.sort();
        assert_eq!(r, vec![4, 5]); // screen id1 -> 4, transcript id1 -> 5
        assert_eq!(hit("\"excel\"", ""), vec![8]); // app column matches
        let ranged: Vec<i64> = c
            .prepare(
                "SELECT rowid FROM fts WHERE fts MATCH '\"solar\"*' AND ts >= 150 AND kind = 1",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(ranged, vec![5]);

        // update + delete keep the index in sync
        c.execute(
            "UPDATE screenshots SET ocr_text='nothing relevant' WHERE id=1",
            [],
        )
        .unwrap();
        assert_eq!(hit("\"solar\"*", ""), vec![5]);
        c.execute("DELETE FROM transcripts WHERE id=1", []).unwrap();
        assert!(hit("\"solar\"*", "").is_empty());
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM vec", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let q: String = c
            .query_row("SELECT quality FROM screenshots WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(q, "good");

        // pre-0.2.2 rows are finished transcripts; migrating again changes nothing
        let st: (String, String, i64) = c
            .query_row(
                "SELECT status, error, attempts FROM transcripts LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap_or(("none".into(), String::new(), 0));
        assert_eq!(st.0, "none", "the test's transcript row was deleted above");
        c.execute(
            "INSERT INTO transcripts(text,created_at) VALUES ('old',500)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO transcripts(text,created_at,status) VALUES ('',600,'transcribing')",
            [],
        )
        .unwrap();
        migrate(&c).unwrap();
        let rows: Vec<String> = c
            .prepare("SELECT status FROM transcripts ORDER BY created_at")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(rows, vec!["done", "transcribing"]);
    }

    #[test]
    fn legacy_transcripts_become_done() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE transcripts (id INTEGER PRIMARY KEY, text TEXT NOT NULL, created_at INTEGER DEFAULT 0);
             INSERT INTO transcripts(text, created_at) VALUES ('hello there', 10);",
        )
        .unwrap();
        migrate(&c).unwrap();
        migrate(&c).unwrap();
        let (s, e, a): (String, String, i64) = c
            .query_row("SELECT status, error, attempts FROM transcripts", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((s.as_str(), e.as_str(), a), ("done", "", 0));
    }
}
