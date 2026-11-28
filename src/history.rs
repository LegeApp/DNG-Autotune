//! Encode history: which sources were encoded before, when, and to where.
//!
//! A per-user SQLite database holds one current row per source *content*
//! (its SHA-256), so a file that was moved or renamed is still recognised.
//! The command line records every successful encode and notes (or, with
//! `--skip-encoded`, skips) sources encoded before; the GUI checks the files
//! of a batch when it is queued and asks whether to skip them.
//!
//! Hashing a 50 MB RAW costs far less than developing it, but not nothing
//! over a whole folder, so a second table remembers each path's size,
//! modification time and hash: an unchanged file is identified without
//! being read again. Any change of size or mtime re-hashes it.
//!
//! Nothing rendered depends on this module. A database that cannot be opened
//! never fails an encode: callers report it once and carry on without
//! history.
//!
//! ```no_run
//! use raw_autotune::history::{HistoryStore, describe};
//!
//! let store = HistoryStore::open_default()?;
//! let (_, prior) = store.find_path("DSC0001.ARW".as_ref())?;
//! if let Some(prior) = prior {
//!     println!("{}", describe(&prior)); // encoded before on 2026-11-02, saved to …
//! }
//! # anyhow::Ok(())
//! ```

use crate::types::OutputFormat;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Environment variable naming the database file to use instead of the
/// per-user default. Tests and CI set it so the real history is never
/// touched.
pub const DATABASE_ENV: &str = "RAW_AUTOTUNE_HISTORY_DB";

/// The schema this build writes, kept in SQLite's `user_version`. A database
/// from a newer build is refused rather than guessed at.
pub const SCHEMA_VERSION: i32 = 1;

/// How long a writer waits for another process (the GUI and a CLI run, say)
/// to release the database before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// What a batch does with encode history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HistoryMode {
    /// Neither read nor write the database. The library default, so an
    /// embedder (or a test) never touches the user's history unasked.
    #[default]
    Off,
    /// Record every successful encode and note sources encoded before. What
    /// the command line does unless `--no-history` is given.
    Note,
    /// As [`HistoryMode::Note`], but skip sources encoded before
    /// (`--skip-encoded`).
    Skip,
}

/// Encode-history settings of a run. Not part of the serialized
/// [`crate::RunOptions`]: where history lives is the caller's business, not
/// a preset's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryOptions {
    pub mode: HistoryMode,
    /// The database file; `None` means [`default_database_path`].
    pub database: Option<PathBuf>,
}

impl HistoryOptions {
    /// Record and note, in the default database.
    pub fn note() -> Self {
        Self {
            mode: HistoryMode::Note,
            database: None,
        }
    }

    /// The database this run would use, if any can be named.
    pub fn database_path(&self) -> Option<PathBuf> {
        self.database.clone().or_else(default_database_path)
    }
}

/// The per-user database: `$RAW_AUTOTUNE_HISTORY_DB` when set and not
/// empty, otherwise `encode-history.sqlite3` in the platform data directory
/// (`~/.local/share/raw-autotune` on Linux, `%APPDATA%\raw-autotune\data` on
/// Windows, `~/Library/Application Support/raw-autotune` on macOS). `None`
/// when the platform names no home directory.
pub fn default_database_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(DATABASE_ENV).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    directories::ProjectDirs::from("", "", "raw-autotune")
        .map(|dirs| dirs.data_dir().join("encode-history.sqlite3"))
}

/// A source file identified by content, with the size and modification time
/// it had when it was identified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceId {
    /// Absolute path (not canonicalized: symlinks are kept as given).
    pub path: PathBuf,
    /// Lower-case hex SHA-256 of the file's bytes.
    pub sha256: String,
    pub size: u64,
    /// Nanoseconds since the Unix epoch; `None` where the platform reports
    /// none, which disables the shortcut for this file.
    pub mtime_ns: Option<i64>,
    /// Whether the file was read to identify it (`false`: the remembered
    /// hash of an unchanged path was used).
    pub hashed: bool,
}

