//! Descriptions attached to files, kept off the files themselves.
//!
//! The text lives in `descriptions.sqlite` in the roaming folder
//! ([`arke_platform::paths::descriptions_file`]): `%APPDATA%\Arke` on Windows, or the portable
//! `data` folder. Nothing is written onto the file (no alternate data streams, no extended
//! attributes, no sidecar).
//!
//! A description is keyed by a content fingerprint, so it survives a rename or a move, and two
//! copies of the same bytes share it. The fingerprint is the size plus a SHA-256 of the whole
//! file when it is at most 64 KiB, and of the first and last 64 KiB otherwise. A change in the
//! middle of a larger file, which touches neither end and leaves the size alone, does not move
//! the description. An empty file has no bytes to share, so its key is its canonical path.
//!
//! [`paths`] remembers which fingerprint a path had, and the size and modification time it was
//! computed from. A lookup reuses that fingerprint while both still match and a description is
//! stored for it. A miss is hashed again: a copy can be looked up while its bytes are still
//! being written, after the destination already has its final size and the source's modification
//! time, and that partial fingerprint must not stick.
//!
//! [`set`] takes a [`Source`]. [`Source::Ai`] leaves a [`Source::Manual`] row as it is, so a later
//! automatic writer cannot replace text the user typed. [`Source::Manual`] replaces either.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// Schema stored in `meta.schema_version`. Later migrations branch on this.
pub const SCHEMA_VERSION: &str = "1";

/// How much of a large file is hashed at each end. A file this size or smaller is hashed whole.
const SAMPLE: u64 = 64 * 1024;

/// Who wrote a description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The user typed it. An automatic writer must not replace it.
    Manual,
    /// Filled in by a model. Never replaces [`Self::Manual`].
    Ai,
}

impl Source {
    /// The value stored in the `source` column.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Ai => "ai",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "manual" => Some(Self::Manual),
            "ai" => Some(Self::Ai),
            _ => None,
        }
    }
}

/// What [`set`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOutcome {
    /// The text is stored under the file's fingerprint.
    Saved,
    /// [`Source::Ai`] left a manual description in place.
    KeptManual,
}

/// A description stored for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// The text the user (or a model) wrote.
    pub text: String,
    /// Who wrote it.
    pub source: Source,
    /// When it was written, as Unix milliseconds.
    pub updated_at: i64,
}

/// Why a descriptions call failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The roaming folder (and the portable `data` folder) is not available.
    #[error("no folder for the descriptions database")]
    NoLocation,
    /// `path` is not a regular file.
    #[error("not a file")]
    NotAFile,
    /// `path` does not exist.
    #[error("file not found")]
    Missing,
    /// The database was written by a newer Arke.
    #[error("unsupported descriptions schema version {0}")]
    Schema(String),
    /// A stored value is not one this Arke writes.
    #[error("{0}")]
    Corrupt(String),
    /// SQLite failed, including a database that could not be opened.
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The folder for the database could not be created.
    #[error("{0}")]
    Open(std::io::Error),
    /// The file could not be read for its fingerprint.
    #[error("{0}")]
    Read(std::io::Error),
}

/// The database. One connection; open another for another thread.
pub struct Store {
    conn: Connection,
}

/// The fingerprint [`get`] would use for `path` now.
struct Resolved {
    fingerprint: String,
}

