//! Encryption at rest.
//!
//! One random 256-bit master key, wrapped by Windows (DPAPI) so it only opens under the
//! same Windows account. Two keys are derived from it: one for the SQLCipher database,
//! one for screenshot and audio files (AES-256-GCM).
//!
//! What this protects: a lost or stolen disk, copied or synced app folders, other Windows
//! accounts. What it does NOT protect: malware or a person already running as this user.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use aes_gcm::aead::{Aead, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, KeyInit, Nonce};
use hmac::{Hmac, Mac};
use rusqlite::Connection;
use sha2::Sha256;

const MAGIC: &[u8; 8] = b"NERYENC1";
const NONCE_LEN: usize = 12;
const PLAIN_DB_HEADER: &[u8] = b"SQLite format 3\0";

pub struct Keys {
    db: [u8; 32],
    file: [u8; 32],
}

static KEYS: OnceLock<Keys> = OnceLock::new();
static SETUP: Mutex<()> = Mutex::new(());

fn derive(master: &[u8], label: &str) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(master).expect("hmac key");
    mac.update(label.as_bytes());
    mac.finalize().into_bytes().into()
}

fn keys_from(master: &[u8]) -> Keys {
    Keys {
        db: derive(master, "nery/db/v1"),
        file: derive(master, "nery/file/v1"),
    }
}

fn keys() -> Result<&'static Keys, String> {
    KEYS.get()
        .ok_or_else(|| "the encryption key is not loaded".into())
}

fn is_plain_db(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 16];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && head[..] == *PLAIN_DB_HEADER
}

/// Writes to a temporary file first, so a crash never leaves half a file behind.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut tmp: PathBuf = path.to_path_buf();
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    tmp.set_file_name(name);
    let res = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| format!("could not write {}: {e}", path.display()))
}

#[cfg(windows)]
mod os {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn run(data: &[u8], protect: bool) -> Result<Vec<u8>, String> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        // SAFETY: `input` points at `data` for the whole call; Windows allocates `out`,
        // which is copied and then released with LocalFree.
        unsafe {
            let ok = if protect {
                CryptProtectData(
                    &input,
                    null(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "Windows could not {} the key: {}",
                    if protect { "protect" } else { "unlock" },
                    std::io::Error::last_os_error()
                ));
            }
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            Ok(v)
        }
    }

    pub fn wrap(k: &[u8]) -> Result<Vec<u8>, String> {
        run(k, true)
    }

    pub fn unwrap(b: &[u8]) -> Result<Vec<u8>, String> {
        run(b, false)
    }
}

/// Development builds on other systems only. Nery ships for Windows.
#[cfg(not(windows))]
mod os {
    pub fn wrap(k: &[u8]) -> Result<Vec<u8>, String> {
        Ok(k.to_vec())
    }

    pub fn unwrap(b: &[u8]) -> Result<Vec<u8>, String> {
        Ok(b.to_vec())
    }
}

/// Loads the master key, creating it on first run. Never replaces a key that exists,
/// and never invents one for a database that is already encrypted.
fn load_master(dir: &Path, db: &Path) -> Result<Vec<u8>, String> {
    let key_file = dir.join("nery.key");
    match fs::read(&key_file) {
        Ok(wrapped) => {
            let k = os::unwrap(&wrapped)?;
            if k.len() != 32 {
                return Err("the key file is damaged".into());
            }
            Ok(k)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let has_data = fs::metadata(db).map(|m| m.len() > 0).unwrap_or(false);
            if has_data && !is_plain_db(db) {
                return Err("the database is encrypted but nery.key is missing".into());
            }
            let k = Aes256Gcm::generate_key(&mut OsRng).to_vec();
            write_atomic(&key_file, &os::wrap(&k)?)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600));
            }
            Ok(k)
        }
        Err(e) => Err(format!("could not read the key file: {e}")),
    }
}

/// Run once before the database is opened: loads the key and converts an old
/// unencrypted database. Safe to call again.
pub fn prepare(dir: &Path, db: &Path) -> Result<(), String> {
    let _g = SETUP.lock().unwrap_or_else(|e| e.into_inner());
    if KEYS.get().is_none() {
        let master = load_master(dir, db)?;
        let _ = KEYS.set(keys_from(&master));
    }
    if is_plain_db(db) {
        encrypt_db(db, keys()?)?;
    }
    Ok(())
}

fn key_literal(k: &[u8; 32]) -> String {
    let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
    format!("\"x'{hex}'\"")
}

fn open_keyed(path: &Path, k: &Keys) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(&format!("PRAGMA key = {};", key_literal(&k.db)))?;
    Ok(conn)
}

pub fn protect_secret(plain: &[u8]) -> Result<Vec<u8>, String> {
    os::wrap(plain)
}

pub fn unprotect_secret(sealed: &[u8]) -> Result<Vec<u8>, String> {
    os::unwrap(sealed)
}

pub fn open_db(path: &Path) -> Result<Connection, String> {
    open_keyed(path, keys()?).map_err(|e| e.to_string())
}

