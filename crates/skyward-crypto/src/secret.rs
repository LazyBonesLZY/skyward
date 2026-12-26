//! Internal helpers for wiping secret key/credential material from memory on
//! drop without external dependencies, and for reading SQLite databases that
//! may carry uncheckpointed WAL or rollback journals on read-only mounts.

use anyhow::{Context, Result};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{compiler_fence, AtomicU64, Ordering};

/// Overwrite `bytes` with zeros using volatile stores and a compiler fence so
/// the optimizer cannot elide the wipe before deallocation.
pub(crate) fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Owned byte buffer whose contents are wiped on drop.
#[derive(Default)]
pub(crate) struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl From<Vec<u8>> for SecretBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl Deref for SecretBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for SecretBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Temporary directory holding a private snapshot of a SQLite database and its
/// WAL/journal companion files when the source mount is read-only.
pub(crate) struct ScratchDb {
    dir: PathBuf,
}

impl Drop for ScratchDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn companion_path(database: &Path, suffix: &str) -> PathBuf {
    let mut os = database.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn has_active_journal(database: &Path) -> bool {
    ["-wal", "-journal"]
        .iter()
        .any(|suffix| std::fs::metadata(companion_path(database, suffix)).is_ok_and(|m| m.len() > 0))
}

fn uri_escape_path(path: &Path) -> String {
    let mut out = String::new();
    for ch in path.to_string_lossy().chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            other => out.push(other),
        }
    }
    out
}

/// Candidate writable scratch directories for SQLite WAL/journal snapshots.
///
/// On Android recovery, `std::env::temp_dir()` defaults to `/data/local/tmp`,
/// which is read-only when `/data` is mounted read-only; prefer `/tmp` (tmpfs)
/// and fall back to `/dev`.
fn snapshot_temp_roots() -> Vec<PathBuf> {
    #[cfg(target_os = "android")]
    {
        vec![PathBuf::from("/tmp"), PathBuf::from("/dev")]
    }
    #[cfg(not(target_os = "android"))]
    {
        vec![std::env::temp_dir()]
    }
}

fn open_snapshot_sqlite(database: &Path, roots: &[PathBuf]) -> Result<(rusqlite::Connection, ScratchDb)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let base_name = database.file_name().context("database path has no filename")?;
    let mut last_err = None;
    for root in roots {
        let dir = root.join(format!(
            "skyward-sqlite-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let attempt = (|| -> Result<(rusqlite::Connection, ScratchDb)> {
            std::fs::create_dir_all(&dir).with_context(|| format!("make {}", dir.display()))?;
            let guard = ScratchDb { dir: dir.clone() };
            let dst = dir.join(base_name);
            std::fs::copy(database, &dst)
                .with_context(|| format!("copy {} for read-only WAL/journal replay", database.display()))?;
            for suffix in ["-wal", "-shm", "-journal"] {
                let src = companion_path(database, suffix);
                if src.exists() {
                    let mut name = base_name.to_os_string();
                    name.push(suffix);
                    if let Err(err) = std::fs::copy(&src, dir.join(name))
                        && suffix != "-shm"
                    {
                        return Err(err).with_context(|| format!("copy {} for read-only WAL/journal replay", src.display()));
                    }
                }
            }
            // Make the copied files writable so SQLite can replay WAL/hot
            // journals strictly inside the private temporary directory without
            // touching the original read-only mount.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o600));
                }
            }
            let db = rusqlite::Connection::open_with_flags(&dst, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .with_context(|| format!("open snapshot of {}", database.display()))?;
            let _ = db
                .query_row("SELECT count(*) FROM sqlite_master", (), |row| row.get::<_, i64>(0))
                .with_context(|| format!("probe snapshot of {}", database.display()))?;
            Ok((db, guard))
        })();
        match attempt {
            Ok(ok) => return Ok(ok),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no writable snapshot directory for {}", database.display())))
}

/// Open `database` for reading without ignoring uncheckpointed `-wal` or
/// `-journal` files:
/// 1. Try normal `SQLITE_OPEN_READ_ONLY` (works on writable mounts and reads
///    live WAL/journal state directly).
/// 2. If that fails (e.g. read-only `/data` mount where SQLite cannot create
///    `-shm` or replay a hot journal):
///    - When a non-empty `-wal` or `-journal` exists, copy the database and
///      its companion files into a writable scratch directory (`/tmp` then
///      `/dev` on Android), open the copy so SQLite sees all committed
///      WAL/journal frames, and delete the scratch directory when
///      [`ScratchDb`] drops.
///    - If no active journal exists, or if creating/opening the snapshot fails,
///      fall back cleanly to `immutable=1`.
pub(crate) fn open_readonly_sqlite(database: &Path) -> Result<(rusqlite::Connection, Option<ScratchDb>)> {
    open_readonly_sqlite_with_roots(database, &snapshot_temp_roots())
}