/// One encode of a source, as the history keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeRecord {
    pub sha256: String,
    /// Where the source was when it was encoded; it may have moved since.
    pub source_path: PathBuf,
    pub source_size: u64,
    pub source_mtime_ns: Option<i64>,
    pub output_path: PathBuf,
    /// [`OutputFormat::as_str`]: `jxl`, `jpeg`, `tiff` or `png`.
    pub format: String,
    /// JPEG quality or JPEG XL SSIMULACRA2 score; `None` for TIFF and PNG.
    pub quality: Option<u8>,
    /// TIFF, PNG and JPEG XL at 100.
    pub lossless: bool,
    /// Seconds since the Unix epoch, UTC.
    pub encoded_at: i64,
    /// The `raw-autotune` version that encoded it.
    pub tool_version: String,
}

impl EncodeRecord {
    /// The record of encoding `source` to `output` now. `quality` is the
    /// JPEG quality or JPEG XL score the job used; it is ignored for TIFF
    /// and PNG.
    pub fn new(source: &SourceId, output: &Path, format: OutputFormat, quality: u8) -> Self {
        Self::at(source, output, format, quality, now_unix())
    }

    /// [`EncodeRecord::new`] at an explicit time, for tests and replays.
    pub fn at(
        source: &SourceId,
        output: &Path,
        format: OutputFormat,
        quality: u8,
        encoded_at: i64,
    ) -> Self {
        let (quality, lossless) = match format {
            OutputFormat::Jpeg => (Some(quality), false),
            OutputFormat::Jxl => (Some(quality), quality >= 100),
            OutputFormat::Tiff | OutputFormat::Png => (None, true),
        };
        Self {
            sha256: source.sha256.clone(),
            source_path: source.path.clone(),
            source_size: source.size,
            source_mtime_ns: source.mtime_ns,
            output_path: absolute(output),
            format: format.as_str().to_string(),
            quality,
            lossless,
            encoded_at,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// The per-user encode history. One connection; callers decide threading
/// (the store is `Send`, not `Sync`).
pub struct HistoryStore {
    conn: Connection,
    path: PathBuf,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl HistoryStore {
    /// Open (creating it and its parent folders if needed) the database at
    /// [`default_database_path`].
    pub fn open_default() -> Result<Self> {
        let path = default_database_path()
            .context("no per-user data directory; set RAW_AUTOTUNE_HISTORY_DB")?;
        Self::open(path)
    }

    /// Open (creating it and its parent folders if needed) the database at
    /// `path`. WAL journaling and a busy timeout let the GUI and a CLI run
    /// share it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let conn = Connection::open(&path)
            .with_context(|| format!("cannot open encode history {}", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // WAL can be refused (some network file systems); the busy timeout
        // still serializes writers, so that is not an error.
        let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        });
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let store = Self { conn, path };
        store
            .migrate()
            .with_context(|| format!("encode history {}", store.path.display()))?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "written by a newer raw-autotune (schema {version}, this build reads {SCHEMA_VERSION})"
            );
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        // `IF NOT EXISTS` and an immediate transaction make two processes
        // creating the schema at once harmless.
        self.conn.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS encodes (
                 sha256          TEXT PRIMARY KEY NOT NULL,
                 source_path     TEXT NOT NULL,
                 source_size     INTEGER NOT NULL,
                 source_mtime_ns INTEGER,
                 output_path     TEXT NOT NULL,
                 format          TEXT NOT NULL,
                 quality         INTEGER,
                 lossless        INTEGER NOT NULL,
                 encoded_at      INTEGER NOT NULL,
                 tool_version    TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS source_hashes (
                 path     TEXT PRIMARY KEY NOT NULL,
                 size     INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL,
                 sha256   TEXT NOT NULL
             );
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
        Ok(())
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The hash remembered for `path` if its size and mtime still match.
    fn remembered(&self, path: &str, size: u64, mtime_ns: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sha256 FROM source_hashes WHERE path = ?1 AND size = ?2 AND mtime_ns = ?3",
                params![path, size as i64, mtime_ns],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn remember(&self, source: &SourceId) -> Result<()> {
        let (Some(path), Some(mtime_ns)) = (source.path.to_str(), source.mtime_ns) else {
            return Ok(());
        };
        self.conn.execute(
            "INSERT INTO source_hashes (path, size, mtime_ns, sha256) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(path) DO UPDATE SET
                 size = excluded.size, mtime_ns = excluded.mtime_ns, sha256 = excluded.sha256",
            params![path, source.size as i64, mtime_ns, source.sha256],
        )?;
        Ok(())
    }

    /// Identify `source` by content: the remembered hash when its path,
    /// size and mtime are unchanged, otherwise by reading it (and
    /// remembering the result).
    pub fn identify(&self, source: &Path) -> Result<SourceId> {
        let stamp = Stamp::of(source)?;
        if let Some(sha256) = self.cached(&stamp)? {
            return Ok(stamp.into_id(sha256, false));
        }
        let id = stamp.into_id(sha256_file(source)?, true);
        self.remember(&id)?;
        Ok(id)
    }

    fn cached(&self, stamp: &Stamp) -> Result<Option<String>> {
        match (stamp.path.to_str(), stamp.mtime_ns) {
            (Some(path), Some(mtime_ns)) => self.remembered(path, stamp.size, mtime_ns),
            _ => Ok(None),
        }
    }

    /// [`HistoryStore::identify`] for many files, in order. Files the
    /// shortcut cannot identify are hashed in parallel.
    pub fn identify_all(&self, sources: &[PathBuf]) -> Vec<Result<SourceId>> {
        let stamps: Vec<Result<(Stamp, Option<String>)>> = sources
            .iter()
            .map(|source| {
                let stamp = Stamp::of(source)?;
                let cached = self.cached(&stamp)?;
                Ok((stamp, cached))
            })
            .collect();
        let ids: Vec<Result<SourceId>> = stamps
            .into_par_iter()
            .map(|stamp| {
                let (stamp, cached) = stamp?;
                Ok(match cached {
                    Some(sha256) => stamp.into_id(sha256, false),
                    None => {
                        let sha256 = sha256_file(&stamp.path)?;
                        stamp.into_id(sha256, true)
                    }
                })
            })
            .collect();
        for id in ids.iter().flatten().filter(|id| id.hashed) {
            // A cache that cannot be written only costs a re-hash next time.
            let _ = self.remember(id);
        }
        ids
    }

    /// The current encode of the content `sha256`, if any.
    pub fn find(&self, sha256: &str) -> Result<Option<EncodeRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sha256, source_path, source_size, source_mtime_ns, output_path, format,
                        quality, lossless, encoded_at, tool_version
                 FROM encodes WHERE sha256 = ?1",
                params![sha256],
                |row| {
                    Ok(EncodeRecord {
                        sha256: row.get(0)?,
                        source_path: PathBuf::from(row.get::<_, String>(1)?),
                        source_size: row.get::<_, i64>(2)? as u64,
                        source_mtime_ns: row.get(3)?,
                        output_path: PathBuf::from(row.get::<_, String>(4)?),
                        format: row.get(5)?,
                        quality: row.get::<_, Option<i64>>(6)?.map(|q| q.clamp(0, 255) as u8),
                        lossless: row.get(7)?,
                        encoded_at: row.get(8)?,
                        tool_version: row.get(9)?,
                    })
                },
            )
            .optional()?)
    }

    /// Identify `source` (see [`HistoryStore::identify`]) and look up its
    /// current encode.
    pub fn find_path(&self, source: &Path) -> Result<(SourceId, Option<EncodeRecord>)> {
        let id = self.identify(source)?;
        let prior = self.find(&id.sha256)?;
        Ok((id, prior))
    }

    /// Make `record` the current encode of its content, replacing any
    /// earlier one, and remember its source's hash for the shortcut.
    pub fn record(&self, record: &EncodeRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO encodes (sha256, source_path, source_size, source_mtime_ns, output_path,
                                  format, quality, lossless, encoded_at, tool_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(sha256) DO UPDATE SET
                 source_path = excluded.source_path, source_size = excluded.source_size,
                 source_mtime_ns = excluded.source_mtime_ns, output_path = excluded.output_path,
                 format = excluded.format, quality = excluded.quality,
                 lossless = excluded.lossless, encoded_at = excluded.encoded_at,
                 tool_version = excluded.tool_version",
            params![
                record.sha256,
                record.source_path.to_string_lossy(),
                record.source_size as i64,
                record.source_mtime_ns,
                record.output_path.to_string_lossy(),
                record.format,
                record.quality.map(i64::from),
                record.lossless,
                record.encoded_at,
                record.tool_version,
            ],
        )?;
        self.remember(&SourceId {
            path: record.source_path.clone(),
            sha256: record.sha256.clone(),
            size: record.source_size,
            mtime_ns: record.source_mtime_ns,
            hashed: false,
        })
    }

    /// How many contents have a current encode.
    pub fn len(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM encodes", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Whether no encode is recorded.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// A file's path, size and mtime: what the shortcut compares.
struct Stamp {
    path: PathBuf,
    size: u64,
    mtime_ns: Option<i64>,
}

impl Stamp {
    fn of(source: &Path) -> Result<Self> {
        let metadata = std::fs::metadata(source)
            .with_context(|| format!("cannot read {}", source.display()))?;
        anyhow::ensure!(metadata.is_file(), "not a file: {}", source.display());
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_nanos()).ok());
        Ok(Self {
            path: absolute(source),
            size: metadata.len(),
            mtime_ns,
        })
    }

    fn into_id(self, sha256: String, hashed: bool) -> SourceId {
        SourceId {
            path: self.path,
            sha256,
            size: self.size,
            mtime_ns: self.mtime_ns,
            hashed,
        }
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// SHA-256 of a file in lower-case hex, read in 1 MiB pieces so a large
/// RAW is never held in memory.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Seconds since the Unix epoch, now.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// The proleptic Gregorian date `days` after 1970-01-01 (negative: before),
/// as `(year, month, day)`. Howard Hinnant's `civil_from_days`.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `YYYY-MM-DD` (UTC) of a Unix time in seconds.
pub fn format_date(unix_secs: i64) -> String {
    let (year, month, day) = civil_from_days(unix_secs.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

/// `encoded before on 2026-11-02, saved to D:\Photos\jxl\IMG_0412.jxl (JPEG
/// XL, score 90)`, with a note when that output is no longer on disk.
pub fn describe(record: &EncodeRecord) -> String {
    describe_with(record, record.output_path.exists())
}

/// [`describe`] with the existence of the earlier output given, not checked.
pub fn describe_with(record: &EncodeRecord, output_exists: bool) -> String {
    let format = match record.format.as_str() {
        "jxl" => "JPEG XL",
        "jpeg" => "JPEG",
        "tiff" => "TIFF",
        "png" => "PNG",
        other => other,
    };
    let settings = match (record.format.as_str(), record.quality, record.lossless) {
        (_, _, true) if matches!(record.format.as_str(), "tiff" | "png") => format.to_string(),
        (_, _, true) => format!("{format}, lossless"),
        ("jxl", Some(quality), false) => format!("{format}, score {quality}"),
        (_, Some(quality), false) => format!("{format}, quality {quality}"),
        (_, None, false) => format.to_string(),
    };
    let mut line = format!(
        "encoded before on {}, saved to {} ({settings})",
        format_date(record.encoded_at),
        record.output_path.display()
    );
    if !output_exists {
        line.push_str("; that file no longer exists");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh scratch directory under the system temp dir.
    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "raw-autotune-encode-history-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).expect("write fixture");
    }

    #[test]
    fn encode_history_dates_are_civil_utc_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(59), (1970, 3, 1));
        // 2000 is a leap year (divisible by 400), 1900 and 2100 are not.
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(-25_508), (1900, 3, 1));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(-1), "1969-12-31");
        // 2026-11-02T23:59:59Z and the second after it.
        assert_eq!(format_date(1_793_663_999), "2026-11-02");
        assert_eq!(format_date(1_793_664_000), "2026-11-03");
        // Every day round-trips through a simple forward count.
        let (mut year, mut month, mut day) = (1970_i64, 1_u32, 1_u32);
        for days in 0..(400 * 366) {
            assert_eq!(civil_from_days(days), (year, month, day), "day {days}");
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            let length = match month {
                2 if leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            day += 1;
            if day > length {
                day = 1;
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
            }
        }
    }

    #[test]
    fn encode_history_hashes_files_by_streaming_reads() {
        let dir = scratch("hash");
        let empty = dir.join("empty");
        write(&empty, b"");
        assert_eq!(
            sha256_file(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let abc = dir.join("abc");
        write(&abc, b"abc");
        assert_eq!(
            sha256_file(&abc).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Larger than one read buffer: the pieces must chain.
        let big = dir.join("big");
        let bytes: Vec<u8> = (0..(3 << 20) + 17).map(|i| (i % 251) as u8).collect();
        write(&big, &bytes);
        let expected: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(sha256_file(&big).unwrap(), expected);
    }

    #[test]
    fn encode_history_round_trips_one_current_row_per_content() {
        let dir = scratch("round-trip");
        let store = HistoryStore::open(dir.join("db").join("history.sqlite3")).unwrap();
        assert!(store.is_empty().unwrap());
        let source = dir.join("IMG_0412.ARW");
        write(&source, b"raw bytes");
        let id = store.identify(&source).unwrap();
        assert!(id.hashed);
        assert!(store.find(&id.sha256).unwrap().is_none());

        let output = dir.join("IMG_0412.jxl");
        let first = EncodeRecord::at(&id, &output, OutputFormat::Jxl, 90, 1_793_620_000);
        store.record(&first).unwrap();
        assert_eq!(store.find(&id.sha256).unwrap().as_ref(), Some(&first));
        assert_eq!(first.quality, Some(90));
        assert!(!first.lossless);
        assert_eq!(first.tool_version, env!("CARGO_PKG_VERSION"));

        // Encoding the same content again replaces the row.
        let again = EncodeRecord::at(
            &id,
            &dir.join("a.tif"),
            OutputFormat::Tiff,
            90,
            1_793_700_000,
        );
        store.record(&again).unwrap();
        assert_eq!(store.len().unwrap(), 1);
        let current = store.find(&id.sha256).unwrap().unwrap();
        assert_eq!(current, again);
        assert_eq!(current.quality, None);
        assert!(current.lossless);

        // A second store on the same file (another process) sees it.
        drop(store);
        let reopened = HistoryStore::open(dir.join("db").join("history.sqlite3")).unwrap();
        assert_eq!(reopened.find(&id.sha256).unwrap(), Some(again));
    }

    #[test]
    fn encode_history_recognises_a_renamed_and_moved_source() {
        let dir = scratch("moved");
        let store = HistoryStore::open(dir.join("history.sqlite3")).unwrap();
        let source = dir.join("IMG_0412.ARW");
        write(&source, b"the same capture");
        let id = store.identify(&source).unwrap();
        let output = dir.join("IMG_0412.jxl");
        write(&output, b"encoded");
        store
            .record(&EncodeRecord::at(
                &id,
                &output,
                OutputFormat::Jxl,
                90,
                1_793_620_000,
            ))
            .unwrap();

        let moved_dir = dir.join("elsewhere");
        std::fs::create_dir_all(&moved_dir).unwrap();
        let moved = moved_dir.join("holiday-1.arw");
        std::fs::rename(&source, &moved).unwrap();

        let (moved_id, prior) = store.find_path(&moved).unwrap();
        assert!(moved_id.hashed, "a new path has nothing to short-cut");
        let prior = prior.expect("the content was encoded before");
        assert_eq!(prior.output_path, std::path::absolute(&output).unwrap());
        assert_eq!(
            describe(&prior),
            format!(
                "encoded before on 2026-11-02, saved to {} (JPEG XL, score 90)",
                std::path::absolute(&output).unwrap().display()
            )
        );
        std::fs::remove_file(&output).unwrap();
        assert!(describe(&prior).ends_with("; that file no longer exists"));
    }

    #[test]
    fn encode_history_shortcut_skips_rehashing_until_the_content_changes() {
        let dir = scratch("shortcut");
        let store = HistoryStore::open(dir.join("history.sqlite3")).unwrap();
        let source = dir.join("a.dng");
        write(&source, b"first version");
        let first = store.identify(&source).unwrap();
        assert!(first.hashed);
        let second = store.identify(&source).unwrap();
        assert!(
            !second.hashed,
            "unchanged path, size and mtime use the cache"
        );
        assert_eq!(second.sha256, first.sha256);
        let all = store.identify_all(std::slice::from_ref(&source));
        assert!(!all[0].as_ref().unwrap().hashed);

        // New content of a different size: re-hashed.
        write(&source, b"second, longer version");
        let changed = store.identify(&source).unwrap();
        assert!(changed.hashed);
        assert_ne!(changed.sha256, first.sha256);

        // Same size, different mtime: re-hashed too.
        write(&source, b"third, longer  version");
        let file = std::fs::File::options().write(true).open(&source).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        drop(file);
        let touched = store.identify(&source).unwrap();
        assert!(touched.hashed);
        assert_ne!(touched.sha256, changed.sha256);
        assert_eq!(touched.sha256, sha256_file(&source).unwrap());

        // The parallel path hashes misses and reports unreadable files.
        let other = dir.join("b.dng");
        write(&other, b"other");
        let missing = dir.join("missing.dng");
        let all = store.identify_all(&[source.clone(), other.clone(), missing]);
        assert!(!all[0].as_ref().unwrap().hashed);
        assert!(all[1].as_ref().unwrap().hashed);
        assert!(all[2].is_err());
        assert!(!store.identify(&other).unwrap().hashed);
    }

    #[test]
    fn encode_history_unopenable_database_is_an_error_not_a_panic() {
        let dir = scratch("unopenable");
        // A file where the parent folder should be.
        let blocker = dir.join("not-a-folder");
        write(&blocker, b"x");
        assert!(HistoryStore::open(blocker.join("history.sqlite3")).is_err());
        // A folder where the database file should be.
        assert!(HistoryStore::open(&dir).is_err());
        // A database from a newer build.
        let newer = dir.join("newer.sqlite3");
        Connection::open(&newer)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let error = HistoryStore::open(&newer).unwrap_err();
        assert!(format!("{error:#}").contains("newer raw-autotune"));
    }

    #[test]
    fn encode_history_describes_each_format() {
        let id = SourceId {
            path: PathBuf::from("/photos/a.arw"),
            sha256: "00".into(),
            size: 1,
            mtime_ns: Some(1),
            hashed: true,
        };
        let line = |format, quality| {
            describe_with(
                &EncodeRecord::at(&id, Path::new("/out/a"), format, quality, 0),
                true,
            )
        };
        let out = std::path::absolute("/out/a").unwrap();
        let out = out.display();
        assert_eq!(
            line(OutputFormat::Jpeg, 95),
            format!("encoded before on 1970-01-01, saved to {out} (JPEG, quality 95)")
        );
        assert_eq!(
            line(OutputFormat::Jxl, 100),
            format!("encoded before on 1970-01-01, saved to {out} (JPEG XL, lossless)")
        );
        assert_eq!(
            line(OutputFormat::Png, 50),
            format!("encoded before on 1970-01-01, saved to {out} (PNG)")
        );
    }

    #[test]
    fn encode_history_env_override_names_the_database() {
        // Only read here, so the test is safe to run beside others; the
        // batch tests pass explicit paths instead of setting it.
        if let Some(value) = std::env::var_os(DATABASE_ENV).filter(|v| !v.is_empty()) {
            assert_eq!(default_database_path(), Some(PathBuf::from(value)));
        } else if let Some(path) = default_database_path() {
            assert!(path.ends_with("encode-history.sqlite3"));
        }
        let explicit = HistoryOptions {
            mode: HistoryMode::Note,
            database: Some(PathBuf::from("/tmp/x.sqlite3")),
        };
        assert_eq!(
            explicit.database_path(),
            Some(PathBuf::from("/tmp/x.sqlite3"))
        );
    }
}