/// Copies a plaintext database into an encrypted one, checks it, then swaps them.
/// The original is only replaced after the copy has been verified.
fn encrypt_db(db: &Path, k: &Keys) -> Result<(), String> {
    let tmp = db.with_extension("db.encrypting");
    let _ = fs::remove_file(&tmp);
    let err = |e: rusqlite::Error| format!("could not encrypt the database: {e}");

    let tables = |c: &Connection| -> rusqlite::Result<i64> {
        c.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
    };
    let expected = {
        let conn = Connection::open(db).map_err(err)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(err)?;
        // fold the write-ahead log back in, so no plaintext side files remain
        let mode: String = conn
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
            .map_err(err)?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err("close every other copy of Nery and start it again".into());
        }
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(err)?;
        conn.execute(
            &format!("ATTACH DATABASE ?1 AS enc KEY {}", key_literal(&k.db)),
            [tmp.to_string_lossy().as_ref()],
        )
        .map_err(err)?;
        conn.query_row("SELECT sqlcipher_export('enc')", [], |_| Ok(()))
            .map_err(err)?;
        conn.execute_batch(&format!(
            "PRAGMA enc.user_version = {version}; DETACH DATABASE enc;"
        ))
        .map_err(err)?;
        tables(&conn).map_err(err)?
    };
    {
        let check = open_keyed(&tmp, k).map_err(err)?;
        let ok: String = check
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(err)?;
        if ok != "ok" || tables(&check).map_err(err)? != expected {
            return Err("the encrypted copy did not pass its check".into());
        }
    }
    if is_plain_db(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err("this build has no database encryption".into());
    }
    fs::rename(&tmp, db).map_err(|e| format!("could not replace the database: {e}"))
}

fn seal(k: &Keys, plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new((&k.file).into());
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let body = cipher
        .encrypt(&nonce, plain)
        .map_err(|_| "encryption failed".to_string())?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Data without the header is returned unchanged: the user's own scanned images,
/// and captures not yet converted.
fn unseal(k: &Keys, data: Vec<u8>) -> Result<Vec<u8>, String> {
    if !data.starts_with(MAGIC) {
        return Ok(data);
    }
    if data.len() < MAGIC.len() + NONCE_LEN {
        return Err("the file is damaged".into());
    }
    let (nonce, body) = data[MAGIC.len()..].split_at(NONCE_LEN);
    Aes256Gcm::new((&k.file).into())
        .decrypt(Nonce::from_slice(nonce), body)
        .map_err(|_| "the file is damaged or was encrypted with another key".into())
}

pub fn write_file(path: &Path, plain: &[u8]) -> Result<(), String> {
    write_atomic(path, &seal(keys()?, plain)?)
}

pub fn read_file(path: impl AsRef<Path>) -> Result<Vec<u8>, String> {
    let path = path.as_ref();
    let data = fs::read(path).map_err(|e| format!("could not read the file: {e}"))?;
    if !data.starts_with(MAGIC) {
        return Ok(data);
    }
    unseal(keys()?, data)
}

/// Encrypts one of Nery's own older captures. Returns true if it changed the file.
pub fn encrypt_in_place(path: &Path) -> Result<bool, String> {
    let data = fs::read(path).map_err(|e| e.to_string())?;
    if data.starts_with(MAGIC) {
        return Ok(false);
    }
    write_file(path, &data)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nery-vault-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn files_round_trip_and_detect_tampering() {
        let k = keys_from(&[7u8; 32]);
        let a = seal(&k, b"secret screenshot").unwrap();
        let b = seal(&k, b"secret screenshot").unwrap();
        assert_ne!(a, b, "nonces must differ");
        assert!(!a.windows(6).any(|w| w == b"secret"));
        assert_eq!(unseal(&k, a.clone()).unwrap(), b"secret screenshot");
        assert!(unseal(&keys_from(&[8u8; 32]), a.clone()).is_err());
        let mut bad = a;
        *bad.last_mut().unwrap() ^= 1;
        assert!(unseal(&k, bad).is_err());
        assert_eq!(unseal(&k, b"plain".to_vec()).unwrap(), b"plain");
    }

    #[test]
    fn old_database_is_encrypted_and_still_searches() {
        let dir = temp("db");
        let db = dir.join("nery.db");
        {
            let c = Connection::open(&db).unwrap();
            crate::schema::migrate(&c).unwrap();
            c.execute_batch(
                "INSERT INTO screenshots(path,filename,ocr_text,kind,created_at)
                   VALUES ('a','a.jpg','zebracorn invoice','text',1);
                 INSERT INTO transcripts(text,created_at) VALUES ('zebracorn call',2);
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        }
        assert!(is_plain_db(&db));
        prepare(&dir, &db).unwrap();
        prepare(&dir, &db).unwrap();
        assert!(!is_plain_db(&db));
        for f in fs::read_dir(&dir).unwrap().flatten() {
            let bytes = fs::read(f.path()).unwrap();
            assert!(
                !bytes.windows(9).any(|w| w == b"zebracorn"),
                "{:?}",
                f.path()
            );
        }

        let c = open_db(&db).unwrap();
        crate::schema::migrate(&c).unwrap();
        let hits = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM fts WHERE fts MATCH 'zebracorn'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(hits(&c), 2);
        c.execute(
            "INSERT INTO transcripts(text,created_at) VALUES ('zebracorn again',3)",
            [],
        )
        .unwrap();
        assert_eq!(hits(&c), 3, "triggers survive the conversion");
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 5);

        // without the key the file is unreadable
        let plain = Connection::open(&db).unwrap();
        assert!(
            plain
                .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r
                    .get::<_, i64>(0))
                .is_err()
        );

        // a lost key is reported, never silently replaced
        fs::remove_file(dir.join("nery.key")).unwrap();
        assert!(load_master(&dir, &db).is_err());
        assert!(!dir.join("nery.key").exists());

        // older captures are converted once and read back intact
        let f = dir.join("old.jpg");
        fs::write(&f, b"jpeg bytes").unwrap();
        assert!(encrypt_in_place(&f).unwrap());
        assert!(!encrypt_in_place(&f).unwrap());
        assert_eq!(read_file(&f).unwrap(), b"jpeg bytes");
        let _ = fs::remove_dir_all(&dir);
    }
}