impl Store {
    /// Opens `path`, creating the file and its folder, and applies migrations.
    pub fn open(path: &Path) -> Result<Self, Error> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(Error::Open)?;
        }
        let mut conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 3000;")?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// Opens [`arke_platform::paths::descriptions_file`].
    pub fn open_roaming() -> Result<Self, Error> {
        let path = arke_platform::paths::descriptions_file().ok_or(Error::NoLocation)?;
        Self::open(&path)
    }

    /// The schema version recorded in the file.
    pub fn schema_version(&self) -> Result<String, Error> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::Corrupt("schema_version missing".to_owned()))
    }

    /// The description for `path`, if one is stored for its current fingerprint.
    ///
    /// A missing file or a directory is `Ok(None)`.
    pub fn get(&self, path: &Path) -> Result<Option<Description>, Error> {
        let resolved = match self.resolve(path) {
            Ok(resolved) => resolved,
            Err(Error::Missing | Error::NotAFile) => return Ok(None),
            Err(err) => return Err(err),
        };
        self.lookup(&resolved.fingerprint)
    }

    /// Stores `text` for `path`'s current fingerprint.
    ///
    /// [`Source::Ai`] does nothing when that fingerprint already has a manual description.
    /// [`Source::Manual`] replaces whatever is there.
    pub fn set(&mut self, path: &Path, text: &str, source: Source) -> Result<SetOutcome, Error> {
        let resolved = self.resolve(path)?;
        let tx = self.conn.transaction()?;
        if source == Source::Ai {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT source FROM descriptions WHERE fingerprint = ?1",
                    [&resolved.fingerprint],
                    |row| row.get(0),
                )
                .optional()?;
            if existing.as_deref() == Some(Source::Manual.as_str()) {
                drop(tx);
                return Ok(SetOutcome::KeptManual);
            }
        }
        tx.execute(
            "INSERT INTO descriptions (fingerprint, text, source, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(fingerprint) DO UPDATE SET
                text = excluded.text,
                source = excluded.source,
                updated_at = excluded.updated_at",
            rusqlite::params![resolved.fingerprint, text, source.as_str(), now_millis()],
        )?;
        tx.commit()?;
        Ok(SetOutcome::Saved)
    }

    /// Removes the description for `path`'s current fingerprint.
    ///
    /// Copies that share the fingerprint lose it too. A missing file is `Ok(())`.
    pub fn delete(&self, path: &Path) -> Result<(), Error> {
        let resolved = match self.resolve(path) {
            Ok(resolved) => resolved,
            Err(Error::Missing) => return Ok(()),
            Err(err) => return Err(err),
        };
        self.conn.execute(
            "DELETE FROM descriptions WHERE fingerprint = ?1",
            [resolved.fingerprint],
        )?;
        Ok(())
    }

    /// The fingerprint to use. The path index is reused only when it points at a stored description.
    /// A copy inside Arke (`CopyFile2`, or the shell's copy) can show the new file, already at its
    /// final size and with the source's modification time, before every byte is written. Indexing
    /// that partial read would hide the description for good, since a later lookup would trust the
    /// stamp and never hash the finished file.
    fn resolve(&self, path: &Path) -> Result<Resolved, Error> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Error::Missing),
            Err(err) => return Err(Error::Read(err)),
        };
        if !meta.is_file() {
            return Err(Error::NotAFile);
        }
        let size = size_key(meta.len());
        let mtime = mtime_millis(&meta);
        let key = path_key(path)?;
        if let Some((fingerprint, cached_size, cached_mtime)) = self.path_row(&key)?
            && cached_size == size
            && cached_mtime == mtime
            && self.lookup(&fingerprint)?.is_some()
        {
            return Ok(Resolved { fingerprint });
        }
        let fingerprint = fingerprint_file(path, meta.len())?;
        self.remember(&key, &fingerprint, size, mtime)?;
        Ok(Resolved { fingerprint })
    }

    fn remember(&self, key: &str, fingerprint: &str, size: i64, mtime: i64) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO paths (path, fingerprint, size, mtime) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(path) DO UPDATE SET
            fingerprint = excluded.fingerprint,
            size = excluded.size,
            mtime = excluded.mtime",
            rusqlite::params![key, fingerprint, size, mtime],
        )?;
        Ok(())
    }

    fn path_row(&self, key: &str) -> Result<Option<(String, i64, i64)>, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT fingerprint, size, mtime FROM paths WHERE path = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    fn lookup(&self, fingerprint: &str) -> Result<Option<Description>, Error> {
        let row = self
            .conn
            .query_row(
                "SELECT text, source, updated_at FROM descriptions WHERE fingerprint = ?1",
                [fingerprint],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((text, source, updated_at)) = row else {
            return Ok(None);
        };
        let source =
            Source::parse(&source).ok_or_else(|| Error::Corrupt(format!("source {source}")))?;
        Ok(Some(Description {
            text,
            source,
            updated_at,
        }))
    }
}

/// [`Store::get`] on the roaming database.
pub fn get(path: &Path) -> Result<Option<Description>, Error> {
    open_default()?.get(path)
}

/// [`Store::set`] on the roaming database.
pub fn set(path: &Path, text: &str, source: Source) -> Result<SetOutcome, Error> {
    open_default()?.set(path, text, source)
}

/// [`Store::delete`] on the roaming database.
pub fn delete(path: &Path) -> Result<(), Error> {
    open_default()?.delete(path)
}