fn open_readonly_sqlite_with_roots(database: &Path, roots: &[PathBuf]) -> Result<(rusqlite::Connection, Option<ScratchDb>)> {
    std::fs::metadata(database).with_context(|| format!("open {}", database.display()))?;
    let try_direct = || -> rusqlite::Result<rusqlite::Connection> {
        let db = rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _ = db.query_row("SELECT count(*) FROM sqlite_master", (), |row| row.get::<_, i64>(0))?;
        Ok(db)
    };
    if let Ok(db) = try_direct() {
        return Ok((db, None));
    }
    if has_active_journal(database)
        && let Ok((db, guard)) = open_snapshot_sqlite(database, roots)
    {
        return Ok((db, Some(guard)));
    }
    let at = format!("file:{}?immutable=1", uri_escape_path(database));
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let db = rusqlite::Connection::open_with_flags(&at, flags).with_context(|| format!("open {}", database.display()))?;
    Ok((db, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_bytes_zeroizes_backing_memory_on_drop() {
        let mut raw = vec![0xA5u8; 32];
        zeroize_bytes(&mut raw);
        assert!(raw.iter().all(|&b| b == 0));
        let s = SecretBytes::new(vec![0x5Au8; 16]);
        assert_eq!(&*s, &[0x5Au8; 16]);
        drop(s);
    }

    #[test]
    fn wal_uncheckpointed_rows_are_visible_even_when_source_dir_is_readonly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("skyward-wal-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.sqlite");
        {
            let db = rusqlite::Connection::open(&db_path).unwrap();
            db.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE kv (k TEXT, v TEXT);
                 INSERT INTO kv VALUES ('old', '1');",
            )
            .unwrap();
            // Force a checkpoint for 'old', then insert 'wal_only' without checkpointing.
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            db.execute("INSERT INTO kv VALUES ('wal_only', '2')", ()).unwrap();
            // Keep a reader open while dropping or just close with SQLITE_FCNTL? Actually
            // rusqlite closes cleanly which checkpoints WAL on last close unless another
            // connection holds it open. Hold a second connection open to keep -wal intact!
            let hold = rusqlite::Connection::open(&db_path).unwrap();
            let _ = hold.query_row("SELECT count(*) FROM kv", (), |r| r.get::<_, i64>(0)).unwrap();
            drop(db);
            // Copy DB + WAL into a separate read-only dir before closing `hold`.
            let ro_dir = dir.join("ro");
            std::fs::create_dir_all(&ro_dir).unwrap();
            let ro_db = ro_dir.join("test.sqlite");
            std::fs::copy(&db_path, &ro_db).unwrap();
            let wal = companion_path(&db_path, "-wal");
            assert!(wal.exists() && std::fs::metadata(&wal).unwrap().len() > 0, "WAL file must be non-empty");
            std::fs::copy(&wal, companion_path(&ro_db, "-wal")).unwrap();
            drop(hold);
            std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::set_permissions(companion_path(&ro_db, "-wal"), std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            let (conn, _guard) = open_readonly_sqlite(&ro_db).unwrap();
            let v: String = conn.query_row("SELECT v FROM kv WHERE k = 'wal_only'", (), |r| r.get(0)).unwrap();
            assert_eq!(v, "2", "uncheckpointed WAL row must be read even from read-only directory");

            // Restore permissions for cleanup.
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::set_permissions(companion_path(&ro_db, "-wal"), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_dir_failure_falls_back_to_next_root_and_then_immutable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("skyward-wal-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.sqlite");
        {
            let db = rusqlite::Connection::open(&db_path).unwrap();
            db.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE kv (k TEXT, v TEXT);
                 INSERT INTO kv VALUES ('old', '1');",
            )
            .unwrap();
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            db.execute("INSERT INTO kv VALUES ('wal_only', '2')", ()).unwrap();
            let hold = rusqlite::Connection::open(&db_path).unwrap();
            let _ = hold.query_row("SELECT count(*) FROM kv", (), |r| r.get::<_, i64>(0)).unwrap();
            drop(db);

            let ro_dir = dir.join("ro");
            std::fs::create_dir_all(&ro_dir).unwrap();
            let ro_db = ro_dir.join("test.sqlite");
            std::fs::copy(&db_path, &ro_db).unwrap();
            std::fs::copy(companion_path(&db_path, "-wal"), companion_path(&ro_db, "-wal")).unwrap();
            drop(hold);
            std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::set_permissions(companion_path(&ro_db, "-wal"), std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            // A regular file cannot have subdirectories created inside it (fails even as root).
            let blocked_root = dir.join("not-a-dir");
            std::fs::write(&blocked_root, b"file").unwrap();
            let fallback_root = dir.join("alt-tmp");
            std::fs::create_dir_all(&fallback_root).unwrap();

            // First root fails, second root succeeds and replays WAL.
            let (conn, guard) = open_readonly_sqlite_with_roots(&ro_db, &[blocked_root.clone(), fallback_root]).unwrap();
            assert!(guard.is_some());
            let v: String = conn.query_row("SELECT v FROM kv WHERE k = 'wal_only'", (), |r| r.get(0)).unwrap();
            assert_eq!(v, "2");
            drop(conn);
            drop(guard);

            // All snapshot roots fail -> cleanly falls back to immutable=1 instead of erroring.
            let (conn, guard) = open_readonly_sqlite_with_roots(&ro_db, &[blocked_root]).unwrap();
            assert!(guard.is_none());
            let old: String = conn.query_row("SELECT v FROM kv WHERE k = 'old'", (), |r| r.get(0)).unwrap();
            assert_eq!(old, "1");

            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::set_permissions(companion_path(&ro_db, "-wal"), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