fn open_default() -> Result<Store, Error> {
    #[cfg(test)]
    {
        let path = TEST_DB.lock().clone();
        if let Some(path) = path {
            return Store::open(&path);
        }
    }
    Store::open_roaming()
}

/// The database [`get`], [`set`] and [`delete`] open, when a test has pointed them at one.
#[cfg(test)]
static TEST_DB: parking_lot::Mutex<Option<std::path::PathBuf>> = parking_lot::Mutex::new(None);

/// Holds [`get`], [`set`] and [`delete`] on `path` for this test, one test at a time.
#[cfg(test)]
pub(crate) struct TestDb {
    _hold: parking_lot::MutexGuard<'static, ()>,
}

#[cfg(test)]
static TEST_DB_TURN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
impl TestDb {
    /// Points the preview's description calls at `path` until this value is dropped.
    pub(crate) fn at(path: &Path) -> Self {
        let hold = TEST_DB_TURN.lock();
        *TEST_DB.lock() = Some(path.to_path_buf());
        Self { _hold: hold }
    }
}

#[cfg(test)]
impl Drop for TestDb {
    fn drop(&mut self) {
        *TEST_DB.lock() = None;
    }
}

fn migrate(conn: &mut Connection) -> Result<(), Error> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;
    let version: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match version.as_deref() {
        Some(SCHEMA_VERSION) => Ok(()),
        Some(other) => Err(Error::Schema(other.to_owned())),
        None => install_v1(conn),
    }
}

fn install_v1(conn: &mut Connection) -> Result<(), Error> {
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS descriptions (
            fingerprint TEXT PRIMARY KEY,
            text TEXT NOT NULL,
            source TEXT NOT NULL CHECK (source IN ('manual', 'ai')),
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS paths (
            path TEXT PRIMARY KEY,
            fingerprint TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL
        );",
    )?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
        [SCHEMA_VERSION],
    )?;
    tx.commit()?;
    Ok(())
}

/// Canonical path, without a `\\?\` prefix, lower-cased on Windows.
fn path_key(path: &Path) -> Result<String, Error> {
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Error::Missing),
        Err(err) => return Err(Error::Read(err)),
    };
    let text = canonical.to_string_lossy();
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        text.into_owned()
    };
    #[cfg(windows)]
    {
        Ok(plain.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        Ok(plain)
    }
}

/// Size, and a hash of the bytes that identify the file. Empty files are keyed by their path.
fn fingerprint_file(path: &Path, size: u64) -> Result<String, Error> {
    if size == 0 {
        return Ok(format!("empty:{}", path_key(path)?));
    }
    let mut file = std::fs::File::open(path).map_err(Error::Read)?;
    if size <= SAMPLE {
        let hash = hash_range(&mut file, 0, size)?;
        return Ok(format!("full:{size}:{hash}"));
    }
    let head = hash_range(&mut file, 0, SAMPLE)?;
    let tail = hash_range(&mut file, size - SAMPLE, SAMPLE)?;
    Ok(format!("ends:{size}:{head}:{tail}"))
}

fn hash_range(file: &mut std::fs::File, start: u64, len: u64) -> Result<String, Error> {
    file.seek(SeekFrom::Start(start)).map_err(Error::Read)?;
    let mut hasher = Sha256::new();
    let mut left = len;
    let mut buf = [0u8; 8192];
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(buf.len()));
        let n = read_some(file, &mut buf[..want])?;
        if n == 0 {
            return Err(Error::Read(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the file shrank while it was read",
            )));
        }
        hasher.update(&buf[..n]);
        let n = u64::try_from(n).unwrap_or(left);
        left = left.saturating_sub(n);
    }
    Ok(arke_core::format::hex(&hasher.finalize()))
}

fn read_some(file: &mut std::fs::File, buf: &mut [u8]) -> Result<usize, Error> {
    loop {
        match file.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(Error::Read(err)),
        }
    }
}

fn size_key(len: u64) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX)
}

fn mtime_millis(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        Description, Error, SAMPLE, SCHEMA_VERSION, SetOutcome, Source, Store, fingerprint_file,
        mtime_millis, size_key,
    };

    fn file(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn schema_starts_at_version_1_and_a_newer_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("nested").join("descriptions.sqlite");
        let store = Store::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        drop(store);
        // Opening again does not try to create the tables a second time.
        let store = Store::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), "1");
        store
            .conn
            .execute(
                "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        drop(store);
        let Err(err) = Store::open(&db) else {
            panic!("a newer schema should be refused");
        };
        match err {
            Error::Schema(version) => assert_eq!(version, "99"),
            other => panic!("expected a schema error, got {other}"),
        }
    }

    #[test]
    fn rename_keeps_the_description_and_an_edit_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("descriptions.sqlite");
        let mut store = Store::open(&db).unwrap();
        let original = file(dir.path(), "notes.txt", b"hello");
        assert_eq!(
            store.set(&original, "a note", Source::Manual).unwrap(),
            SetOutcome::Saved
        );
        let renamed = dir.path().join("renamed.txt");
        std::fs::rename(&original, &renamed).unwrap();
        let got = store.get(&renamed).unwrap().unwrap();
        assert_eq!(got.text, "a note");
        assert_eq!(got.source, Source::Manual);
        std::fs::write(&renamed, b"hello!").unwrap();
        assert!(store.get(&renamed).unwrap().is_none());
    }

    #[test]
    fn the_path_index_is_reused_until_the_size_or_mtime_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("descriptions.sqlite")).unwrap();
        let path = file(dir.path(), "same-size.txt", b"hello");
        store.set(&path, "note", Source::Manual).unwrap();
        // Different bytes, same length: a real edit would be hashed again.
        std::fs::write(&path, b"hellp").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        // Pretend the index was refreshed for this size and mtime without a new hash.
        store
            .conn
            .execute(
                "UPDATE paths SET size = ?1, mtime = ?2",
                rusqlite::params![size_key(meta.len()), mtime_millis(&meta)],
            )
            .unwrap();
        assert_eq!(
            store.get(&path).unwrap().unwrap().text,
            "note",
            "matching size and mtime reuse the stored fingerprint"
        );
        std::fs::write(&path, b"hello!!").unwrap();
        assert!(store.get(&path).unwrap().is_none());
    }

    #[test]
    fn copies_share_a_description_and_empty_files_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("descriptions.sqlite")).unwrap();
        let first = file(dir.path(), "a.txt", b"same");
        let second = file(dir.path(), "b.txt", b"same");
        store.set(&first, "shared", Source::Manual).unwrap();
        assert_eq!(store.get(&second).unwrap().unwrap().text, "shared");
        store.delete(&second).unwrap();
        assert!(
            store.get(&first).unwrap().is_none(),
            "the shared row is gone"
        );

        let empty_one = file(dir.path(), "empty-a", b"");
        let empty_two = file(dir.path(), "empty-b", b"");
        store.set(&empty_one, "only a", Source::Manual).unwrap();
        assert!(store.get(&empty_two).unwrap().is_none());
        assert_eq!(store.get(&empty_one).unwrap().unwrap().text, "only a");
    }

    #[test]
    fn an_automatic_write_does_not_replace_manual_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("descriptions.sqlite")).unwrap();
        let manual = file(dir.path(), "manual.txt", b"one");
        let fresh = file(dir.path(), "fresh.txt", b"two");
        store.set(&manual, "typed", Source::Manual).unwrap();
        assert_eq!(
            store.set(&manual, "from a model", Source::Ai).unwrap(),
            SetOutcome::KeptManual
        );
        assert_eq!(store.get(&manual).unwrap().unwrap().text, "typed");
        assert_eq!(
            store.set(&fresh, "from a model", Source::Ai).unwrap(),
            SetOutcome::Saved
        );
        let ai = store.get(&fresh).unwrap().unwrap();
        assert_eq!(
            ai,
            Description {
                text: "from a model".to_owned(),
                source: Source::Ai,
                updated_at: ai.updated_at,
            }
        );
        assert_eq!(
            store.set(&fresh, "typed over it", Source::Manual).unwrap(),
            SetOutcome::Saved
        );
        assert_eq!(store.get(&fresh).unwrap().unwrap().source, Source::Manual);
    }

    #[test]
    fn a_rename_keeps_the_fingerprint_and_an_edit_changes_it() {
        let dir = tempfile::tempdir().unwrap();
        let small = file(dir.path(), "small.bin", b"abc");
        let small_fp = fingerprint_file(&small, 3).unwrap();
        assert!(small_fp.starts_with("full:3:"), "{small_fp}");
        let renamed = dir.path().join("dir").join("small.bin");
        std::fs::create_dir(renamed.parent().unwrap()).unwrap();
        std::fs::rename(&small, &renamed).unwrap();
        assert_eq!(fingerprint_file(&renamed, 3).unwrap(), small_fp);
        std::fs::write(&renamed, b"ab2").unwrap();
        assert_ne!(fingerprint_file(&renamed, 3).unwrap(), small_fp);

        let mut large = vec![7u8; usize::try_from(SAMPLE * 2 + 16).unwrap()];
        let large_path = file(dir.path(), "large.bin", &large);
        let large_fp = fingerprint_file(&large_path, large.len() as u64).unwrap();
        assert!(large_fp.starts_with("ends:"), "{large_fp}");
        // The uncovered middle of a file larger than 128 KiB is not part of the fingerprint.
        large[usize::try_from(SAMPLE).unwrap() + 4] = 9;
        std::fs::write(&large_path, &large).unwrap();
        assert_eq!(
            fingerprint_file(&large_path, large.len() as u64).unwrap(),
            large_fp
        );
        large[0] = 8;
        std::fs::write(&large_path, &large).unwrap();
        let edited = fingerprint_file(&large_path, large.len() as u64).unwrap();
        assert_ne!(edited, large_fp);
        large[0] = 7;
        let last = large.len() - 1;
        large[last] = 8;
        std::fs::write(&large_path, &large).unwrap();
        assert_ne!(
            fingerprint_file(&large_path, large.len() as u64).unwrap(),
            large_fp
        );

        let empty_one = file(dir.path(), "e1", b"");
        let empty_two = file(dir.path(), "e2", b"");
        let a = fingerprint_file(&empty_one, 0).unwrap();
        let b = fingerprint_file(&empty_two, 0).unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("empty:"), "{a}");
        assert!(b.starts_with("empty:"), "{b}");
    }

    /// What Arke's own copy and its same-volume move do: copy the bytes, then rename. The
    /// description was saved on the original and follows both.
    #[test]
    fn a_copy_and_a_move_keep_the_description() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("descriptions.sqlite")).unwrap();
        let mut bytes = vec![3u8; usize::try_from(SAMPLE * 2 + 8).unwrap()];
        let last = bytes.len() - 1;
        bytes[0] = 1;
        bytes[last] = 2;
        let source = file(dir.path(), "notes.bin", &bytes);
        assert_eq!(
            store.set(&source, "kept", Source::Manual).unwrap(),
            SetOutcome::Saved
        );
        let copied = dir.path().join("copies").join("notes.bin");
        std::fs::create_dir(copied.parent().unwrap()).unwrap();
        std::fs::copy(&source, &copied).unwrap();
        assert_eq!(store.get(&copied).unwrap().unwrap().text, "kept");
        let moved = dir.path().join("moved").join("notes.bin");
        std::fs::create_dir(moved.parent().unwrap()).unwrap();
        std::fs::rename(&copied, &moved).unwrap();
        assert_eq!(store.get(&moved).unwrap().unwrap().text, "kept");
        assert_eq!(
            store.get(&source).unwrap().unwrap().text,
            "kept",
            "the original still has it"
        );
    }

    /// A copy can be indexed while it already has its final size and modification time but not
    /// yet its bytes (what the preview reads if it shows the new file during the copy). The next
    /// read of the finished file has to find the description, not the partial fingerprint.
    #[test]
    fn a_partial_copy_indexed_under_the_final_stamp_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("descriptions.sqlite")).unwrap();
        let mut bytes = vec![1u8; usize::try_from(SAMPLE * 2 + 32).unwrap()];
        bytes[0] = 4;
        let last = bytes.len() - 1;
        bytes[last] = 5;
        let source = file(dir.path(), "source.bin", &bytes);
        store.set(&source, "kept", Source::Manual).unwrap();

        let mut partial = bytes.clone();
        partial[last] = 9;
        let dest = dir.path().join("dest.bin");
        std::fs::write(&dest, &partial).unwrap();
        assert!(store.get(&dest).unwrap().is_none());
        std::fs::write(&dest, &bytes).unwrap();
        let meta = std::fs::metadata(&dest).unwrap();
        // The partial read's row would keep winning while this stamp matches, which is what a
        // copy does when it sets the size and the source's modification time before the bytes.
        let indexed = store
            .conn
            .execute(
                "UPDATE paths SET size = ?1, mtime = ?2",
                rusqlite::params![size_key(meta.len()), mtime_millis(&meta)],
            )
            .unwrap();
        assert!(indexed >= 1, "the partial read was indexed");
        assert_eq!(store.get(&dest).unwrap().unwrap().text, "kept");
    }
}
