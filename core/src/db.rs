use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::types::{FileIngest, FileKind, FileQuick, FileRow, FileStat, SidecarMeta, ThumbState};

// Cache schema version. Bumping it invalidates the whole cache (DB is deleted
// and rebuilt, and `will_recreate` clears the ephemeral quick-thumb cache).
// v3: one-time invalidation to purge stale thumbs/q/<file_id> entries left by
//     pre-fix builds, which the id-route served as other folders' thumbnails.
// v4: added files.edit_digest, cached from the sidecar
//     edit log the same way has_edits already is.
// v5: added folders.display_name and folders.date_override,
//     the folder-metadata cache read by the flat folder view.
// v6: added files.lat/lon, the EXIF GPS index. v7: added files.hidden, mirrored
// from the sidecar. v8: folders.description, files.date_override and
//     files.updated_at (for "Recently Updated"), all sidecar mirrors.
// v9: file_tags: sidecar tags (source 0) and file-embedded
//     IPTC/XMP keywords (source 1).
// v10: files.user_lat/user_lon/loc_source: the sidecar
//      location, which wins over the EXIF lat/lon in every listing.
//
// v11: folders.hidden, mirrored from the sidecar folder object. v12:
// files.place, nearest GeoNames city, cached at ingest. v13: salvaged_hashes,
// content hashes carried across a wipe. v14: files.duration_ms, a video's
// length; kind 2 is a video.
const CURRENT_VERSION: i64 = 14;

const SCHEMA_SQL: &str = "
-- Filled only by open_or_recreate from the DB it is about to wipe. The stat
-- pass's insert reads it, so an unchanged file comes back with its hash
-- instead of waiting for a full re-read. `path` is
-- folders.path || '/' || files.name, composed in SQL on both sides so no
-- Rust path joining is involved. Rows are never deleted; the next wipe
-- drops the table with the DB.
CREATE TABLE salvaged_hashes (
  path  TEXT PRIMARY KEY,
  size  INTEGER NOT NULL,
  mtime INTEGER NOT NULL,
  hash  TEXT NOT NULL
);
CREATE TABLE roots (
  id         INTEGER PRIMARY KEY,
  path       TEXT NOT NULL UNIQUE,
  marker     TEXT,
  online     INTEGER NOT NULL DEFAULT 1,
  added_at   INTEGER NOT NULL
);

CREATE TABLE folders (
  id             INTEGER PRIMARY KEY,
  root_id        INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
  path           TEXT NOT NULL UNIQUE,
  sidecar_mtime  INTEGER,
  last_scanned   INTEGER,
  -- Cache of the sidecar's top-level `folder` object, kept in
  -- sync by the scanner's sidecar reconcile and by set_folder_meta. NULL
  -- means no override; the flat folder view falls back to file dates.
  display_name   TEXT,
  date_override  INTEGER,
  description    TEXT,
  -- The sidecar folder object's `hidden`; a hidden folder's
  -- photos are left out of every view unless show_hidden().
  hidden         INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE files (
  id           INTEGER PRIMARY KEY,
  folder_id    INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
  name         TEXT NOT NULL,
  size         INTEGER NOT NULL,
  mtime        INTEGER NOT NULL,
  hash         TEXT,
  kind         INTEGER NOT NULL DEFAULT 0,
  taken_at     INTEGER,
  width        INTEGER,
  height       INTEGER,
  orientation  INTEGER,
  rating       INTEGER NOT NULL DEFAULT 0,
  caption      TEXT,
  has_edits    INTEGER NOT NULL DEFAULT 0,
  edit_digest  TEXT,
  thumb_state  INTEGER NOT NULL DEFAULT 0,
  lat          REAL,
  lon          REAL,
  hidden       INTEGER NOT NULL DEFAULT 0,
  date_override INTEGER,
  updated_at   INTEGER,
  user_lat     REAL,
  user_lon     REAL,
  loc_source   TEXT,
  -- Name + Admin1 (comma-joined) of the nearest GeoNames city to
  -- COALESCE(user, EXIF) coordinates; UNKNOWN_PLACE when located but out of
  -- range, NULL when there are no coordinates. Recomputed by `refresh_place`
  -- wherever lat/lon/user_lat/user_lon change.
  place        TEXT,
  -- A video's length from ffprobe; NULL for a photo.
  duration_ms  INTEGER,
  UNIQUE (folder_id, name)
);
CREATE INDEX files_hash     ON files(hash);
CREATE INDEX files_taken_at ON files(taken_at);
CREATE INDEX files_rating   ON files(rating);
CREATE INDEX files_geo      ON files(lat, lon);
CREATE INDEX files_place    ON files(place);

-- One row per (file, tag, source). source 0 = the sidecar's
-- tags (the user's, removable), 1 = keywords embedded in the file (IPTC
-- Keywords / XMP dc:subject, read at scan time, never written back).
CREATE TABLE file_tags (
  file_id  INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  tag      TEXT NOT NULL,
  source   INTEGER NOT NULL,
  PRIMARY KEY (file_id, tag, source)
);
CREATE INDEX file_tags_tag ON file_tags(tag COLLATE NOCASE);

CREATE TABLE albums (
  id       TEXT PRIMARY KEY,
  name     TEXT NOT NULL,
  updated  INTEGER NOT NULL
);
CREATE TABLE album_files (
  album_id  TEXT NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
  hash      TEXT NOT NULL,
  position  INTEGER NOT NULL,
  PRIMARY KEY (album_id, position)
);

-- FTS5 external-content table over files.caption.
-- External-content means the text is stored in `files`; FTS5 stores only the
-- index, so the index size is small and the stat-pass upserts don't touch it.
CREATE VIRTUAL TABLE files_fts USING fts5(
  caption,
  content = 'files',
  content_rowid = 'id'
);

-- INSERT: index only rows that already have a caption (rare — most inserts
-- arrive from the stat pass with caption NULL, so this avoids putting any FTS
-- write on the scan hot path).
CREATE TRIGGER files_fts_ai AFTER INSERT ON files
WHEN new.caption IS NOT NULL BEGIN
  INSERT INTO files_fts(rowid, caption) VALUES (new.id, new.caption);
END;

-- UPDATE OF caption: fires only when the caption column is in the SET list,
-- so the stat-pass upsert (which sets size/mtime/hash but not caption) never
-- triggers it.  Handles all NULL/text transitions: delete the old term set
-- (when old caption was non-NULL) then insert the new (when new caption is
-- non-NULL).
CREATE TRIGGER files_fts_au AFTER UPDATE OF caption ON files BEGIN
  INSERT INTO files_fts(files_fts, rowid, caption)
    SELECT 'delete', old.id, old.caption WHERE old.caption IS NOT NULL;
  INSERT INTO files_fts(rowid, caption)
    SELECT new.id, new.caption WHERE new.caption IS NOT NULL;
END;

-- DELETE: remove from FTS index when a captioned file is deleted.
CREATE TRIGGER files_fts_ad AFTER DELETE ON files
WHEN old.caption IS NOT NULL BEGIN
  INSERT INTO files_fts(files_fts, rowid, caption)
    VALUES ('delete', old.id, old.caption);
END;
";

// ── Request/response types ────────────────────────────────────────────────────

type Reply<T> = SyncSender<rusqlite::Result<T>>;

enum Req {
    AddRoot { path: PathBuf, marker: Option<String>, reply: Reply<i64> },
    SetRootOnline { id: i64, online: bool, reply: Reply<()> },
    /// Delete a root row. `folders` and `files` cascade (`ON DELETE CASCADE`,
    /// `foreign_keys=ON` in `apply_pragmas`). Callers that need to sweep cached
    /// thumbs must read the affected files' hashes *before* sending this -- once
    /// it runs there is no row left to read.
    DeleteRoot { id: i64, reply: Reply<()> },
    UpsertFolder { root_id: i64, path: PathBuf, reply: Reply<(i64, Option<i64>)> },
    SetFolderSidecarMtime { id: i64, mtime: Option<i64>, reply: Reply<()> },
    /// Cache a folder's sidecar `folder` override into `folders.display_name`/
    /// `date_override`. `(None, None)` clears both, which is what a removed
    /// override reconciles to.
    SetFolderMeta { folder_id: i64, display_name: Option<String>, date_override: Option<i64>, description: Option<String>, hidden: bool, reply: Reply<()> },
    SetFolderLastScanned { id: i64, ts: i64, reply: Reply<()> },
    UpsertFilesStat { stats: Vec<FileStat>, reply: Reply<Vec<i64>> },
    UpdateFileIngest { ingest: FileIngest, reply: Reply<()> },
    UpdateFileQuickBatch { items: Vec<FileQuick>, reply: Reply<()> },
    ApplySidecarMeta { folder_id: i64, metas: Vec<SidecarMeta>, reply: Reply<()> },
    DeleteFile { id: i64, reply: Reply<()> },
    /// Repoint a file row at another folder after an on-disk move. The id, hash
    /// and every hash-keyed thing survive.
    SetFileFolder { id: i64, folder_id: i64, reply: Reply<()> },
    /// Delete a folder row. Files FK-cascade, but callers that care about
    /// per-file cache cleanup should call `delete_file` for each row first
    /// (see `scanner::prune_gone_folder`).
    DeleteFolder { id: i64, reply: Reply<()> },
    RenameFile { id: i64, new_folder_id: i64, new_name: String, reply: Reply<()> },
    /// Persist a newly-computed SHA-1 hash for a file (on-demand, before first sidecar write).
    SetFileHash { id: i64, hash: String, reply: Reply<()> },
    /// Update rating/caption/has_edits in the files table AND folders.sidecar_mtime
    /// in one transaction, after a successful sidecar write.  This prevents a
    /// self-triggered reconcile loop: the scanner compares disk mtime to
    /// folders.sidecar_mtime; they agree because we set them simultaneously.
    UpdateFileMeta {
        file_id: i64,
        folder_id: i64,
        rating: i64,
        caption: Option<String>,
        has_edits: bool,
        edit_digest: Option<String>,
        hidden: bool,
        date_override: Option<i64>,
        updated_at: Option<i64>,
        tags: Vec<String>,
        location: Option<(f64, f64, String)>,
        sidecar_mtime: i64,
        reply: Reply<()>,
    },
    /// Replace one album's mirror row and its `album_files` rows wholesale, in
    /// album order. Used after every album mutation (create/rename/ add/remove)
    /// -- same "JSON first, then mirror" order-of-truth as the sidecar path,
    /// called only after the JSON write succeeds.
    UpsertAlbumMirror { id: String, name: String, updated: i64, hashes: Vec<String>, reply: Reply<()> },
    /// Delete an album's mirror row; `album_files` rows cascade via the FK
    /// (foreign_keys=ON, applied to every connection including this writer's).
    DeleteAlbumMirror { id: String, reply: Reply<()> },
    /// Startup rebuild: replace the whole mirror from every album loaded off
    /// disk in one transaction. Each tuple is (id, name, updated_ms,
    /// hashes-in-album-order).
    RebuildAlbumsMirror { albums: Vec<(String, String, i64, Vec<String>)>, reply: Reply<()> },
}

// ── Read-only result types ────────────────────────────────────────────────────

/// (hash, thumb_state) for the id-route fallback in the thumb protocol.
pub type FileThumbInfo = (Option<String>, ThumbState);

/// Data resolved in step 1 of the sidecar write path.
pub struct FileMeta {
    /// Absolute folder path (the directory containing the file).
    pub folder_path: String,
    /// File name within the folder.
    pub name: String,
    /// Folder row id (needed to update sidecar_mtime).
    pub folder_id: i64,
    /// SHA-1 hash, or None if the quality pass has not run yet.
    pub hash: Option<String>,
}

// ── Library view row type ─────────────────────────────────────────────────────

/// One entry in the library scroll structure: a folder with at least one file.
///
/// Returned by `list_library_sections` — the whole-library structure query used
/// by the library grid to build the virtual scroll without loading file rows.
#[derive(Debug, Clone, Serialize)]
pub struct SectionRow {
    pub folder_id: i64,
    pub path: String,
    pub count: i64,
    /// How many of `count` are videos.
    pub videos: i64,
    /// `folders.display_name` -- the sidecar `folder.name` override, cached.
    pub display_name: Option<String>,
    /// `COALESCE(folder date_override, MIN(photo date_override or taken_at))`.
    /// Wall-clock time stored as if it were UTC, so format it without a zone
    /// shift. `None` when nothing in the folder is dated; mtime is a true
    /// instant and is not mixed in.
    pub date: Option<i64>,
    /// `MAX(mtime)`, Unix ms -- the "recent changes" sort.
    pub recent: Option<i64>,
    /// `folders.description` -- the sidecar `folder.description`, cached
    /// (Picasa's "Add a description" under the folder header).
    pub description: Option<String>,
    /// `folders.hidden`. Only ever true in a listing while Hidden Pictures is
    /// on, since a hidden folder's photos are otherwise gated out and the
    /// section with them.
    pub hidden: bool,
}

// ── Search filter ────────────────────────────────────

/// Parameters for `search_files`.  All fields are optional; the SQL is built
/// dynamically from whichever are present.  An all-empty filter returns an
/// empty vec — the browse path (`list_files_ordered`) handles that case.
#[derive(Debug, Default, Deserialize)]
pub struct SearchFilter {
    /// Whitespace-tokenised query, ANDed across tokens.  Each token must hit the
    /// caption (FTS prefix match), the filename, or the folder path. None/empty
    /// = no text filter.
    pub text: Option<String>,
    /// Minimum star rating (1–5).  None / 0 = no rating filter.
    pub min_rating: Option<i64>,
    /// Earliest taken_at (Unix ms, inclusive).
    pub date_from: Option<i64>,
    /// Latest taken_at (Unix ms, inclusive).
    pub date_to: Option<i64>,
    /// Restrict results to a folder subtree.  Uses the same range-comparison
    /// trick as `subtree_previews` so the path index is used (no LIKE).
    pub folder_prefix: Option<String>,
    /// Result cap; defaults to 2000.
    pub limit: Option<i64>,
    /// `Some(true)` keeps only files with a location (the "Has location"
    /// toggle). A filter with nothing else set is still a real filter: it lists
    /// every geotagged photo.
    #[serde(default)]
    pub has_location: Option<bool>,
    /// Keep only files whose sidecar was updated at or after this Unix ms (the
    /// "Recently Updated" auto album).
    #[serde(default)]
    pub updated_since: Option<i64>,
    /// Keep only files carrying exactly this tag, either source, case-
    /// insensitive (the "Show tag as album").
    #[serde(default)]
    pub tag: Option<String>,
    /// Keep only files whose nearest city is exactly this `files.place` string
    /// (the Places collection).
    #[serde(default)]
    pub place: Option<String>,
}

// ── Public row types ──────────────────────────────────────────────────────────

/// Minimal info needed to schedule a file for the ingest pass.
#[derive(Debug, Clone)]
pub struct IngestCandidate {
    pub id: i64,
    pub folder_id: i64,
    pub name: String,
    /// Absolute folder path (joined from the folders table).
    pub folder_path: String,
    pub kind: crate::types::FileKind,
}

/// Minimal info needed to run the face pass on a file.
#[derive(Debug, Clone)]
pub struct FaceCandidate {
    pub id: i64,
    pub folder_id: i64,
    /// Absolute folder path (joined from the folders table).
    pub folder_path: String,
    pub name: String,
    /// `None` until the quick/quality pass has hashed this file; the face
    /// pass hashes it itself in that case (`faces::pass::process_one`).
    pub hash: Option<String>,
    /// EXIF orientation, if already known from an earlier pass.
    pub orientation: Option<i64>,
}

/// One nearest-city group and its photo count.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlaceCount {
    pub place: String,
    pub count: i64,
}

/// One tag and how many files carry it.
#[derive(Debug, Clone, Serialize)]
pub struct TagCount {
    pub tag: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RootRow {
    pub id: i64,
    pub path: String,
    pub marker: Option<String>,
    pub online: bool,
    pub added_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FolderRow {
    pub id: i64,
    pub root_id: i64,
    pub path: String,
    pub sidecar_mtime: Option<i64>,
    pub last_scanned: Option<i64>,
    /// Number of direct file rows belonging to this folder (all kinds).
    pub file_count: i64,
    /// `folders.hidden`. Ungated here -- the Folder Manager must still list a
    /// hidden folder -- so the tree filters on it.
    pub hidden: bool,
}

/// Row returned by `list_albums` -- the `albums` mirror table plus a count of
/// its `album_files` rows. Mirrors `albums.rs`'s `Album` JSON one-for-one except
/// `photos[].path`, which the mirror deliberately does not carry (the
/// album-files lookup reads that from the JSON store directly for the rare
/// missing-hash case).
#[derive(Debug, Clone, Serialize)]
pub struct AlbumRow {
    pub id: String,
    pub name: String,
    pub photo_count: i64,
    pub updated: i64,
}

// ── Read pool — round-robin over 2 read-only WAL connections ─────────────────

struct ReadPool {
    conns: Vec<Mutex<Connection>>,
    next: Mutex<usize>,
}

impl ReadPool {
    fn open(db_path: &Path, n: usize) -> rusqlite::Result<Arc<Self>> {
        let mut conns = Vec::with_capacity(n);
        for _ in 0..n {
            let conn = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            // WAL readers need a generous busy timeout so they don't fail while the
            // writer holds a checkpoint lock momentarily.
            conn.busy_timeout(std::time::Duration::from_millis(5000))?;
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
            register_functions(&conn)?;
            conns.push(Mutex::new(conn));
        }
        Ok(Arc::new(Self { conns, next: Mutex::new(0) }))
    }

    /// Acquire a read connection using round-robin, avoiding blocking.
    /// First tries to take the connection that is next in rotation; if that
    /// one is contended (try_lock fails), falls back to the others in order.
    fn with<F, T>(&self, f: F) -> rusqlite::Result<T>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<T>,
    {
        // Determine starting index atomically.
        let start = {
            let mut idx = self.next.lock().unwrap();
            let cur = *idx;
            *idx = (cur + 1) % self.conns.len();
            cur
        };

        // Try each connection in rotation; take the first non-contended one.
        for i in 0..self.conns.len() {
            let idx = (start + i) % self.conns.len();
            match self.conns[idx].try_lock() {
                Ok(guard) => return f(&guard),
                Err(_) => continue,
            }
        }
        // All connections contended — block on the start index.
        let guard = self.conns[start].lock().unwrap();
        f(&guard)
    }
}

// ── Handle (Clone-able, sends writes to the writer thread, reads go direct) ──

#[derive(Clone)]
pub struct Db {
    // Field order matters: the writer (and its connection) closes before the
    // read pool's connections do.
    writer: Arc<Writer>,
    read_pool: Arc<ReadPool>,
}

/// The sending end of the writer thread's queue. When the last `Db` clone
/// drops it, the queue closes and drop waits for the thread to close its
/// connection, so the database file is no longer open once the last handle
/// is gone. Windows cannot delete or replace a file that is still open.
struct Writer {
    tx: Option<mpsc::Sender<Req>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

impl Db {
    pub fn open(db_path: &Path) -> rusqlite::Result<Self> {
        let db_path = db_path.to_owned();
        let conn = open_or_recreate(&db_path)?;

        // Writer thread owns the single write connection.
        let (tx, rx) = mpsc::channel::<Req>();
        let thread = thread::spawn(move || writer_loop(conn, rx));
        let writer = Arc::new(Writer { tx: Some(tx), thread: Some(thread) });

        // Read pool: 2 read-only connections, opened AFTER schema is stable.
        let read_pool = ReadPool::open(&db_path, 2)?;

        Ok(Self { writer, read_pool })
    }

    /// Open an existing library for reading only: the read pool and no
    /// writer thread. Fails, rather than rebuilding, when the file is
    /// missing or its schema version is not this build's. Any write call on
    /// the returned handle panics ("db writer thread gone"). For tools that
    /// look at a live library while the app has it open.
    pub fn open_read_only(db_path: &Path) -> rusqlite::Result<Self> {
        let read_pool = ReadPool::open(db_path, 2)?;
        let version: i64 = read_pool.with(|c| c.query_row("PRAGMA user_version", [], |r| r.get(0)))?;
        if version != CURRENT_VERSION {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH),
                Some(format!("schema version {version}, this build expects {CURRENT_VERSION}")),
            ));
        }
        // No receiver: there is no writer, so a write fails loudly.
        let (tx, _) = mpsc::channel::<Req>();
        Ok(Self { writer: Arc::new(Writer { tx: Some(tx), thread: None }), read_pool })
    }

    // ── helpers ───────────────────────────────────────────────────────────────

    fn call<T>(&self, build: impl FnOnce(Reply<T>) -> Req) -> rusqlite::Result<T> {
        let (rtx, rrx) = mpsc::sync_channel(1);
        let tx = self.writer.tx.as_ref().expect("db writer thread gone");
        tx.send(build(rtx)).expect("db writer thread gone");
        rrx.recv().expect("db writer thread gone")
    }

    // ── roots ─────────────────────────────────────────────────────────────────

    pub fn add_root(&self, path: &Path, marker: Option<String>) -> rusqlite::Result<i64> {
        self.call(|reply| Req::AddRoot { path: path.to_owned(), marker, reply })
    }

    /// Read via pool — never blocks on the writer queue.
    pub fn list_roots(&self) -> rusqlite::Result<Vec<RootRow>> {
        self.read_pool.with(db_list_roots)
    }

    pub fn set_root_online(&self, id: i64, online: bool) -> rusqlite::Result<()> {
        self.call(|reply| Req::SetRootOnline { id, online, reply })
    }

    /// Delete a root and everything under it (folders, files cascade). Sidecars
    /// and the files on disk are untouched -- this only ever removes cache rows.
    pub fn delete_root(&self, id: i64) -> rusqlite::Result<()> {
        self.call(|reply| Req::DeleteRoot { id, reply })
    }

    /// `(file id, hash)` for every file under `root_id`. Read this before
    /// `delete_root` -- it is the only record of which hash a file had, and the
    /// thumb sweep needs that to know which caches are now dead. Read via pool
    /// -- never blocks on the writer queue.
    pub fn list_file_hashes_for_root(&self, root_id: i64) -> rusqlite::Result<Vec<(i64, Option<String>)>> {
        self.read_pool.with(|conn| db_list_file_hashes_for_root(conn, root_id))
    }

    /// Which of `hashes` still have at least one file row anywhere in the
    /// library. Used after `delete_root` to tell a genuinely dead hash (safe to
    /// sweep from the thumb cache) from one still used by a file under a
    /// different root. Read via pool -- never blocks on the writer queue.
    pub fn hashes_still_referenced(&self, hashes: &[String]) -> rusqlite::Result<HashSet<String>> {
        self.read_pool.with(|conn| db_hashes_still_referenced(conn, hashes))
    }

    /// One file row per hash, for the hashes that still match a file. Misses
    /// are simply absent from the map, so a caller can tell "no such file"
    /// from a row.
    ///
    /// This is `find_file_by_hash` in bulk, and exists because the People
    /// surfaces resolve a whole grid's worth of faces at once: a few queries
    /// instead of the one-per-hash that used to run on the list endpoints. Read
    /// via pool -- never blocks on the writer queue.
    pub fn files_by_hashes(&self, hashes: &[String]) -> rusqlite::Result<HashMap<String, FileRow>> {
        self.read_pool.with(|conn| db_files_by_hashes(conn, hashes))
    }

    /// One file row per id, for the ids that still match a visible file.
    /// Misses are simply absent from the map. Read via pool -- never blocks
    /// on the writer queue.
    pub fn files_by_ids(&self, ids: &[i64]) -> rusqlite::Result<HashMap<i64, FileRow>> {
        self.read_pool.with(|conn| db_files_by_ids(conn, ids))
    }

    /// The file id at an absolute path, if a row exists. The path is
    /// composed the way the `salvaged_hashes` table composes it, and the way
    /// the face pass writes `face_scans.last_path` (`PathBuf::from(folder_path)
    /// .join(name)` rendered lossily, which for an absolute folder path is
    /// this concatenation). Read via pool -- never blocks on the writer queue.
    pub fn file_id_by_path(&self, path: &str) -> rusqlite::Result<Option<i64>> {
        self.read_pool.with(|conn| {
            conn.query_row(
                "SELECT f.id FROM files f JOIN folders fo ON fo.id = f.folder_id
                 WHERE fo.path || '/' || f.name = ?1",
                params![crate::pathkey::normalize(path)],
                |r| r.get(0),
            )
            .optional()
        })
    }

    /// Face-pass candidates for `ids`, in the order given; ids with no
    /// matching JPEG row are absent. Same columns and `kind` filter as
    /// `list_face_candidates`. Read via pool -- never blocks on the writer
    /// queue.
    pub fn face_candidates_by_ids(&self, ids: &[i64]) -> rusqlite::Result<Vec<FaceCandidate>> {
        self.read_pool.with(|conn| {
            let mut found: HashMap<i64, FaceCandidate> = HashMap::new();
            for chunk in ids.chunks(500) {
                let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT f.id, f.folder_id, fo.path, f.name, f.hash, f.orientation
                     FROM files f JOIN folders fo ON fo.id = f.folder_id
                     WHERE f.kind = 0 AND f.id IN ({placeholders})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let params: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|i| i as &dyn rusqlite::ToSql).collect();
                let rows = stmt.query_map(params.as_slice(), |r| {
                    Ok(FaceCandidate {
                        id: r.get(0)?,
                        folder_id: r.get(1)?,
                        folder_path: r.get(2)?,
                        name: r.get(3)?,
                        hash: r.get(4)?,
                        orientation: r.get(5)?,
                    })
                })?;
                for row in rows {
                    let c = row?;
                    found.insert(c.id, c);
                }
            }
            Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
        })
    }

    // ── folders ───────────────────────────────────────────────────────────────

    pub fn upsert_folder(&self, root_id: i64, path: &Path) -> rusqlite::Result<i64> {
        self.upsert_folder_meta(root_id, path).map(|(id, _)| id)
    }

    /// Upsert a folder row, returning its id **and** its stored `sidecar_mtime`.
    /// Folding the mtime read into the upsert lets a rescan skip a per-folder
    /// `list_folders` scan — that pattern was O(folders²) across a full rescan
    /// and the primary cause of the super-linear warm rescan.
    pub fn upsert_folder_meta(
        &self,
        root_id: i64,
        path: &Path,
    ) -> rusqlite::Result<(i64, Option<i64>)> {
        self.call(|reply| Req::UpsertFolder { root_id, path: path.to_owned(), reply })
    }

    pub fn set_folder_sidecar_mtime(&self, id: i64, mtime: Option<i64>) -> rusqlite::Result<()> {
        self.call(|reply| Req::SetFolderSidecarMtime { id, mtime, reply })
    }

    /// Cache a folder's sidecar `folder` override. Called by the scanner's
    /// sidecar reconcile and by the `set_folder_meta` command.
    pub fn set_folder_meta(
        &self,
        folder_id: i64,
        display_name: Option<String>,
        date_override: Option<i64>,
        description: Option<String>,
        hidden: bool,
    ) -> rusqlite::Result<()> {
        self.call(|reply| Req::SetFolderMeta { folder_id, display_name, date_override, description, hidden, reply })
    }

    /// A folder's own absolute path by id, independent of whether it has
    /// files yet. Read via pool -- never blocks on the writer queue.
    pub fn get_folder_path(&self, folder_id: i64) -> rusqlite::Result<Option<String>> {
        self.read_pool.with(|conn| db_get_folder_path(conn, folder_id))
    }

    pub fn set_folder_last_scanned(&self, id: i64, ts: i64) -> rusqlite::Result<()> {
        self.call(|reply| Req::SetFolderLastScanned { id, ts, reply })
    }

    /// Read via pool — never blocks on the writer queue.
    pub fn list_folders(&self) -> rusqlite::Result<Vec<FolderRow>> {
        self.read_pool.with(db_list_folders)
    }

    // ── files ─────────────────────────────────────────────────────────────────

    /// Insert-or-update by (folder_id, name). Returns row ids in the same order
    /// as `stats`. Leaves hash/exif columns untouched when size+mtime are unchanged.
    pub fn upsert_files_stat(&self, stats: Vec<FileStat>) -> rusqlite::Result<Vec<i64>> {
        self.call(|reply| Req::UpsertFilesStat { stats, reply })
    }

    pub fn update_file_ingest(&self, ingest: FileIngest) -> rusqlite::Result<()> {
        self.call(|reply| Req::UpdateFileIngest { ingest, reply })
    }

    /// Set EXIF fields + thumb_state from the quick pass.  hash stays NULL.
    pub fn update_file_quick(&self, quick: FileQuick) -> rusqlite::Result<()> {
        self.call(|reply| Req::UpdateFileQuickBatch {
            items: vec![quick],
            reply,
        })
    }

    /// Batch version: flush many quick-pass results in a single transaction.
    /// Used by the quick pass to reduce writer-channel round-trips.
    pub fn update_file_quick_batch(&self, items: Vec<FileQuick>) -> rusqlite::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.call(|reply| Req::UpdateFileQuickBatch { items, reply })
    }

    pub fn apply_sidecar_meta(
        &self,
        folder_id: i64,
        metas: Vec<SidecarMeta>,
    ) -> rusqlite::Result<()> {
        self.call(|reply| Req::ApplySidecarMeta { folder_id, metas, reply })
    }

    pub fn delete_file(&self, id: i64) -> rusqlite::Result<()> {
        self.call(|reply| Req::DeleteFile { id, reply })
    }

    /// Move a file row to `folder_id`, keeping its id so an open selection or
    /// viewer still points at it.
    pub fn set_file_folder(&self, id: i64, folder_id: i64) -> rusqlite::Result<()> {
        self.call(|reply| Req::SetFileFolder { id, folder_id, reply })
    }

    /// Delete a folder row. Call `delete_file` for its rows first -- this
    /// only removes the folder itself (files FK-cascade as a backstop).
    pub fn delete_folder(&self, id: i64) -> rusqlite::Result<()> {
        self.call(|reply| Req::DeleteFolder { id, reply })
    }

    pub fn rename_file(
        &self,
        id: i64,
        new_folder_id: i64,
        new_name: String,
    ) -> rusqlite::Result<()> {
        self.call(|reply| Req::RenameFile { id, new_folder_id, new_name, reply })
    }

    /// Persist a newly-computed SHA-1 hash for a file.  Used by `ensure_view`
    /// and the metadata write path when `files.hash` is NULL.
    pub fn set_file_hash(&self, id: i64, hash: String) -> rusqlite::Result<()> {
        self.call(|reply| Req::SetFileHash { id, hash, reply })
    }

    /// Update rating/caption/has_edits + folders.sidecar_mtime in one
    /// transaction after a successful sidecar write.
    ///
    /// Must be called ONLY after sidecar::save succeeds; this keeps the
    /// cache consistent with the canonical sidecar file.
    #[allow(clippy::too_many_arguments)]
    pub fn update_file_meta(
        &self,
        file_id: i64,
        folder_id: i64,
        rating: i64,
        caption: Option<String>,
        has_edits: bool,
        edit_digest: Option<String>,
        hidden: bool,
        date_override: Option<i64>,
        updated_at: Option<i64>,
        tags: Vec<String>,
        location: Option<(f64, f64, String)>,
        sidecar_mtime: i64,
    ) -> rusqlite::Result<()> {
        self.call(|reply| Req::UpdateFileMeta {
            file_id,
            folder_id,
            rating,
            caption,
            has_edits,
            edit_digest,
            hidden,
            date_override,
            updated_at,
            tags,
            location,
            sidecar_mtime,
            reply,
        })
    }

    /// Read via pool — never blocks on the writer queue.
    pub fn find_file_by_hash(&self, hash: String) -> rusqlite::Result<Option<FileRow>> {
        self.read_pool.with(|conn| db_find_file_by_hash(conn, &hash))
    }

    /// Every `(folder_id, folder_path, name)` row sharing `hash` -- the faces
    /// persister's resolve step: a hash can appear in more than one file row
    /// (duplicate content, or the same photo indexed under two roots), and each
    /// one's sidecar entry needs to stay in sync.
    ///
    /// Read via pool - never blocks on the writer queue.
    pub fn files_by_hash(&self, hash: &str) -> rusqlite::Result<Vec<(i64, String, String)>> {
        self.read_pool.with(|conn| db_files_by_hash(conn, hash))
    }

    /// Return the absolute path for a file row, joining `files` and `folders`.
    /// Returns `None` if no row with that `id` exists.
    /// Read via pool — never blocks on the writer queue.
    pub fn get_file_path(&self, id: i64) -> rusqlite::Result<Option<PathBuf>> {
        self.read_pool.with(|conn| db_get_file_path(conn, id))
    }

    /// Nearest-city groups of the located library, biggest first, for the
    /// sidebar's Places collection.
    pub fn list_places(&self) -> rusqlite::Result<Vec<PlaceCount>> {
        self.read_pool.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT f.place, COUNT(*) AS n FROM files f
                 WHERE f.place IS NOT NULL AND {VISIBLE_FILE}
                 GROUP BY f.place
                 ORDER BY n DESC, f.place COLLATE NOCASE ASC"
            ))?;
            let rows = stmt.query_map([], |r| Ok(PlaceCount { place: r.get(0)?, count: r.get(1)? }))?;
            rows.collect()
        })
    }

    /// The files grouped under one `list_places` row.
    pub fn list_files_in_place(&self, place: String) -> rusqlite::Result<Vec<FileRow>> {
        self.read_pool.with(|conn| {
            db_search_files(conn, SearchFilter { place: Some(place), limit: Some(100_000), ..Default::default() })
        })
    }

    /// Every tag in the library with the number of (visible) files carrying it,
    /// most used first (the tag list and Quick Tags). Case- insensitive grouping
    /// keeps the first spelling seen.
    pub fn list_tags(&self) -> rusqlite::Result<Vec<TagCount>> {
        self.read_pool.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT MIN(ft.tag), COUNT(DISTINCT ft.file_id) AS n
                 FROM file_tags ft JOIN files f ON f.id = ft.file_id
                 WHERE {VISIBLE_FILE}
                 GROUP BY ft.tag COLLATE NOCASE
                 ORDER BY n DESC, MIN(ft.tag) COLLATE NOCASE ASC"
            ))?;
            let rows = stmt.query_map([], |r| Ok(TagCount { tag: r.get(0)?, count: r.get(1)? }))?;
            rows.collect()
        })
    }

    /// A file's indexed EXIF location, `None` when the row is missing or has no
    /// GPS. Read via pool.
    pub fn get_file_location(&self, id: i64) -> rusqlite::Result<Option<(f64, f64, String)>> {
        self.read_pool.with(|conn| {
            conn.query_row(
                "SELECT COALESCE(user_lat, lat), COALESCE(user_lon, lon),
                        CASE WHEN user_lat IS NOT NULL THEN loc_source ELSE 'exif' END
                 FROM files WHERE id = ?1 AND COALESCE(user_lat, lat) IS NOT NULL AND COALESCE(user_lon, lon) IS NOT NULL",
                params![id],
                |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()
        })
    }

    /// Read via pool — never blocks on the writer queue.
    pub fn list_files(&self, folder_id: i64) -> rusqlite::Result<Vec<FileRow>> {
        self.read_pool.with(|conn| db_list_files(conn, folder_id))
    }

    /// Return all file rows under `root_id` whose `hash` is NULL —
    /// these are candidates for the ingest pass.
    /// Read via pool — never blocks on the writer queue.
    pub fn list_files_needing_ingest(
        &self,
        root_id: i64,
    ) -> rusqlite::Result<Vec<IngestCandidate>> {
        self.read_pool.with(|conn| db_list_files_needing_ingest(conn, root_id))
    }

    /// Return supported-image file rows under `root_id` where thumb_state=0.
    /// These are untouched files that need the quick pass.
    /// Read via pool — never blocks on the writer queue.
    pub fn list_files_needing_quick(
        &self,
        root_id: i64,
    ) -> rusqlite::Result<Vec<IngestCandidate>> {
        self.read_pool.with(|conn| db_list_files_needing_quick(conn, root_id))
    }

    /// Return supported-image file rows under `root_id` where `kind=0` AND
    /// `thumb_state=0` (no usable quick thumb).  These are the files that the
    /// quality queue should be seeded with after the quick pass — everything
    /// else (EmbeddedShown) waits until the user actually looks at it.
    ///
    /// This includes rows whose stat-change invalidation reset `thumb_state` to
    /// `None` (content changed since the last quality pass).
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn list_files_needing_quality(
        &self,
        root_id: i64,
    ) -> rusqlite::Result<Vec<IngestCandidate>> {
        self.read_pool.with(|conn| db_list_files_needing_quality(conn, root_id))
    }

    /// Return file rows matching the given `ids` where `thumb_state != 2`
    /// (i.e. not yet Generated).  Used by `ensure_thumbs` to front-queue
    /// on-demand quality work for visible/near-viewport files.
    ///
    /// Order is not guaranteed to match the input order.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn get_ingest_candidates(
        &self,
        ids: &[i64],
    ) -> rusqlite::Result<Vec<IngestCandidate>> {
        self.read_pool.with(|conn| db_get_ingest_candidates(conn, ids))
    }

    /// Candidates for the face pass under `root_id`: JPEG files in folder-path
    /// order. `kind=0` alone covers PNG/GIF/etc too, so this narrows further to
    /// `.jpg`/`.jpeg` -- what `thumbnails::decode_jpeg_scaled` can actually
    /// read; non-JPEG kinds are out of scope for now.
    ///
    /// Folders in or under any path in `no_faces` are left out.
    ///
    /// Read via pool - never blocks on the writer queue.
    pub fn list_face_candidates(&self, root_id: i64, no_faces: &[String]) -> rusqlite::Result<Vec<FaceCandidate>> {
        self.read_pool.with(|conn| db_list_face_candidates(conn, root_id, no_faces))
    }

    /// Count of JPEG files eligible for the face pass under `root_id` --
    /// same filter as `list_face_candidates`, without materialising every
    /// row. `faces_status` polls this for its `total`.
    ///
    /// Read via pool - never blocks on the writer queue.
    pub fn count_face_candidates(&self, root_id: i64, no_faces: &[String]) -> rusqlite::Result<i64> {
        self.read_pool.with(|conn| {
            let sql = format!(
                "SELECT COUNT(*) FROM files f JOIN folders fo ON fo.id = f.folder_id
                 WHERE fo.root_id = ?1 AND f.kind = 0
                   AND (LOWER(f.name) LIKE '%.jpg' OR LOWER(f.name) LIKE '%.jpeg'){}",
                not_under_clause("fo", 2, no_faces.len())
            );
            conn.query_row(&sql, rusqlite::params_from_iter(root_and_paths(root_id, no_faces)), |r| r.get(0))
        })
    }

    /// Hashes whose every file row sits in or under a path in `no_faces`: face
    /// data that no longer belongs to any photo the pass is allowed to look at.
    /// A hash with a copy anywhere else is not returned, so that copy keeps its
    /// faces.
    ///
    /// Read via pool - never blocks on the writer queue.
    pub fn hashes_only_under(&self, no_faces: &[String]) -> rusqlite::Result<Vec<String>> {
        if no_faces.is_empty() {
            return Ok(Vec::new());
        }
        self.read_pool.with(|conn| {
            let n = no_faces.len();
            let under: Vec<String> = (1..=n).map(|k| path_under("fo", k)).collect();
            let sql = format!(
                "SELECT DISTINCT f.hash FROM files f JOIN folders fo ON fo.id = f.folder_id
                 WHERE f.hash IS NOT NULL AND ({})
                   AND NOT EXISTS (
                     SELECT 1 FROM files f2 JOIN folders fo2 ON fo2.id = f2.folder_id
                     WHERE f2.hash = f.hash{})",
                under.join(" OR "),
                not_under_clause("fo2", 1, n)
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(no_faces.iter().map(|p| crate::pathkey::sql_prefix(p))), |r| r.get(0))?;
            rows.collect()
        })
    }

    /// Return supported-image file rows within a specific `folder_id` where
    /// `thumb_state = 0` (None), candidates for the quick pass limited to a
    /// single folder (a carried hash does not exclude a row; see the root
    /// variant).  Used by `scan_folder` (watcher path).
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn list_files_needing_quick_in_folder(
        &self,
        folder_id: i64,
    ) -> rusqlite::Result<Vec<IngestCandidate>> {
        self.read_pool.with(|conn| db_list_files_needing_quick_in_folder(conn, folder_id))
    }

    /// Return all folders that contain at least one file, ordered by path.
    ///
    /// Used by the library grid to build the full scroll structure without
    /// loading any file rows — a few hundred rows covers 100k photos.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn list_library_sections(&self) -> rusqlite::Result<Vec<SectionRow>> {
        self.read_pool.with(db_list_library_sections)
    }

    /// Single-folder variant of `list_library_sections`, for returning the fresh
    /// row after `set_folder_meta` edits one folder. `None` if the folder has no
    /// files.
    ///
    /// Read via pool -- never blocks on the writer queue.
    pub fn get_library_section(&self, folder_id: i64) -> rusqlite::Result<Option<SectionRow>> {
        self.read_pool.with(|conn| db_get_library_section(conn, folder_id))
    }

    /// Like `list_files` but ordered by `taken_at ASC NULLS LAST, name ASC`.
    ///
    /// This gives a stable timeline order independent of thumbnail progress —
    /// cells must not reorder as thumbnails arrive.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn list_files_ordered(&self, folder_id: i64) -> rusqlite::Result<Vec<FileRow>> {
        self.read_pool.with(|conn| db_list_files_ordered(conn, folder_id))
    }

    /// Search files by caption text, rating, date range, and/or folder subtree.
    ///
    /// An all-empty filter returns an empty vec — use `list_files_ordered`
    /// for the unconditional browse path.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn search_files(&self, filter: SearchFilter) -> rusqlite::Result<Vec<FileRow>> {
        self.read_pool.with(|conn| db_search_files(conn, filter))
    }

    /// Return `(hash, thumb_state)` for a file by id.  Returns `None` if the
    /// file row does not exist.  Used by the id-route thumb protocol handler to
    /// fall back to the content-addressed cache when the quick-cache file is
    /// missing.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn get_file_thumb_info(&self, id: i64) -> rusqlite::Result<Option<FileThumbInfo>> {
        self.read_pool.with(|conn| db_get_file_thumb_info(conn, id))
    }

    /// Return the data needed for the sidecar write path: folder path, filename,
    /// folder id, and current hash (may be NULL).
    ///
    /// Returns `None` if no file row with that id exists.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn get_file_meta_for_write(
        &self,
        id: i64,
    ) -> rusqlite::Result<Option<FileMeta>> {
        self.read_pool.with(|conn| db_get_file_meta_for_write(conn, id))
    }

    /// Return the root a folder belongs to: `(root_id, root_path)`. `FileMeta`
    /// carries the folder's own path but not its root, and `ensure_view`'s
    /// missing-file path needs both to call `scan_folder` the same way the
    /// watcher does.
    ///
    /// Returns `None` if no folder row with that id exists.
    ///
    /// Read via pool -- never blocks on the writer queue.
    pub fn folder_root(&self, folder_id: i64) -> rusqlite::Result<Option<(i64, PathBuf)>> {
        self.read_pool.with(|conn| db_folder_root(conn, folder_id))
    }

    /// Return up to `limit` preview `FileRow`s for each folder-path prefix.
    ///
    /// For each prefix the result covers the exact folder AND its whole subtree.
    /// The subtree is matched with a range comparison rather than LIKE so that
    /// the `folders.path` index is used and case sensitivity is preserved:
    ///
    ///   `path >= prefix || '/'  AND  path < prefix || '0'`
    ///
    /// ('0' is the ASCII character immediately after '/', so this range captures
    /// every path that starts with `prefix/` without over-matching siblings that
    /// share the same prefix string, e.g. "/r/a" vs "/r/ab".)
    ///
    /// Files are ordered: Generated thumbnails (thumb_state=2) first, then
    /// EmbeddedShown (1), then unthumbed, then by taken_at ascending NULLS LAST.
    ///
    /// Read via pool — never blocks on the writer queue.
    pub fn subtree_previews(
        &self,
        prefixes: &[String],
        limit: u32,
    ) -> rusqlite::Result<HashMap<String, Vec<FileRow>>> {
        self.read_pool.with(|conn| db_subtree_previews(conn, prefixes, limit))
    }

    // ── albums ────────────────────────────────────────

    /// Read via pool -- never blocks on the writer queue.
    pub fn list_albums(&self) -> rusqlite::Result<Vec<AlbumRow>> {
        self.read_pool.with(db_list_albums)
    }

    /// Hashes for one album, in album order. Read via pool.
    pub fn get_album_hashes(&self, id: &str) -> rusqlite::Result<Vec<String>> {
        self.read_pool.with(|conn| db_get_album_hashes(conn, id))
    }

    /// Replace one album's mirror row + `album_files` rows wholesale.
    pub fn upsert_album_mirror(
        &self,
        id: &str,
        name: &str,
        updated: i64,
        hashes: &[String],
    ) -> rusqlite::Result<()> {
        self.call(|reply| Req::UpsertAlbumMirror {
            id: id.to_owned(),
            name: name.to_owned(),
            updated,
            hashes: hashes.to_vec(),
            reply,
        })
    }

    /// Delete an album's mirror row (and its `album_files` rows, via FK cascade).
    pub fn delete_album_mirror(&self, id: &str) -> rusqlite::Result<()> {
        self.call(|reply| Req::DeleteAlbumMirror { id: id.to_owned(), reply })
    }

    /// Startup rebuild: replace the whole albums mirror from disk state.
    pub fn rebuild_albums_mirror(
        &self,
        albums: Vec<(String, String, i64, Vec<String>)>,
    ) -> rusqlite::Result<()> {
        self.call(|reply| Req::RebuildAlbumsMirror { albums, reply })
    }
}

// ── Schema bootstrap ──────────────────────────────────────────────────────────

/// True if opening `db_path` would rebuild the cache from scratch — the DB is
/// missing, unreadable, or an older schema version. Callers use this to
/// invalidate caches keyed by ephemeral row ids (the quick-thumb cache), since
/// a rebuild reassigns file ids and those files would otherwise serve the wrong
/// photo's thumbnail.
pub fn will_recreate(db_path: &Path) -> bool {
    if !db_path.exists() {
        return true;
    }
    match try_open(db_path) {
        // A newer schema is refused, not rebuilt (see `open_or_recreate`).
        Ok(conn) => conn
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .map(|v| v < CURRENT_VERSION)
            .unwrap_or(true),
        Err(_) => true,
    }
}

fn open_or_recreate(db_path: &Path) -> rusqlite::Result<Connection> {
    if db_path.exists() {
        let conn = try_open(db_path)?;
        let version: i64 = conn.query_row(
            "PRAGMA user_version",
            [],
            |r| r.get(0),
        )?;
        if version == CURRENT_VERSION {
            return Ok(conn);
        }
        // A newer qicasa wrote this. Rebuilding it here would cost that build a full
        // re-index the next time it runs, and running both builds in turn would rebuild
        // on every switch, so refuse and leave the file alone.
        if version > CURRENT_VERSION {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH),
                Some(format!(
                    "{} was written by a newer version of qicasa (database version {version}; this one reads version {CURRENT_VERSION}). Run the newer qicasa, or delete the file to rebuild it from your folders.",
                    db_path.display()
                )),
            ));
        }
        // An older schema. Roots are user configuration (the folders the user added to
        // their library), not rebuildable cache, so salvage them before the
        // wipe. Files, folders, and thumbnails all rebuild from a rescan once
        // the roots are back. Content hashes rebuild too, but only by reading
        // every file in full, so they are carried as well.
        let salvaged = salvage_roots(&conn);
        let salvaged_hashes = salvage_hashes(&conn);
        drop(conn);
        std::fs::remove_file(db_path)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let conn = create_fresh(db_path)?;
        restore_roots(&conn, &salvaged)?;
        restore_hashes(&conn, &salvaged_hashes)?;
        return Ok(conn);
    }
    create_fresh(db_path)
}

/// Read whatever can be read from the `roots` table of a DB that is about to be
/// wiped for a schema-version mismatch. Tries the current column set first, then
/// falls back to `path` alone for a schema that predates the `marker` column.
/// Any other failure (the table is missing entirely, the file is corrupt, a
/// future schema stores incompatible types) degrades to zero salvaged rows,
/// which is exactly today's wipe behaviour. This function never returns an
/// error.
fn salvage_roots(conn: &Connection) -> Vec<(String, Option<String>)> {
    let with_marker = || -> rusqlite::Result<Vec<(String, Option<String>)>> {
        let mut stmt = conn.prepare("SELECT path, marker FROM roots")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    };
    let path_only = || -> rusqlite::Result<Vec<(String, Option<String>)>> {
        let mut stmt = conn.prepare("SELECT path FROM roots")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, None)))?;
        rows.collect()
    };
    with_marker().or_else(|_| path_only()).unwrap_or_default()
}

/// Re-insert roots salvaged from a mismatched DB into the freshly-created
/// schema. `online` is reset to 1 for every row; the next scan's
/// `check_root_online` re-evaluates it, so starting online is the honest
/// default rather than carrying forward a value we did not re-check. New
/// auto-assigned ids are fine here: every table that referenced the old
/// root ids (folders, files, ...) was wiped along with the rest of the
/// schema, so there is nothing left pointing at the old ones.
fn restore_roots(conn: &Connection, salvaged: &[(String, Option<String>)]) -> rusqlite::Result<()> {
    let now = now_ms();
    for (path, marker) in salvaged {
        conn.execute(
            "INSERT INTO roots (path, marker, online, added_at) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(path) DO NOTHING",
            params![path, marker, now],
        )?;
    }
    Ok(())
}

/// Read every (path, size, mtime, hash) row of a DB that is about to be wiped,
/// so the stat pass can hand the hash back to an unchanged file. Any failure (a
/// table or column missing in a much older schema, a corrupt file) degrades to
/// an empty vec, which means re-hashing everything. This function never returns
/// an error.
fn salvage_hashes(conn: &Connection) -> Vec<(String, i64, i64, String)> {
    let read = || -> rusqlite::Result<Vec<(String, i64, i64, String)>> {
        let mut stmt = conn.prepare(
            "SELECT fo.path || '/' || f.name, f.size, f.mtime, f.hash
               FROM files f JOIN folders fo ON fo.id = f.folder_id
              WHERE f.hash IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect()
    };
    read().unwrap_or_default()
}

/// Write salvaged hashes into the fresh `salvaged_hashes` table. A library
/// can hold a few hundred thousand rows, so this is one transaction rather
/// than one commit per row.
fn restore_hashes(
    conn: &Connection,
    salvaged: &[(String, i64, i64, String)],
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    {
        let mut ins = tx.prepare(
            "INSERT OR REPLACE INTO salvaged_hashes (path, size, mtime, hash)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (path, size, mtime, hash) in salvaged {
            ins.execute(params![path, size, mtime, hash])?;
        }
    }
    tx.commit()
}

fn try_open(db_path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(db_path)?;
    apply_pragmas(&conn)?;
    Ok(conn)
}

fn create_fresh(db_path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    }
    let conn = Connection::open(db_path)?;
    apply_pragmas(&conn)?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(&format!("PRAGMA user_version = {CURRENT_VERSION}"))?;
    Ok(conn)
}

fn apply_pragmas(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;",
    )?;
    register_functions(conn)
}

/// Picasa's View > Hidden Pictures: one process-wide switch instead of a
/// parameter threaded through every listing command. Exposed to SQL as
/// `show_hidden()`, so a user-facing query gates with `VISIBLE_FILE` and the
/// internal ones (ingest, faces, hashes) stay untouched. The visibility gate for
/// a file row aliased `f`: a photo shows unless it, or its folder, is hidden --
/// or Hidden Pictures is on. Spliced into every user-facing listing with
/// `format!`.
const VISIBLE_FILE: &str =
    "(show_hidden() OR (f.hidden = 0 AND f.folder_id NOT IN (SELECT id FROM folders WHERE hidden = 1)))";

static SHOW_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_show_hidden(v: bool) {
    SHOW_HIDDEN.store(v, std::sync::atomic::Ordering::Relaxed);
}

pub fn show_hidden() -> bool {
    SHOW_HIDDEN.load(std::sync::atomic::Ordering::Relaxed)
}

/// Registers `show_hidden()` on a connection. Called for the writer and
/// every read-pool connection; not flagged deterministic, since the answer
/// changes at runtime.
fn register_functions(conn: &Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;
    conn.create_scalar_function("show_hidden", 0, FunctionFlags::SQLITE_UTF8, |_| Ok(show_hidden()))
}

// ── Writer loop ───────────────────────────────────────────────────────────────

fn writer_loop(conn: Connection, rx: mpsc::Receiver<Req>) {
    use Req::*;
    for req in rx {
        match req {
            AddRoot { path, marker, reply } => {
                reply.send(db_add_root(&conn, &path, marker)).ok();
            }
            SetRootOnline { id, online, reply } => {
                reply.send(db_set_root_online(&conn, id, online)).ok();
            }
            DeleteRoot { id, reply } => {
                reply
                    .send(conn.execute("DELETE FROM roots WHERE id=?1", params![id]).map(|_| ()))
                    .ok();
            }
            UpsertFolder { root_id, path, reply } => {
                reply.send(db_upsert_folder(&conn, root_id, &path)).ok();
            }
            SetFolderSidecarMtime { id, mtime, reply } => {
                reply
                    .send(conn.execute(
                        "UPDATE folders SET sidecar_mtime=?1 WHERE id=?2",
                        params![mtime, id],
                    ).map(|_| ()))
                    .ok();
            }
            SetFolderMeta { folder_id, display_name, date_override, description, hidden, reply } => {
                reply
                    .send(conn.execute(
                        "UPDATE folders SET display_name=?1, date_override=?2, description=?3, hidden=?4 WHERE id=?5",
                        params![display_name, date_override, description, hidden, folder_id],
                    ).map(|_| ()))
                    .ok();
            }
            SetFolderLastScanned { id, ts, reply } => {
                reply
                    .send(conn.execute(
                        "UPDATE folders SET last_scanned=?1 WHERE id=?2",
                        params![ts, id],
                    ).map(|_| ()))
                    .ok();
            }
            UpsertFilesStat { stats, reply } => {
                reply.send(db_upsert_files_stat(&conn, stats)).ok();
            }
            UpdateFileIngest { ingest, reply } => {
                reply.send(db_update_file_ingest(&conn, ingest)).ok();
            }
            UpdateFileQuickBatch { items, reply } => {
                reply.send(db_update_file_quick_batch(&conn, items)).ok();
            }
            ApplySidecarMeta { folder_id, metas, reply } => {
                reply.send(db_apply_sidecar_meta(&conn, folder_id, metas)).ok();
            }
            SetFileFolder { id, folder_id, reply } => {
                reply
                    .send(conn.execute("UPDATE files SET folder_id=?1 WHERE id=?2", params![folder_id, id]).map(|_| ()))
                    .ok();
            }
            DeleteFile { id, reply } => {
                reply
                    .send(conn.execute("DELETE FROM files WHERE id=?1", params![id]).map(|_| ()))
                    .ok();
            }
            DeleteFolder { id, reply } => {
                reply
                    .send(conn.execute("DELETE FROM folders WHERE id=?1", params![id]).map(|_| ()))
                    .ok();
            }
            RenameFile { id, new_folder_id, new_name, reply } => {
                reply
                    .send(
                        conn.execute(
                            "UPDATE files SET folder_id=?1, name=?2 WHERE id=?3",
                            params![new_folder_id, new_name, id],
                        ).map(|_| ()),
                    )
                    .ok();
            }
            SetFileHash { id, hash, reply } => {
                reply
                    .send(
                        conn.execute(
                            "UPDATE files SET hash=?1 WHERE id=?2",
                            params![hash, id],
                        ).map(|_| ()),
                    )
                    .ok();
            }
            UpdateFileMeta { file_id, folder_id, rating, caption, has_edits, edit_digest, hidden, date_override, updated_at, tags, location, sidecar_mtime, reply } => {
                reply.send(db_update_file_meta(&conn, file_id, folder_id, rating, caption, has_edits, edit_digest, hidden, date_override, updated_at, tags, location, sidecar_mtime)).ok();
            }
            UpsertAlbumMirror { id, name, updated, hashes, reply } => {
                reply.send(db_upsert_album_mirror(&conn, &id, &name, updated, &hashes)).ok();
            }
            DeleteAlbumMirror { id, reply } => {
                reply
                    .send(conn.execute("DELETE FROM albums WHERE id=?1", params![id]).map(|_| ()))
                    .ok();
            }
            RebuildAlbumsMirror { albums, reply } => {
                reply.send(db_rebuild_albums_mirror(&conn, albums)).ok();
            }
        }
    }
    // Channel closed; thread exits naturally.
}

// ── SQL helpers ───────────────────────────────────────────────────────────────

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn db_add_root(conn: &Connection, path: &Path, marker: Option<String>) -> rusqlite::Result<i64> {
    let path_str = crate::pathkey::to_key(path);
    conn.execute(
        "INSERT INTO roots (path, marker, online, added_at)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(path) DO UPDATE SET marker=excluded.marker, added_at=excluded.added_at",
        params![path_str, marker, now_ms()],
    )?;
    Ok(conn.last_insert_rowid())
}

fn db_list_roots(conn: &Connection) -> rusqlite::Result<Vec<RootRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, marker, online, added_at FROM roots ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(RootRow {
            id: r.get(0)?,
            path: r.get(1)?,
            marker: r.get(2)?,
            online: r.get::<_, i64>(3)? != 0,
            added_at: r.get(4)?,
        })
    })?;
    rows.collect()
}

fn db_set_root_online(conn: &Connection, id: i64, online: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE roots SET online=?1 WHERE id=?2",
        params![online as i64, id],
    )
    .map(|_| ())
}

fn db_upsert_folder(
    conn: &Connection,
    root_id: i64,
    path: &Path,
) -> rusqlite::Result<(i64, Option<i64>)> {
    let path_str = crate::pathkey::to_key(path);
    conn.execute(
        "INSERT INTO folders (root_id, path) VALUES (?1, ?2)
         ON CONFLICT(path) DO UPDATE SET root_id=excluded.root_id",
        params![root_id, path_str],
    )?;
    // Retrieve id + sidecar_mtime regardless of insert/update. On a fresh
    // insert sidecar_mtime is NULL (default); on update it is the stored value.
    conn.query_row(
        "SELECT id, sidecar_mtime FROM folders WHERE path=?1",
        params![path_str],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

fn db_upsert_files_stat(conn: &Connection, stats: Vec<FileStat>) -> rusqlite::Result<Vec<i64>> {
    let mut ids = Vec::with_capacity(stats.len());
    let tx = conn.unchecked_transaction()?;
    {
        // The salvaged_hashes subselect is a primary-key lookup on a table that
        // is empty except right after a schema wipe, so it does not measurably
        // change the scan hot path.
        let mut ins = tx.prepare(
            "INSERT INTO files (folder_id, name, size, mtime, kind, hash)
             VALUES (?1, ?2, ?3, ?4, ?5,
                     (SELECT s.hash FROM salvaged_hashes s
                       WHERE s.path = (SELECT path FROM folders WHERE id = ?1) || '/' || ?2
                         AND s.size = ?3 AND s.mtime = ?4))
             ON CONFLICT(folder_id, name) DO UPDATE SET
               size=excluded.size,
               mtime=excluded.mtime,
               kind=excluded.kind,
               hash=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                         THEN files.hash ELSE excluded.hash END,
               taken_at=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                             THEN files.taken_at ELSE NULL END,
               width=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                          THEN files.width ELSE NULL END,
               height=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                           THEN files.height ELSE NULL END,
               orientation=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                                THEN files.orientation ELSE NULL END,
               lat=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                        THEN files.lat ELSE NULL END,
               lon=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                        THEN files.lon ELSE NULL END,
               place=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                          THEN files.place ELSE NULL END,
               thumb_state=CASE WHEN excluded.size=files.size AND excluded.mtime=files.mtime
                                THEN files.thumb_state ELSE 0 END",
        )?;
        let mut sel = tx.prepare("SELECT id FROM files WHERE folder_id=?1 AND name=?2")?;

        for s in &stats {
            ins.execute(params![s.folder_id, s.name, s.size, s.mtime, s.kind as i64])?;
            let id: i64 = sel.query_row(params![s.folder_id, s.name], |r| r.get(0))?;
            ids.push(id);
        }
    }
    tx.commit()?;
    Ok(ids)
}

fn db_update_file_ingest(conn: &Connection, fi: FileIngest) -> rusqlite::Result<()> {
    let keywords = fi.keywords.clone();
    let id = fi.id;
    db_update_file_ingest_row(conn, fi)?;
    replace_file_tags(conn, id, 1, &keywords)
}

fn db_update_file_ingest_row(conn: &Connection, fi: FileIngest) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE files SET hash=?1, taken_at=?2, width=?3, height=?4,
                          orientation=?5, thumb_state=?6, lat=?7, lon=?8, duration_ms=?10
         WHERE id=?9",
        params![
            fi.hash,
            fi.taken_at,
            fi.width,
            fi.height,
            fi.orientation,
            fi.thumb_state as i64,
            fi.lat,
            fi.lon,
            fi.id,
            fi.duration_ms
        ],
    )?;
    refresh_place(conn, fi.id)
}

/// Label for a located photo with no GeoNames city in range.
pub const UNKNOWN_PLACE: &str = "Unknown place";

/// Recompute `files.place` for one row from its effective coordinates
/// (sidecar over EXIF). Called wherever either pair is written.
fn refresh_place(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    let coords: Option<(Option<f64>, Option<f64>)> = conn
        .query_row(
            "SELECT COALESCE(user_lat, lat), COALESCE(user_lon, lon) FROM files WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let place: Option<String> = match coords {
        Some((Some(lat), Some(lon))) => Some(match crate::geonames::nearest(lat, lon) {
            Some(p) => match p.admin1 {
                Some(a) => format!("{}, {a}", p.name),
                None => p.name,
            },
            None => UNKNOWN_PLACE.to_string(),
        }),
        _ => None,
    };
    conn.execute("UPDATE files SET place = ?1 WHERE id = ?2", params![place, id])?;
    Ok(())
}

fn db_apply_sidecar_meta(
    conn: &Connection,
    folder_id: i64,
    metas: Vec<SidecarMeta>,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "UPDATE files SET rating=?1, caption=?2, has_edits=?3, edit_digest=?4, hidden=?5,
                              date_override=?6, updated_at=?7, user_lat=?8, user_lon=?9, loc_source=?10
             WHERE folder_id=?11 AND name=?12",
        )?;
        for m in &metas {
            stmt.execute(params![
                m.rating,
                m.caption,
                m.has_edits as i64,
                m.edit_digest,
                m.hidden as i64,
                m.date_override,
                m.updated_at,
                m.location.as_ref().map(|l| l.0),
                m.location.as_ref().map(|l| l.1),
                m.location.as_ref().map(|l| l.2.clone()),
                folder_id,
                m.name
            ])?;
        }
        let mut id_of = tx.prepare("SELECT id FROM files WHERE folder_id=?1 AND name=?2")?;
        for m in &metas {
            if let Some(id) = id_of.query_row(params![folder_id, m.name], |r| r.get::<_, i64>(0)).optional()? {
                replace_file_tags(&tx, id, 0, &m.tags)?;
                refresh_place(&tx, id)?;
            }
        }
    }
    tx.commit()
}

fn db_find_file_by_hash(conn: &Connection, hash: &str) -> rusqlite::Result<Option<FileRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, mtime, COALESCE(date_override, taken_at) AS taken_at, rating, caption, kind, thumb_state,
                hash, width, height, orientation, edit_digest, COALESCE(user_lat, lat) AS lat, COALESCE(user_lon, lon) AS lon, hidden, date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = files.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = files.id AND ft.source = 1),
         CASE WHEN user_lat IS NOT NULL THEN loc_source WHEN lat IS NOT NULL THEN 'exif' END,
         duration_ms
         FROM files WHERE hash=?1 LIMIT 1",
    )?;
    let mut rows = stmt.query_map(params![hash], file_row_from_row)?;
    rows.next().transpose()
}

fn db_files_by_hash(conn: &Connection, hash: &str) -> rusqlite::Result<Vec<(i64, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT f.folder_id, fo.path, f.name
         FROM files f JOIN folders fo ON fo.id = f.folder_id
         WHERE f.hash = ?1",
    )?;
    let rows = stmt.query_map(params![hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    rows.collect()
}

fn db_get_file_path(conn: &Connection, id: i64) -> rusqlite::Result<Option<PathBuf>> {
    let mut stmt = conn.prepare(
        "SELECT fo.path, f.name
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE f.id = ?1
         LIMIT 1",
    )?;
    let mut rows = stmt.query_map(params![id], |r| {
        let folder_path: String = r.get(0)?;
        let name: String = r.get(1)?;
        Ok((folder_path, name))
    })?;
    match rows.next().transpose()? {
        Some((folder_path, name)) => Ok(Some(PathBuf::from(folder_path).join(name))),
        None => Ok(None),
    }
}

fn db_list_folders(conn: &Connection) -> rusqlite::Result<Vec<FolderRow>> {
    let mut stmt = conn.prepare(
        "SELECT fo.id, fo.root_id, fo.path, fo.sidecar_mtime, fo.last_scanned,
                COUNT(fi.id) AS file_count, fo.hidden
         FROM folders fo
         LEFT JOIN files fi ON fi.folder_id = fo.id
         GROUP BY fo.id
         ORDER BY fo.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(FolderRow {
            id: r.get(0)?,
            root_id: r.get(1)?,
            path: r.get(2)?,
            sidecar_mtime: r.get(3)?,
            last_scanned: r.get(4)?,
            file_count: r.get(5)?,
            hidden: r.get(6)?,
        })
    })?;
    rows.collect()
}

fn db_list_files(conn: &Connection, folder_id: i64) -> rusqlite::Result<Vec<FileRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, name, mtime, COALESCE(date_override, taken_at) AS taken_at, rating, caption, kind, thumb_state,
                hash, width, height, orientation, edit_digest, COALESCE(user_lat, lat) AS lat, COALESCE(user_lon, lon) AS lon, hidden, date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 1),
         CASE WHEN user_lat IS NOT NULL THEN loc_source WHEN lat IS NOT NULL THEN 'exif' END,
         duration_ms
         FROM files f WHERE f.folder_id=?1 AND {VISIBLE_FILE} ORDER BY name"
    ))?;
    let rows = stmt.query_map(params![folder_id], file_row_from_row)?;
    rows.collect()
}

// Shared by db_list_library_sections and db_get_library_section: date is
// the override when set, else the earliest photo date (MIN() ignores NULLs,
// so a folder with a mix of dated and undated photos is dated by the dated
// ones), else NULL. mtime is a true UTC instant while photo dates are
// wall-clock, so it is not used as a fallback. recent is the latest mtime,
// for the "recent changes" flat-view sort.
const SECTION_ROW_SELECT: &str = "
SELECT fo.id, fo.path, COUNT(f.id) c, fo.display_name,
       COALESCE(fo.date_override, MIN(COALESCE(f.date_override, f.taken_at))) AS date,
       MAX(f.mtime) AS recent, fo.description, fo.hidden,
       COALESCE(SUM(f.kind = 2), 0) AS videos
FROM folders fo
JOIN files f ON f.folder_id = fo.id AND (show_hidden() OR (f.hidden = 0 AND fo.hidden = 0))
";

fn section_row_from_row(r: &rusqlite::Row) -> rusqlite::Result<SectionRow> {
    Ok(SectionRow {
        folder_id: r.get(0)?,
        path: r.get(1)?,
        count: r.get(2)?,
        display_name: r.get(3)?,
        date: r.get(4)?,
        recent: r.get(5)?,
        description: r.get(6)?,
        hidden: r.get(7)?,
        videos: r.get(8)?,
    })
}

fn db_list_library_sections(conn: &Connection) -> rusqlite::Result<Vec<SectionRow>> {
    let sql = format!("{SECTION_ROW_SELECT} GROUP BY fo.id HAVING c > 0 ORDER BY fo.path");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], section_row_from_row)?;
    rows.collect()
}

/// Single-folder variant of `db_list_library_sections`, for `set_folder_meta`'s
/// return value: the fresh `SectionRow` for the one folder just edited.
/// Returns `None` if the folder has no files (same `HAVING c > 0` rule).
fn db_get_library_section(conn: &Connection, folder_id: i64) -> rusqlite::Result<Option<SectionRow>> {
    let sql = format!("{SECTION_ROW_SELECT} WHERE fo.id = ?1 GROUP BY fo.id HAVING c > 0");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![folder_id], section_row_from_row)?;
    rows.next().transpose()
}

fn db_list_files_ordered(conn: &Connection, folder_id: i64) -> rusqlite::Result<Vec<FileRow>> {
    // ORDER BY taken_at ASC NULLS LAST, name ASC — stable timeline order
    // that is independent of thumb_state so cells never reorder as thumbnails arrive.
    let mut stmt = conn.prepare(&format!(
        "SELECT id, name, mtime, COALESCE(date_override, taken_at) AS taken_at, rating, caption, kind, thumb_state,
                hash, width, height, orientation, edit_digest, COALESCE(user_lat, lat) AS lat, COALESCE(user_lon, lon) AS lon, hidden, date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 1),
         CASE WHEN user_lat IS NOT NULL THEN loc_source WHEN lat IS NOT NULL THEN 'exif' END,
         duration_ms
         FROM files f WHERE f.folder_id=?1 AND {VISIBLE_FILE}
         ORDER BY COALESCE(date_override, taken_at) IS NULL, COALESCE(date_override, taken_at) ASC, name ASC"
    ))?;
    let rows = stmt.query_map(params![folder_id], file_row_from_row)?;
    rows.collect()
}

/// `(id, hash)` for every file under `root_id`, in no particular order.
fn db_list_file_hashes_for_root(
    conn: &Connection,
    root_id: i64,
) -> rusqlite::Result<Vec<(i64, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.hash
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE fo.root_id = ?1",
    )?;
    let rows = stmt.query_map(params![root_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// Which of `hashes` still appear on at least one file row. Chunked at 500
/// per query to stay under SQLite's default bound-parameter limit (999),
/// so a large root's worth of hashes is a handful of queries, not one per
/// hash.
fn db_hashes_still_referenced(conn: &Connection, hashes: &[String]) -> rusqlite::Result<HashSet<String>> {
    let mut found = HashSet::new();
    for chunk in hashes.chunks(500) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT DISTINCT hash FROM files WHERE hash IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> =
            chunk.iter().map(|h| h as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |r| r.get::<_, String>(0))?;
        for row in rows {
            found.insert(row?);
        }
    }
    Ok(found)
}

/// Chunked at 500 per query for the same reason as
/// `db_hashes_still_referenced`. Two files can share a hash (the same photo
/// indexed under two roots); the lowest file id wins, which is the row
/// `db_find_file_by_hash`'s `LIMIT 1` would also return.
fn db_files_by_hashes(
    conn: &Connection,
    hashes: &[String],
) -> rusqlite::Result<HashMap<String, FileRow>> {
    let mut found: HashMap<String, FileRow> = HashMap::new();
    for chunk in hashes.chunks(500) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, name, mtime, COALESCE(date_override, taken_at) AS taken_at, rating, caption, kind, thumb_state,
                    hash, width, height, orientation, edit_digest, COALESCE(user_lat, lat) AS lat, COALESCE(user_lon, lon) AS lon, hidden, date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 1),
         CASE WHEN user_lat IS NOT NULL THEN loc_source WHEN lat IS NOT NULL THEN 'exif' END,
         duration_ms
             FROM files f WHERE f.hash IN ({placeholders}) AND {VISIBLE_FILE} ORDER BY id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> =
            chunk.iter().map(|h| h as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), file_row_from_row)?;
        for row in rows {
            let row = row?;
            if let Some(hash) = row.hash.clone() {
                found.entry(hash).or_insert(row);
            }
        }
    }
    Ok(found)
}

/// `db_files_by_hashes` keyed by file id, for callers that hold ids.
fn db_files_by_ids(conn: &Connection, ids: &[i64]) -> rusqlite::Result<HashMap<i64, FileRow>> {
    let mut found: HashMap<i64, FileRow> = HashMap::new();
    for chunk in ids.chunks(500) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, name, mtime, COALESCE(date_override, taken_at) AS taken_at, rating, caption, kind, thumb_state,
                    hash, width, height, orientation, edit_digest, COALESCE(user_lat, lat) AS lat, COALESCE(user_lon, lon) AS lon, hidden, date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 1),
         CASE WHEN user_lat IS NOT NULL THEN loc_source WHEN lat IS NOT NULL THEN 'exif' END,
         duration_ms
             FROM files f WHERE f.id IN ({placeholders}) AND {VISIBLE_FILE}"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|i| i as &dyn rusqlite::ToSql).collect();
        for row in stmt.query_map(params.as_slice(), file_row_from_row)? {
            let row = row?;
            found.insert(row.id, row);
        }
    }
    Ok(found)
}

fn db_list_files_needing_ingest(
    conn: &Connection,
    root_id: i64,
) -> rusqlite::Result<Vec<IngestCandidate>> {
    use crate::types::FileKind;
    let mut stmt = conn.prepare(
        "SELECT f.id, f.folder_id, f.name, fo.path, f.kind
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE fo.root_id = ?1 AND f.hash IS NULL
         ORDER BY f.id",
    )?;
    let rows = stmt.query_map(params![root_id], |r| {
        Ok(IngestCandidate {
            id: r.get(0)?,
            folder_id: r.get(1)?,
            name: r.get(2)?,
            folder_path: r.get(3)?,
            kind: FileKind::from_i64(r.get::<_, i64>(4)?),
        })
    })?;
    rows.collect()
}

/// Batch update for the quick pass: all items in a single transaction.
fn db_update_file_quick_batch(conn: &Connection, items: Vec<FileQuick>) -> rusqlite::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "UPDATE files SET taken_at=?1, width=?2, height=?3,
                              orientation=?4, thumb_state=?5, lat=?6, lon=?7
             WHERE id=?8",
        )?;
        for q in &items {
            stmt.execute(params![
                q.taken_at,
                q.width,
                q.height,
                q.orientation,
                q.thumb_state as i64,
                q.lat,
                q.lon,
                q.id
            ])?;
            replace_file_tags(&tx, q.id, 1, &q.keywords)?;
            refresh_place(&tx, q.id)?;
        }
    }
    tx.commit()
}

fn db_list_files_needing_quick(
    conn: &Connection,
    root_id: i64,
) -> rusqlite::Result<Vec<IngestCandidate>> {
    use crate::types::FileKind;
    // Candidates: supported images the quick pass has not reached yet.
    // thumb_state=0 (None) is the whole test. The row may already carry a hash:
    // a schema wipe hands unchanged files their hash back, but their EXIF fields
    // and quick thumbnail still come from this pass, so hash IS NULL must not be
    // part of the filter.
    //
    // thumb_state=3 (NoEmbedded) means the quick pass already ran and found no
    // embedded thumbnail.  Those files are excluded here so rescans skip them.
    let mut stmt = conn.prepare(
        "SELECT f.id, f.folder_id, f.name, fo.path, f.kind
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE fo.root_id = ?1
           AND f.kind = 0
           AND f.thumb_state = 0
         ORDER BY f.id",
    )?;
    let rows = stmt.query_map(params![root_id], |r| {
        Ok(IngestCandidate {
            id: r.get(0)?,
            folder_id: r.get(1)?,
            name: r.get(2)?,
            folder_path: r.get(3)?,
            kind: FileKind::from_i64(r.get::<_, i64>(4)?),
        })
    })?;
    rows.collect()
}

fn db_list_files_needing_quality(
    conn: &Connection,
    root_id: i64,
) -> rusqlite::Result<Vec<IngestCandidate>> {
    use crate::types::FileKind;
    // Seed the quality queue with supported images that have NO usable quick thumb.
    // This covers:
    //   thumb_state=0 (None) — never touched by any pass, or stat-change reset.
    //   thumb_state=3 (NoEmbedded) — quick pass ran, no embedded thumb found; file
    //     still needs a quality pass to get a generated thumbnail.
    // Files with EmbeddedShown (1) are served fine by the ~160 px embedded thumbnail
    // at grid cell sizes; they wait until the user scrolls them into view.
    let mut stmt = conn.prepare(
        "SELECT f.id, f.folder_id, f.name, fo.path, f.kind
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE fo.root_id = ?1
           AND f.kind = 0
           AND f.thumb_state IN (0, 3)
         ORDER BY f.id",
    )?;
    let rows = stmt.query_map(params![root_id], |r| {
        Ok(IngestCandidate {
            id: r.get(0)?,
            folder_id: r.get(1)?,
            name: r.get(2)?,
            folder_path: r.get(3)?,
            kind: FileKind::from_i64(r.get::<_, i64>(4)?),
        })
    })?;
    rows.collect()
}

fn db_get_ingest_candidates(
    conn: &Connection,
    ids: &[i64],
) -> rusqlite::Result<Vec<IngestCandidate>> {
    use crate::types::FileKind;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Build a parameterised IN clause.  rusqlite doesn't support array binding
    // directly, so we build the placeholder list manually.
    let placeholders: String = ids
        .iter()
        .enumerate()
        .map(|(i, _)| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT f.id, f.folder_id, f.name, fo.path, f.kind
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE f.id IN ({placeholders})
           AND f.thumb_state != 2"
    );
    let mut stmt = conn.prepare(&sql)?;
    // Bind each id positionally.
    let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
        Ok(IngestCandidate {
            id: r.get(0)?,
            folder_id: r.get(1)?,
            name: r.get(2)?,
            folder_path: r.get(3)?,
            kind: FileKind::from_i64(r.get::<_, i64>(4)?),
        })
    })?;
    rows.collect()
}

/// SQL for "`{alias}.path` is the folder at parameter `?k` or inside it",
/// compared by whole path components: `/a/photos-old` is not under
/// `/a/photos`.
fn path_under(alias: &str, k: usize) -> String {
    format!("({alias}.path = ?{k} OR substr({alias}.path, 1, length(?{k}) + 1) = ?{k} || '/')")
}

/// ` AND NOT (...)` excluding folders under any of `n` paths bound from
/// parameter `?first` on; empty when `n` is 0.
fn not_under_clause(alias: &str, first: usize, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let parts: Vec<String> = (first..first + n).map(|k| path_under(alias, k)).collect();
    format!(" AND NOT ({})", parts.join(" OR "))
}

fn root_and_paths(root_id: i64, paths: &[String]) -> Vec<rusqlite::types::Value> {
    let mut v = vec![rusqlite::types::Value::Integer(root_id)];
    v.extend(paths.iter().map(|p| rusqlite::types::Value::Text(crate::pathkey::sql_prefix(p).to_owned())));
    v
}

fn db_list_face_candidates(conn: &Connection, root_id: i64, no_faces: &[String]) -> rusqlite::Result<Vec<FaceCandidate>> {
    let sql = format!(
        "SELECT f.id, f.folder_id, fo.path, f.name, f.hash, f.orientation
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE fo.root_id = ?1
           AND f.kind = 0
           AND (LOWER(f.name) LIKE '%.jpg' OR LOWER(f.name) LIKE '%.jpeg'){}
         ORDER BY fo.path, f.name",
        not_under_clause("fo", 2, no_faces.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(root_and_paths(root_id, no_faces)), |r| {
        Ok(FaceCandidate {
            id: r.get(0)?,
            folder_id: r.get(1)?,
            folder_path: r.get(2)?,
            name: r.get(3)?,
            hash: r.get(4)?,
            orientation: r.get(5)?,
        })
    })?;
    rows.collect()
}

fn db_list_files_needing_quick_in_folder(
    conn: &Connection,
    folder_id: i64,
) -> rusqlite::Result<Vec<IngestCandidate>> {
    use crate::types::FileKind;
    // Same criteria as db_list_files_needing_quick but scoped to one folder.
    // Used by scan_folder (watcher-triggered single-folder reconcile).
    let mut stmt = conn.prepare(
        "SELECT f.id, f.folder_id, f.name, fo.path, f.kind
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE f.folder_id = ?1
           AND f.kind = 0
           AND f.thumb_state = 0
         ORDER BY f.id",
    )?;
    let rows = stmt.query_map(params![folder_id], |r| {
        Ok(IngestCandidate {
            id: r.get(0)?,
            folder_id: r.get(1)?,
            name: r.get(2)?,
            folder_path: r.get(3)?,
            kind: FileKind::from_i64(r.get::<_, i64>(4)?),
        })
    })?;
    rows.collect()
}

fn db_get_file_thumb_info(conn: &Connection, id: i64) -> rusqlite::Result<Option<FileThumbInfo>> {
    let mut stmt = conn.prepare(
        "SELECT hash, thumb_state FROM files WHERE id = ?1 LIMIT 1",
    )?;
    let mut rows = stmt.query_map(params![id], |r| {
        let hash: Option<String> = r.get(0)?;
        let thumb_state = ThumbState::from_i64(r.get::<_, i64>(1)?);
        Ok((hash, thumb_state))
    })?;
    rows.next().transpose()
}

fn db_get_file_meta_for_write(conn: &Connection, id: i64) -> rusqlite::Result<Option<FileMeta>> {
    let mut stmt = conn.prepare(
        "SELECT fo.path, f.name, f.folder_id, f.hash
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE f.id = ?1
         LIMIT 1",
    )?;
    let mut rows = stmt.query_map(params![id], |r| {
        Ok(FileMeta {
            folder_path: r.get(0)?,
            name: r.get(1)?,
            folder_id: r.get(2)?,
            hash: r.get(3)?,
        })
    })?;
    rows.next().transpose()
}

/// Return a folder's own absolute path by id, independent of whether it has any
/// files. Used by `get_folder_meta`/`set_folder_meta` to find the sidecar to
/// load: unlike `list_library_sections`, folder metadata commands must work on a
/// folder before it has any indexed files.
fn db_get_folder_path(conn: &Connection, folder_id: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT path FROM folders WHERE id=?1", params![folder_id], |r| r.get(0))
        .optional()
}

fn db_folder_root(conn: &Connection, folder_id: i64) -> rusqlite::Result<Option<(i64, PathBuf)>> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.path
         FROM folders fo
         JOIN roots r ON r.id = fo.root_id
         WHERE fo.id = ?1
         LIMIT 1",
    )?;
    let mut rows = stmt.query_map(params![folder_id], |r| {
        let root_id: i64 = r.get(0)?;
        let root_path: String = r.get(1)?;
        Ok((root_id, PathBuf::from(root_path)))
    })?;
    rows.next().transpose()
}

/// Update rating/caption/has_edits for one file and folders.sidecar_mtime in a
/// single transaction.  Called after a successful sidecar write to keep the DB
/// cache consistent and suppress a self-triggered reconcile.
#[allow(clippy::too_many_arguments)]
fn db_update_file_meta(
    conn: &Connection,
    file_id: i64,
    folder_id: i64,
    rating: i64,
    caption: Option<String>,
    has_edits: bool,
    edit_digest: Option<String>,
    hidden: bool,
    date_override: Option<i64>,
    updated_at: Option<i64>,
    tags: Vec<String>,
    location: Option<(f64, f64, String)>,
    sidecar_mtime: i64,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE files SET rating=?1, caption=?2, has_edits=?3, edit_digest=?4, hidden=?5,
                          date_override=?6, updated_at=?7, user_lat=?8, user_lon=?9, loc_source=?10 WHERE id=?11",
        params![
            rating, caption, has_edits as i64, edit_digest, hidden as i64, date_override, updated_at,
            location.as_ref().map(|l| l.0), location.as_ref().map(|l| l.1), location.as_ref().map(|l| l.2.clone()),
            file_id
        ],
    )?;
    replace_file_tags(&tx, file_id, 0, &tags)?;
    refresh_place(&tx, file_id)?;
    tx.execute(
        "UPDATE folders SET sidecar_mtime=?1 WHERE id=?2",
        params![sidecar_mtime, folder_id],
    )?;
    tx.commit()
}

// ── Albums mirror ─────────────────────────────────────

fn db_list_albums(conn: &Connection) -> rusqlite::Result<Vec<AlbumRow>> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.name, a.updated, COUNT(af.hash)
         FROM albums a
         LEFT JOIN album_files af ON af.album_id = a.id
         GROUP BY a.id
         ORDER BY a.name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(AlbumRow {
            id: r.get(0)?,
            name: r.get(1)?,
            updated: r.get(2)?,
            photo_count: r.get(3)?,
        })
    })?;
    rows.collect()
}

fn db_get_album_hashes(conn: &Connection, id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT hash FROM album_files WHERE album_id=?1 ORDER BY position",
    )?;
    let rows = stmt.query_map(params![id], |r| r.get(0))?;
    rows.collect()
}

/// Replace one album's row and its `album_files` rows wholesale, in one
/// transaction: upsert the `albums` row, delete its old `album_files` rows,
/// re-insert the given hashes in order. Whole-replace (rather than a diff)
/// keeps this simple and matches the size of one album's mutation.
fn db_upsert_album_mirror(
    conn: &Connection,
    id: &str,
    name: &str,
    updated: i64,
    hashes: &[String],
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO albums (id, name, updated) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET name=excluded.name, updated=excluded.updated",
        params![id, name, updated],
    )?;
    tx.execute("DELETE FROM album_files WHERE album_id=?1", params![id])?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO album_files (album_id, hash, position) VALUES (?1, ?2, ?3)",
        )?;
        for (i, hash) in hashes.iter().enumerate() {
            ins.execute(params![id, hash, i as i64])?;
        }
    }
    tx.commit()
}

/// Startup rebuild: wipe the whole mirror and reinsert every album loaded off
/// disk, in one transaction. Called once at startup with the result of
/// `albums::load_all` -- a corrupt album file never reaches here because
/// `load_all` already skipped it.
fn db_rebuild_albums_mirror(
    conn: &Connection,
    albums: Vec<(String, String, i64, Vec<String>)>,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM album_files", [])?;
    tx.execute("DELETE FROM albums", [])?;
    {
        let mut ins_album = tx.prepare("INSERT INTO albums (id, name, updated) VALUES (?1, ?2, ?3)")?;
        let mut ins_file =
            tx.prepare("INSERT INTO album_files (album_id, hash, position) VALUES (?1, ?2, ?3)")?;
        for (id, name, updated, hashes) in &albums {
            ins_album.execute(params![id, name, updated])?;
            for (i, hash) in hashes.iter().enumerate() {
                ins_file.execute(params![id, hash, i as i64])?;
            }
        }
    }
    tx.commit()
}

/// Fetch up to `limit` preview FileRows for each folder-path prefix.
///
/// Subtree range trick: instead of LIKE (case-insensitive on SQLite, defeats
/// the index), we use:
///
///   `fo.path >= (prefix || '/')  AND  fo.path < (prefix || '0')`
///
/// '0' is the ASCII character immediately after '/'.  This range matches
/// exactly the set of paths that start with `prefix/`, using the btree index
/// on `folders.path`.  It correctly excludes sibling folders that share the
/// same prefix string (e.g. "/r/a" does NOT match "/r/ab").
///
/// The exact folder itself (`fo.path = prefix`) is covered by a separate OR
/// branch so that files directly inside the named folder are included too.
///
/// Ordering: taken_at ascending NULLS LAST, then id — fully deterministic and
/// INDEPENDENT of thumbnail state. Preferring thumbed files here caused the
/// preview set to reshuffle on every generation event, so tile collages kept
/// flashing and never settled; a stable set converges instead, because
/// on-demand generation targets exactly the files being displayed.
fn db_subtree_previews(
    conn: &Connection,
    prefixes: &[String],
    limit: u32,
) -> rusqlite::Result<HashMap<String, Vec<FileRow>>> {
    let mut result: HashMap<String, Vec<FileRow>> = HashMap::with_capacity(prefixes.len());

    // Prepare once, execute per prefix.
    let mut stmt = conn.prepare(
        "SELECT f.id, f.name, f.mtime, COALESCE(f.date_override, f.taken_at) AS taken_at, f.rating, f.caption,
                f.kind, f.thumb_state, f.hash, f.width, f.height, f.orientation, f.edit_digest, COALESCE(f.user_lat, f.lat) AS lat, COALESCE(f.user_lon, f.lon) AS lon, f.hidden, f.date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 1),
         CASE WHEN f.user_lat IS NOT NULL THEN f.loc_source WHEN f.lat IS NOT NULL THEN 'exif' END,
         f.duration_ms
         FROM files f
         JOIN folders fo ON fo.id = f.folder_id
         WHERE fo.path = ?1
            OR (fo.path >= (?1 || '/') AND fo.path < (?1 || '0'))
         ORDER BY
           COALESCE(f.date_override, f.taken_at) IS NULL,
           f.taken_at,
           f.id
         LIMIT ?2",
    )?;

    for prefix in prefixes {
        let rows = stmt.query_map(params![crate::pathkey::sql_prefix(prefix), limit], file_row_from_row)?;
        let files: rusqlite::Result<Vec<FileRow>> = rows.collect();
        result.insert(prefix.clone(), files?);
    }

    Ok(result)
}

/// Build a safe FTS5 MATCH expression for one whitespace token.
///
/// Strips embedded `"` and wraps the token as a quoted prefix term: `lake` →
/// `"lake"*`. Returns `None` if the token is empty after stripping (e.g. the
/// token was just `"`), so the per-token OR clause can skip it.
fn fts_token(tok: &str) -> Option<String> {
    let escaped = tok.replace('"', "");
    if escaped.is_empty() {
        None
    } else {
        Some(format!("\"{}\"*", escaped))
    }
}

/// Execute a parameterised search query built from `filter`.
///
/// SQL is assembled dynamically: the base SELECT is always present; each
/// active filter appends a clause.  All values are bound as parameters so
/// there is no SQL injection risk regardless of user input.
fn db_search_files(conn: &Connection, filter: SearchFilter) -> rusqlite::Result<Vec<FileRow>> {
    // Each whitespace token becomes its own (fts_form, lowercased token) pair. A
    // token that reduces to nothing after fts_token's quote-strip is dropped
    // entirely, matching the old build_fts_query behaviour of ignoring it rather
    // than requiring an empty match.
    let mut tokens: Vec<(String, String)> = Vec::new();
    if let Some(text) = filter.text.as_deref() {
        for tok in text.split_whitespace() {
            if let Some(fts_form) = fts_token(tok) {
                tokens.push((fts_form, tok.to_lowercase()));
            }
        }
    }
    let has_text        = !tokens.is_empty();
    let has_min_rating  = filter.min_rating.map(|r| r > 0).unwrap_or(false);
    let has_date_from   = filter.date_from.is_some();
    let has_date_to     = filter.date_to.is_some();
    let has_folder      = filter.folder_prefix.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
    let has_location    = filter.has_location.unwrap_or(false);
    let has_updated     = filter.updated_since.is_some();
    let has_tag         = filter.tag.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);
    let has_place       = filter.place.as_deref().map(|p| !p.is_empty()).unwrap_or(false);

    // All-empty filter → return empty (browse path handles the unconditional case).
    if !has_text && !has_min_rating && !has_date_from && !has_date_to && !has_folder && !has_location && !has_updated && !has_tag && !has_place {
        return Ok(Vec::new());
    }

    // ── Build SQL ─────────────────────────────────────────────────────────────

    let mut sql = String::from(
        "SELECT f.id, f.name, f.mtime, COALESCE(f.date_override, f.taken_at) AS taken_at, f.rating, f.caption,
                f.kind, f.thumb_state, f.hash, f.width, f.height, f.orientation, f.edit_digest, COALESCE(f.user_lat, f.lat) AS lat, COALESCE(f.user_lon, f.lon) AS lon, f.hidden, f.date_override,
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 0),
         (SELECT group_concat(tag, char(31)) FROM file_tags ft WHERE ft.file_id = f.id AND ft.source = 1),
         CASE WHEN f.user_lat IS NOT NULL THEN f.loc_source WHEN f.lat IS NOT NULL THEN 'exif' END,
         f.duration_ms
         FROM files f",
    );

    // folders is needed both for an explicit folder_prefix filter and for the
    // per-token folder-path match below, so join it once for either case.
    if has_text || has_folder {
        sql.push_str(" JOIN folders fo ON fo.id = f.folder_id");
    }

    let mut where_clauses: Vec<String> = Vec::new();
    // Hidden pictures stay out of search results too.
    where_clauses.push(VISIBLE_FILE.to_string());
    let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    // A token matches if it hits the caption (FTS prefix match), the filename,
    // or the folder path; tokens across the row are ANDed. instr(lower(...))
    // rather than LIKE means `_` and `%` in real filenames need no escaping.
    // lower() only folds ASCII, which is fine for this library's filenames and
    // paths.
    for (fts_form, lower_tok) in &tokens {
        where_clauses.push(
            "(f.id IN (SELECT rowid FROM files_fts WHERE files_fts MATCH ?) \
              OR instr(lower(f.name), ?) > 0 \
              OR instr(lower(fo.path), ?) > 0 \
              OR f.id IN (SELECT file_id FROM file_tags WHERE instr(lower(tag), ?) > 0))"
                .to_string(),
        );
        params_vec.push(Box::new(fts_form.clone()));
        params_vec.push(Box::new(lower_tok.clone()));
        params_vec.push(Box::new(lower_tok.clone()));
        params_vec.push(Box::new(lower_tok.clone()));
    }
    if has_folder {
        where_clauses.push("(fo.path = ? OR (fo.path >= (? || '/') AND fo.path < (? || '0')))".to_string());
        let prefix = crate::pathkey::sql_prefix(filter.folder_prefix.as_deref().unwrap()).to_owned();
        params_vec.push(Box::new(prefix.clone())); // fo.path = ?
        params_vec.push(Box::new(prefix.clone())); // fo.path >= (? || '/')
        params_vec.push(Box::new(prefix));          // fo.path < (? || '0')
    }
    if has_min_rating {
        where_clauses.push("f.rating >= ?".to_string());
        params_vec.push(Box::new(filter.min_rating.unwrap()));
    }
    if has_location {
        where_clauses.push("COALESCE(f.user_lat, f.lat) IS NOT NULL".to_string());
    }
    if has_updated {
        where_clauses.push("f.updated_at >= ?".to_string());
        params_vec.push(Box::new(filter.updated_since.unwrap()));
    }
    if has_tag {
        where_clauses.push("f.id IN (SELECT file_id FROM file_tags WHERE tag = ? COLLATE NOCASE)".to_string());
        params_vec.push(Box::new(filter.tag.clone().unwrap().trim().to_owned()));
    }
    if has_place {
        where_clauses.push("f.place = ?".to_string());
        params_vec.push(Box::new(filter.place.clone().unwrap()));
    }
    if has_date_from {
        where_clauses.push("COALESCE(f.date_override, f.taken_at) >= ?".to_string());
        params_vec.push(Box::new(filter.date_from.unwrap()));
    }
    if has_date_to {
        where_clauses.push("COALESCE(f.date_override, f.taken_at) <= ?".to_string());
        params_vec.push(Box::new(filter.date_to.unwrap()));
    }

    if !where_clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&where_clauses.join(" AND "));
    }

    // No FTS join means no bm25 to rank by (matches can come from filename or
    // folder path with no relevance score); order chronologically, NULLs last,
    // then by name for a stable tiebreak.
    sql.push_str(" ORDER BY COALESCE(f.date_override, f.taken_at) IS NULL, COALESCE(f.date_override, f.taken_at) ASC, f.name");

    let limit = filter.limit.unwrap_or(2000);
    sql.push_str(&format!(" LIMIT {limit}"));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(params_vec.iter().map(|b| b.as_ref())),
        file_row_from_row,
    )?;
    rows.collect()
}

fn file_row_from_row(r: &rusqlite::Row) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        name: r.get(1)?,
        mtime: r.get(2)?,
        taken_at: r.get(3)?,
        rating: r.get(4)?,
        caption: r.get(5)?,
        kind: FileKind::from_i64(r.get::<_, i64>(6)?),
        thumb_state: ThumbState::from_i64(r.get::<_, i64>(7)?),
        hash: r.get(8)?,
        width: r.get(9)?,
        height: r.get(10)?,
        orientation: r.get(11)?,
        edit_digest: r.get(12)?,
        lat: r.get(13)?,
        lon: r.get(14)?,
        hidden: r.get::<_, i64>(15)? != 0,
        date_override: r.get(16)?,
        tags: split_tags(r.get::<_, Option<String>>(17)?),
        file_tags: split_tags(r.get::<_, Option<String>>(18)?),
        location_source: r.get(19)?,
        duration_ms: r.get(20)?,
    })
}

/// `group_concat(tag, char(31))` back into a list.
fn split_tags(joined: Option<String>) -> Vec<String> {
    joined
        .map(|j| j.split('\u{1f}').filter(|t| !t.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Replace a file's tags of one `source`. Tags are stored as given; callers
/// normalise.
fn replace_file_tags(conn: &Connection, file_id: i64, source: i64, tags: &[String]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM file_tags WHERE file_id = ?1 AND source = ?2", params![file_id, source])?;
    if !tags.is_empty() {
        let mut ins = conn.prepare("INSERT OR IGNORE INTO file_tags (file_id, tag, source) VALUES (?1, ?2, ?3)")?;
        for t in tags {
            ins.execute(params![file_id, t, source])?;
        }
    }
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn open_test_db(dir: &TempDir) -> Db {
        let path = dir.path().join("test.db");
        Db::open(&path).expect("open failed")
    }

    #[test]
    fn schema_creation_and_user_version() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");

        // Fresh open creates schema and sets user_version=CURRENT_VERSION.
        let conn = create_fresh(&db_path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, CURRENT_VERSION);
        drop(conn);

        // Open again — version matches, should succeed without recreation.
        let conn2 = open_or_recreate(&db_path).unwrap();
        let v2: i64 = conn2.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v2, CURRENT_VERSION);
        drop(conn2);
    }

    #[test]
    fn user_version_mismatch_wipes_and_recreates() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");

        // Write a DB with version=99 and no roots table at all (there was
        // never a schema applied). open_or_recreate must still recreate
        // cleanly. Root salvage degrading to zero rows is covered by
        // user_version_mismatch_preserves_roots_across_recreate and
        // user_version_mismatch_with_unreadable_roots_recreates_cleanly below.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
        }

        // open_or_recreate should delete it and create fresh.
        let conn = open_or_recreate(&db_path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, CURRENT_VERSION);
        // Table should exist.
        conn.execute_batch("SELECT 1 FROM roots LIMIT 1").unwrap();
    }

    #[test]
    fn user_version_mismatch_preserves_roots_across_recreate() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");

        // Build a DB at the current schema with two roots (one with a
        // marker, one offline with no marker), a folder, and a file, then
        // force a version mismatch so open_or_recreate treats it as stale.
        {
            let conn = create_fresh(&db_path).unwrap();
            conn.execute(
                "INSERT INTO roots (path, marker, online, added_at)
                 VALUES ('/mnt/a', 'IMG_0001.JPG', 1, 1000)",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO roots (path, marker, online, added_at)
                 VALUES ('/mnt/b', NULL, 0, 2000)",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO folders (root_id, path) VALUES (1, '/mnt/a/2024')",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO files (folder_id, name, size, mtime) VALUES (1, 'x.jpg', 1, 1)",
                [],
            ).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
        }

        let conn = open_or_recreate(&db_path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, CURRENT_VERSION);

        let mut stmt = conn
            .prepare("SELECT path, marker, online FROM roots ORDER BY path")
            .unwrap();
        let rows: Vec<(String, Option<String>, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("/mnt/a".to_owned(), Some("IMG_0001.JPG".to_owned()), 1),
                // online resets to 1 even though it was 0 before the wipe;
                // the next scan's check_root_online re-evaluates it.
                ("/mnt/b".to_owned(), None, 1),
            ]
        );

        let folders_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM folders", [], |r| r.get(0)).unwrap();
        let files_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
        assert_eq!(folders_count, 0, "folders must not survive the wipe");
        assert_eq!(files_count, 0, "files must not survive the wipe");
    }

    #[test]
    fn user_version_mismatch_carries_hashes_to_rescanned_files() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");

        {
            let conn = create_fresh(&db_path).unwrap();
            conn.execute(
                "INSERT INTO roots (path, marker, online, added_at)
                 VALUES ('/mnt/a', NULL, 1, 1000)",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO folders (root_id, path) VALUES (1, '/mnt/a/2024')",
                [],
            ).unwrap();
            conn.execute_batch(
                "INSERT INTO files (folder_id, name, size, mtime, hash) VALUES (1, 'a.jpg', 10, 100, 'aaaa');
                 INSERT INTO files (folder_id, name, size, mtime, hash) VALUES (1, 'b.jpg', 20, 200, 'bbbb');
                 INSERT INTO files (folder_id, name, size, mtime, hash) VALUES (1, 'c.jpg', 30, 300, NULL);
                 PRAGMA user_version = 1",
            ).unwrap();
        }

        let conn = open_or_recreate(&db_path).unwrap();
        let files_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
        let salvaged_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM salvaged_hashes", [], |r| r.get(0)).unwrap();
        assert_eq!(files_count, 0);
        assert_eq!(salvaged_count, 2, "only files with a hash are carried");

        conn.execute(
            "INSERT INTO folders (root_id, path) VALUES (1, '/mnt/a/2024')",
            [],
        ).unwrap();
        let stat = |name: &str, size: i64, mtime: i64| FileStat {
            folder_id: 1,
            name: name.into(),
            size,
            mtime,
            kind: FileKind::SupportedImage,
        };
        db_upsert_files_stat(
            &conn,
            vec![
                stat("a.jpg", 10, 100),
                stat("b.jpg", 20, 201), // mtime changed: hash must not carry
                stat("c.jpg", 30, 300),
                stat("d.jpg", 40, 400),
            ],
        ).unwrap();

        let hash_of = |name: &str| -> Option<String> {
            conn.query_row(
                "SELECT hash FROM files WHERE folder_id = 1 AND name = ?1",
                params![name],
                |r| r.get(0),
            ).unwrap()
        };
        assert_eq!(hash_of("a.jpg"), Some("aaaa".to_owned()));
        assert_eq!(hash_of("b.jpg"), None);
        assert_eq!(hash_of("c.jpg"), None);
        assert_eq!(hash_of("d.jpg"), None);
    }

    #[test]
    fn user_version_mismatch_with_unreadable_roots_recreates_cleanly() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");

        // Build a DB at the current schema, then drop the roots table
        // entirely (standing in for a corrupt table or an incompatible
        // future/ancient schema) and force a version mismatch.
        {
            let conn = create_fresh(&db_path).unwrap();
            conn.execute_batch("DROP TABLE roots").unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
        }

        // Salvage must fail closed: open_or_recreate still succeeds and
        // produces a clean, empty roots table rather than erroring out.
        let conn = open_or_recreate(&db_path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, CURRENT_VERSION);
        let roots_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM roots", [], |r| r.get(0)).unwrap();
        assert_eq!(roots_count, 0);
    }

    #[test]
    fn will_recreate_detects_missing_and_version_mismatch() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");

        // Missing DB → would recreate.
        assert!(will_recreate(&db_path), "missing DB should report recreate");

        // Fresh valid DB at CURRENT_VERSION → no recreate.
        { let _db = Db::open(&db_path).unwrap(); }
        assert!(!will_recreate(&db_path), "valid current-version DB should not recreate");

        // Older version → would recreate.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
        }
        assert!(will_recreate(&db_path), "an older DB should report recreate");

        // Newer version → refused, not recreated, so the quick cache must stay.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 999").unwrap();
        }
        assert!(!will_recreate(&db_path), "a newer DB is refused, not recreated");
    }

    #[test]
    fn a_newer_schema_is_refused_and_left_alone() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");
        {
            let db = Db::open(&db_path).unwrap();
            db.add_root(Path::new("/path/to/data"), None).unwrap();
        }
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {}", CURRENT_VERSION + 1)).unwrap();
        }
        let err = Db::open(&db_path).err().expect("a newer schema must not open");
        assert!(err.to_string().contains("newer version of qicasa"), "{err}");
        let conn = Connection::open(&db_path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, CURRENT_VERSION + 1, "the version is left as it was");
        let roots: i64 = conn.query_row("SELECT COUNT(*) FROM roots", [], |r| r.get(0)).unwrap();
        assert_eq!(roots, 1, "the newer DB is left as it was");
    }

    #[test]
    fn open_read_only_reads_but_never_creates_or_rebuilds() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("lib.db");
        assert!(Db::open_read_only(&db_path).is_err(), "missing DB must not be created");
        assert!(!db_path.exists());

        {
            let db = Db::open(&db_path).unwrap();
            db.add_root(Path::new("/path/to/data"), None).unwrap();
        }
        let ro = Db::open_read_only(&db_path).unwrap();
        assert_eq!(ro.list_roots().unwrap().len(), 1);
        drop(ro);

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 999").unwrap();
        }
        assert!(Db::open_read_only(&db_path).is_err(), "schema mismatch must not rebuild");
        let conn = Connection::open(&db_path).unwrap();
        let roots: i64 = conn.query_row("SELECT COUNT(*) FROM roots", [], |r| r.get(0)).unwrap();
        assert_eq!(roots, 1, "the mismatched DB is left as it was");
    }

    #[test]
    fn add_root_and_list_roots() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let id = db.add_root(Path::new("/mnt/photos"), Some("IMG_0001.JPG".into())).unwrap();
        assert!(id > 0);

        let roots = db.list_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, "/mnt/photos");
        assert_eq!(roots[0].marker, Some("IMG_0001.JPG".to_owned()));
        assert!(roots[0].online);
    }

    /// `delete_root` must cascade to folders and files, and must never touch a
    /// different root's rows.
    #[test]
    fn delete_root_cascades_folders_and_files_and_spares_other_roots() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_a = db.add_root(Path::new("/a"), None).unwrap();
        let folder_a = db.upsert_folder(root_a, Path::new("/a/pics")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id: folder_a,
            name: "a.jpg".into(),
            size: 1,
            mtime: 1,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();

        let root_b = db.add_root(Path::new("/b"), None).unwrap();
        let folder_b = db.upsert_folder(root_b, Path::new("/b/pics")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id: folder_b,
            name: "b.jpg".into(),
            size: 1,
            mtime: 1,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();

        db.delete_root(root_a).unwrap();

        let roots: Vec<i64> = db.list_roots().unwrap().iter().map(|r| r.id).collect();
        assert_eq!(roots, vec![root_b]);
        let folders = db.list_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].root_id, root_b);
        assert_eq!(db.list_files(folder_a).unwrap().len(), 0);
        assert_eq!(db.list_files(folder_b).unwrap().len(), 1);
    }

    #[test]
    fn list_file_hashes_for_root_reads_only_that_roots_files() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_a = db.add_root(Path::new("/a"), None).unwrap();
        let folder_a = db.upsert_folder(root_a, Path::new("/a/pics")).unwrap();
        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id: folder_a,
                name: "a.jpg".into(),
                size: 1,
                mtime: 1,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        db.set_file_hash(ids[0], "aaaa".into()).unwrap();

        let root_b = db.add_root(Path::new("/b"), None).unwrap();
        let folder_b = db.upsert_folder(root_b, Path::new("/b/pics")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id: folder_b,
            name: "b.jpg".into(),
            size: 1,
            mtime: 1,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();

        let rows = db.list_file_hashes_for_root(root_a).unwrap();
        assert_eq!(rows, vec![(ids[0], Some("aaaa".to_string()))]);
    }

    /// Adds one JPEG named `name` in `folder` and gives it `hash`.
    fn add_hashed_jpeg(db: &Db, root_id: i64, folder: &str, name: &str, hash: &str) {
        let folder_id = db.upsert_folder(root_id, Path::new(folder)).unwrap();
        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: name.into(),
                size: 1,
                mtime: 1,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        db.set_file_hash(ids[0], hash.into()).unwrap();
    }

    /// A skipped folder and its subfolders drop out of the face candidates and
    /// their count; a sibling sharing the name prefix stays.
    #[test]
    fn face_candidates_leave_out_skipped_folders() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        add_hashed_jpeg(&db, root_id, "/r/stock", "a.jpg", "h1");
        add_hashed_jpeg(&db, root_id, "/r/stock/sub", "b.jpg", "h2");
        add_hashed_jpeg(&db, root_id, "/r/stock-old", "c.jpg", "h3");
        add_hashed_jpeg(&db, root_id, "/r/family", "d.jpg", "h4");

        let skip = vec!["/r/stock".to_string()];
        let names: Vec<String> =
            db.list_face_candidates(root_id, &skip).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["d.jpg".to_string(), "c.jpg".to_string()]);
        assert_eq!(db.count_face_candidates(root_id, &skip).unwrap(), 2);
        assert_eq!(db.count_face_candidates(root_id, &[]).unwrap(), 4);
    }

    /// Only hashes with no copy outside the skipped folders come back, so a
    /// duplicate kept elsewhere keeps its faces.
    #[test]
    fn hashes_only_under_keeps_hashes_with_a_copy_elsewhere() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        add_hashed_jpeg(&db, root_id, "/r/stock", "a.jpg", "only_stock");
        add_hashed_jpeg(&db, root_id, "/r/stock/sub", "b.jpg", "shared");
        add_hashed_jpeg(&db, root_id, "/r/family", "b.jpg", "shared");

        let found = db.hashes_only_under(&["/r/stock".to_string()]).unwrap();
        assert_eq!(found, vec!["only_stock".to_string()]);
        assert!(db.hashes_only_under(&[]).unwrap().is_empty());
    }

    /// The sweep rule root removal depends on: a hash still on a file row under
    /// a different root must not come back as "safe to delete".
    #[test]
    fn hashes_still_referenced_excludes_hashes_with_no_remaining_row() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();
        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: "kept.jpg".into(),
                size: 1,
                mtime: 1,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        db.set_file_hash(ids[0], "stillhere".into()).unwrap();

        let found = db
            .hashes_still_referenced(&["stillhere".to_string(), "longgone".to_string()])
            .unwrap();

        assert!(found.contains("stillhere"));
        assert!(!found.contains("longgone"));
    }

    #[test]
    fn file_id_by_path_and_face_candidates_by_ids() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/mnt/p"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/mnt/p/2024")).unwrap();
        let stat = |name: &str| FileStat {
            folder_id,
            name: name.into(),
            size: 1,
            mtime: 1,
            kind: FileKind::SupportedImage,
        };
        let ids = db.upsert_files_stat(vec![stat("a.jpg"), stat("b.jpg")]).unwrap();

        assert_eq!(db.file_id_by_path("/mnt/p/2024/b.jpg").unwrap(), Some(ids[1]));
        assert_eq!(db.file_id_by_path("/mnt/p/2024/missing.jpg").unwrap(), None);

        let got = db.face_candidates_by_ids(&[ids[1], 9999, ids[0]]).unwrap();
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["b.jpg", "a.jpg"]);
        assert_eq!(got[0].folder_path, "/mnt/p/2024");
    }

    #[test]
    fn upsert_files_stat_insert_then_unchanged_update() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/mnt/p"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/mnt/p/2024")).unwrap();

        let stat = FileStat {
            folder_id,
            name: "a.jpg".into(),
            size: 1000,
            mtime: 1700000000000,
            kind: FileKind::SupportedImage,
        };
        let ids = db.upsert_files_stat(vec![stat.clone()]).unwrap();
        assert_eq!(ids.len(), 1);
        let file_id = ids[0];

        // Ingest the file so we have a hash to verify preservation.
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: file_id,
            hash: "cafebabe".into(),
            taken_at: Some(1699000000000),
            width: Some(4000),
            height: Some(3000),
            orientation: Some(1),
            lat: None,
            lon: None,
            thumb_state: ThumbState::Generated,
        })
        .unwrap();

        // Upsert again with same size+mtime → should be a no-op update, hash preserved.
        let ids2 = db.upsert_files_stat(vec![stat]).unwrap();
        assert_eq!(ids2[0], file_id);

        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files.len(), 1);
        // Hash must still be present (not wiped by the stat update).
        assert_eq!(files[0].hash.as_deref(), Some("cafebabe"));
        assert_eq!(files[0].width, Some(4000));

        // Upsert with changed mtime → content changed: hash/exif wiped, thumb reset,
        // so the ingest pass re-processes the file.
        let ids3 = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: "a.jpg".into(),
                size: 1000,
                mtime: 1700000001000,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        assert_eq!(ids3[0], file_id);

        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files[0].hash, None);
        assert_eq!(files[0].width, None);
        assert_eq!(files[0].thumb_state, ThumbState::None);
        assert_eq!(files[0].mtime, 1700000001000);
    }

    #[test]
    fn rename_file() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_a = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        let folder_b = db.upsert_folder(root_id, Path::new("/r/b")).unwrap();

        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id: folder_a,
                name: "old.jpg".into(),
                size: 500,
                mtime: 100,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        let fid = ids[0];

        db.rename_file(fid, folder_b, "new.jpg".into()).unwrap();

        let files_a = db.list_files(folder_a).unwrap();
        assert!(files_a.is_empty());

        let files_b = db.list_files(folder_b).unwrap();
        assert_eq!(files_b.len(), 1);
        assert_eq!(files_b[0].name, "new.jpg");
    }

    /// `delete_file` on a row that is already gone must be a no-op, not an
    /// error. The in-app trash-delete command and the watcher's folder reconcile
    /// can both race to delete the same row; this is the property that keeps
    /// that race harmless.
    #[test]
    fn delete_file_removes_row_and_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();
        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: "gone.jpg".into(),
                size: 10,
                mtime: 1,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        let file_id = ids[0];

        db.delete_file(file_id).unwrap();
        assert!(db.list_files(folder_id).unwrap().is_empty());

        // Deleting the same (now-missing) id again must still succeed.
        db.delete_file(file_id).unwrap();
    }

    #[test]
    fn apply_sidecar_meta() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        db.upsert_files_stat(vec![FileStat {
            folder_id,
            name: "photo.jpg".into(),
            size: 200,
            mtime: 99,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();

        db.apply_sidecar_meta(
            folder_id,
            vec![SidecarMeta {
                location: None,
                tags: Vec::new(),
                date_override: None, updated_at: None,
                hidden: false,
                name: "photo.jpg".into(),
                rating: 4,
                caption: Some("Lake at dusk".into()),
                has_edits: false, edit_digest: None,
            }],
        )
        .unwrap();

        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files[0].rating, 4);
        assert_eq!(files[0].caption.as_deref(), Some("Lake at dusk"));
        assert_eq!(files[0].thumb_state as i64, ThumbState::None as i64);
    }

    #[test]
    fn list_files_needing_ingest_returns_only_unhashed() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        // Insert two files.
        let ids = db
            .upsert_files_stat(vec![
                FileStat {
                    folder_id,
                    name: "a.jpg".into(),
                    size: 1,
                    mtime: 1,
                    kind: FileKind::SupportedImage,
                },
                FileStat {
                    folder_id,
                    name: "b.jpg".into(),
                    size: 2,
                    mtime: 2,
                    kind: FileKind::SupportedImage,
                },
            ])
            .unwrap();

        // Ingest only the first.
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[0],
            hash: "aabbcc".into(),
            taken_at: None,
            width: None,
            height: None,
            orientation: None,
            lat: None,
            lon: None,
            thumb_state: ThumbState::Generated,
        })
        .unwrap();

        let candidates = db.list_files_needing_ingest(root_id).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].name, "b.jpg");
        assert_eq!(candidates[0].folder_path, "/r/pics");
    }

    #[test]
    fn get_file_path_returns_absolute_path() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/mnt/photos"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/mnt/photos/2024")).unwrap();

        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: "dsc0001.jpg".into(),
                size: 512,
                mtime: 100,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();

        let file_id = ids[0];
        let path = db.get_file_path(file_id).unwrap();
        assert_eq!(path, Some(PathBuf::from("/mnt/photos/2024/dsc0001.jpg")));

        // Non-existent id returns None.
        let missing = db.get_file_path(99999).unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn find_file_by_hash() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: "img.jpg".into(),
                size: 1,
                mtime: 1,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();

        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[0],
            hash: "deadbeef01".into(),
            taken_at: None,
            width: None,
            height: None,
            orientation: None,
            lat: None,
            lon: None,
            thumb_state: ThumbState::None,
        })
        .unwrap();

        let found = db.find_file_by_hash("deadbeef01".into()).unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "img.jpg");

        let not_found = db.find_file_by_hash("000000".into()).unwrap();
        assert!(not_found.is_none());
    }

    #[test]
    fn files_by_hashes_resolves_in_bulk() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        // dupe.jpg and copy.jpg share a hash, as two roots holding the same
        // photo would.
        let names = ["a.jpg", "dupe.jpg", "copy.jpg", "unhashed.jpg"];
        let ids = db
            .upsert_files_stat(
                names
                    .iter()
                    .map(|name| FileStat {
                        folder_id,
                        name: (*name).into(),
                        size: 1,
                        mtime: 1,
                        kind: FileKind::SupportedImage,
                    })
                    .collect(),
            )
            .unwrap();

        for (id, hash) in [(ids[0], "aaaa"), (ids[1], "bbbb"), (ids[2], "bbbb")] {
            db.update_file_ingest(FileIngest {
                duration_ms: None,
                keywords: Vec::new(),
                id,
                hash: hash.into(),
                taken_at: None,
                width: None,
                height: None,
                orientation: None,
                lat: None,
                lon: None,
                thumb_state: ThumbState::None,
            })
            .unwrap();
        }

        let found = db
            .files_by_hashes(&["aaaa".to_string(), "bbbb".to_string(), "cccc".to_string()])
            .unwrap();

        assert_eq!(found.len(), 2, "a hash with no file is absent, not an empty row");
        assert_eq!(found["aaaa"].name, "a.jpg");
        // Lowest id wins for a shared hash, matching find_file_by_hash.
        assert_eq!(found["bbbb"].name, "dupe.jpg");
        assert!(!found.contains_key("cccc"));
    }

    #[test]
    fn update_file_quick_sets_exif_fields_leaves_hash_null() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: "photo.jpg".into(),
                size: 5000,
                mtime: 100,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        let file_id = ids[0];

        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: file_id,
            taken_at: Some(1_700_000_000_000),
            width: Some(4032),
            height: Some(3024),
            orientation: Some(6),
            lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        })
        .unwrap();

        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        // EXIF fields set.
        assert_eq!(f.taken_at, Some(1_700_000_000_000));
        assert_eq!(f.width, Some(4032));
        assert_eq!(f.height, Some(3024));
        assert_eq!(f.orientation, Some(6));
        assert_eq!(f.thumb_state, ThumbState::EmbeddedShown);
        // Hash must still be NULL — quick pass must not set it.
        assert_eq!(f.hash, None);
    }

    #[test]
    fn list_files_needing_quick_excludes_already_processed() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        // Insert three files.
        let ids = db
            .upsert_files_stat(vec![
                FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
                FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
                FileStat { folder_id, name: "c.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
            ])
            .unwrap();

        // Quick-pass one file (EmbeddedShown).
        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[0],
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        })
        .unwrap();

        // Quality-pass another file (sets hash → no longer hash IS NULL).
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[1],
            hash: "cafecafe01234567890123456789012345678901".into(),
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        })
        .unwrap();

        // Only "c.jpg" should appear (thumb_state=0 AND hash IS NULL).
        let candidates = db.list_files_needing_quick(root_id).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].name, "c.jpg");
    }

    #[test]
    fn list_files_needing_quick_excludes_unsupported_kind() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        db.upsert_files_stat(vec![
            FileStat { folder_id, name: "photo.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "raw.cr2".into(), size: 2, mtime: 2, kind: FileKind::Unsupported },
        ])
        .unwrap();

        let candidates = db.list_files_needing_quick(root_id).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].name, "photo.jpg");
    }

    // ── New tests: read pool + batch quick + concurrency ─────────────────────

    /// Write via writer thread, read back via read-pool connection.
    /// Verifies WAL visibility: committed writes are visible to read conns.
    #[test]
    fn read_pool_sees_committed_writes() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/rp"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/rp/pics")).unwrap();

        db.upsert_files_stat(vec![FileStat {
            folder_id,
            name: "pool_test.jpg".into(),
            size: 999,
            mtime: 42,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();

        // list_files uses the read pool — must see the write above.
        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "pool_test.jpg");

        // list_roots via read pool.
        let roots = db.list_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, "/rp");
    }

    /// update_file_quick_batch: all items in one transaction.
    #[test]
    fn update_file_quick_batch_applies_all() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/b"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/b/pics")).unwrap();

        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "x.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "y.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "z.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
        ]).unwrap();

        let batch: Vec<FileQuick> = ids.iter().enumerate().map(|(i, &id)| FileQuick {
            keywords: Vec::new(),
            id,
            taken_at: Some(1_700_000_000_000 + i as i64),
            width: Some(100 + i as i64),
            height: Some(200 + i as i64),
            orientation: Some(1),
            lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        }).collect();

        db.update_file_quick_batch(batch).unwrap();

        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files.len(), 3);
        for f in &files {
            assert_eq!(f.thumb_state, ThumbState::EmbeddedShown);
            assert_eq!(f.hash, None); // hash must remain NULL
        }
    }

    /// Smoke test: reads via the read pool do NOT block on a slow writer queue.
    ///
    /// We queue a large batch write (which takes time in the writer thread),
    /// then immediately perform a read.  The read must complete well under 1 s
    /// because it bypasses the writer queue entirely.
    #[test]
    fn read_pool_does_not_wait_for_writer_queue() {
        use std::time::Instant;

        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/concur"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/concur/pics")).unwrap();

        // Populate some rows so list_files has something to return.
        let stats: Vec<FileStat> = (0..50).map(|i| FileStat {
            folder_id,
            name: format!("img{i:04}.jpg"),
            size: i * 1000,
            mtime: i,
            kind: FileKind::SupportedImage,
        }).collect();
        db.upsert_files_stat(stats).unwrap();

        // Kick off a large batch write in a background thread — this will occupy
        // the writer thread for a noticeable duration.
        let db2 = db.clone();
        let folder_id2 = folder_id;
        std::thread::spawn(move || {
            // Generate 500 quick updates to keep the writer busy.
            let files = db2.list_files(folder_id2).unwrap();
            let batch: Vec<FileQuick> = files.iter().flat_map(|f| {
                // 10 repetitions of the same update to make more channel messages.
                (0..10).map(move |_| FileQuick {
                    keywords: Vec::new(),
                    id: f.id,
                    taken_at: Some(1_700_000_000_000),
                    width: Some(1920),
                    height: Some(1080),
                    orientation: Some(1),
                    lat: None, lon: None,
                    thumb_state: ThumbState::EmbeddedShown,
                })
            }).collect();
            // Send as separate channel messages to keep writer busy.
            for chunk in batch.chunks(10) {
                let _ = db2.update_file_quick_batch(chunk.to_vec());
            }
        });

        // Give the background thread a moment to start sending channel messages.
        std::thread::sleep(std::time::Duration::from_millis(5));

        // Now perform a read — it must NOT wait for the writer queue.
        let t0 = Instant::now();
        let files = db.list_files(folder_id).unwrap();
        let elapsed = t0.elapsed();

        assert!(!files.is_empty(), "read_pool should return rows");
        // A read that bypasses the writer must complete in well under 1 second.
        // (Writer processing 50 updates ×10 in 10-chunk batches takes many ms.)
        assert!(
            elapsed.as_millis() < 500,
            "list_files took {}ms — should be < 500ms (read bypassing writer queue)",
            elapsed.as_millis()
        );
    }

    // ── Tests: list_files_needing_quality + get_ingest_candidates ────

    /// list_files_needing_quality: only kind=0 AND thumb_state=0 rows are returned.
    /// EmbeddedShown (1) and Generated (2) rows must be excluded;
    /// Unsupported (kind=1) rows must be excluded even when thumb_state=0.
    #[test]
    fn list_files_needing_quality_filter() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        // Insert four files covering every case.
        let ids = db
            .upsert_files_stat(vec![
                // a: kind=0, will be left at thumb_state=0 → should appear
                FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
                // b: kind=0, quick pass → EmbeddedShown → must NOT appear
                FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
                // c: kind=0, quality pass → Generated → must NOT appear
                FileStat { folder_id, name: "c.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
                // d: kind=1 (unsupported), thumb_state stays 0 → must NOT appear
                FileStat { folder_id, name: "d.heic".into(), size: 4, mtime: 4, kind: FileKind::Unsupported },
            ])
            .unwrap();

        // Set b to EmbeddedShown.
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1],
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        }).unwrap();

        // Set c to Generated (via ingest).
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[2],
            hash: "cafecafe01234567890123456789012345678901".into(),
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        let candidates = db.list_files_needing_quality(root_id).unwrap();
        assert_eq!(candidates.len(), 1, "only 'a.jpg' should need quality");
        assert_eq!(candidates[0].name, "a.jpg");
    }

    /// list_files_needing_quality: a file whose stat-change reset thumb_state back
    /// to None (0) reappears in the quality queue.
    #[test]
    fn list_files_needing_quality_includes_stat_change_resets() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        // Insert a file and fully ingest it.
        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id, name: "photo.jpg".into(), size: 1000, mtime: 100,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[0],
            hash: "deadbeef01234567890123456789012345678901".into(),
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        // Not in the quality queue after full ingest.
        let before = db.list_files_needing_quality(root_id).unwrap();
        assert!(before.is_empty(), "fully ingested file should not need quality");

        // Simulate a stat-change (file modified on disk) → thumb_state reset to 0.
        db.upsert_files_stat(vec![FileStat {
            folder_id, name: "photo.jpg".into(), size: 1001, mtime: 200, // changed mtime+size
            kind: FileKind::SupportedImage,
        }]).unwrap();

        // Now it should reappear.
        let after = db.list_files_needing_quality(root_id).unwrap();
        assert_eq!(after.len(), 1, "stat-changed file should reappear in quality queue");
        assert_eq!(after[0].name, "photo.jpg");
    }

    /// get_ingest_candidates: only rows where thumb_state != 2 are returned.
    #[test]
    fn get_ingest_candidates_excludes_generated() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        let ids = db
            .upsert_files_stat(vec![
                // x: thumb_state=0 → should appear
                FileStat { folder_id, name: "x.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
                // y: EmbeddedShown (1) → should appear
                FileStat { folder_id, name: "y.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
                // z: Generated (2) → must NOT appear
                FileStat { folder_id, name: "z.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
            ])
            .unwrap();

        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1],
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        }).unwrap();
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[2],
            hash: "aaaa000000000000000000000000000000000001".into(),
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        let candidates = db.get_ingest_candidates(&ids).unwrap();
        // x and y should appear; z (Generated) must not.
        assert_eq!(candidates.len(), 2);
        let names: std::collections::HashSet<_> = candidates.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains("x.jpg"));
        assert!(names.contains("y.jpg"));
        assert!(!names.contains("z.jpg"));
    }

    /// get_ingest_candidates with an empty id list returns an empty vec.
    #[test]
    fn get_ingest_candidates_empty_input() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let candidates = db.get_ingest_candidates(&[]).unwrap();
        assert!(candidates.is_empty());
    }

    // ── Quick-pass idempotence, thumb info and folder counts ────────────────

    /// Quick pass idempotence — files with NoEmbedded (state=3) must NOT appear
    /// in list_files_needing_quick (so a second rescan skips them).
    #[test]
    fn list_files_needing_quick_excludes_no_embedded() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Mark "a.jpg" as NoEmbedded (quick pass ran, no embedded thumb).
        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[0],
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::NoEmbedded,
        }).unwrap();

        // Only "b.jpg" (state=0, hash IS NULL) should need quick pass.
        let candidates = db.list_files_needing_quick(root_id).unwrap();
        assert_eq!(candidates.len(), 1, "NoEmbedded file must not re-appear in quick candidates");
        assert_eq!(candidates[0].name, "b.jpg");
    }

    /// NoEmbedded files SHOULD appear in list_files_needing_quality and
    /// get_ingest_candidates (they still need a quality thumbnail).
    #[test]
    fn no_embedded_files_still_need_quality() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "stock.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
        ]).unwrap();

        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[0],
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::NoEmbedded,
        }).unwrap();

        // list_files_needing_quality must include NoEmbedded (state IN (0,3)).
        let quality = db.list_files_needing_quality(root_id).unwrap();
        assert_eq!(quality.len(), 1, "NoEmbedded file must appear in quality queue");
        assert_eq!(quality[0].name, "stock.jpg");

        // get_ingest_candidates must include NoEmbedded (state != 2).
        let candidates = db.get_ingest_candidates(&ids).unwrap();
        assert_eq!(candidates.len(), 1, "NoEmbedded file must appear in ingest candidates");
        assert_eq!(candidates[0].name, "stock.jpg");
    }

    /// `get_file_thumb_info` returns hash+state for a file with a hash.
    #[test]
    fn get_file_thumb_info_returns_hash_and_state() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        let ids = db.upsert_files_stat(vec![FileStat {
            folder_id, name: "img.jpg".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        let file_id = ids[0];

        // Before ingest: hash is NULL.
        let info_before = db.get_file_thumb_info(file_id).unwrap();
        assert!(info_before.is_some(), "row exists");
        let (hash_before, state_before) = info_before.unwrap();
        assert!(hash_before.is_none());
        assert_eq!(state_before, ThumbState::None);

        // After ingest: hash is set, state is Generated.
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: file_id,
            hash: "aabbccddeeff00112233445566778899aabbccdd".into(),
            taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        let info_after = db.get_file_thumb_info(file_id).unwrap();
        assert!(info_after.is_some());
        let (hash_after, state_after) = info_after.unwrap();
        assert_eq!(hash_after.as_deref(), Some("aabbccddeeff00112233445566778899aabbccdd"));
        assert_eq!(state_after, ThumbState::Generated);

        // Non-existent id returns None.
        let missing = db.get_file_thumb_info(99999).unwrap();
        assert!(missing.is_none());
    }

    /// list_folders includes file_count for each folder.
    #[test]
    fn list_folders_includes_file_count() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_a = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        let folder_b = db.upsert_folder(root_id, Path::new("/r/b")).unwrap();

        // 2 files in folder_a, 3 files in folder_b.
        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_a, name: "x.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_a, name: "y.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_b, name: "p.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_b, name: "q.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_b, name: "r.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
        ]).unwrap();

        let folders = db.list_folders().unwrap();
        let a = folders.iter().find(|f| f.id == folder_a).unwrap();
        let b = folders.iter().find(|f| f.id == folder_b).unwrap();
        assert_eq!(a.file_count, 2, "folder_a should have 2 files");
        assert_eq!(b.file_count, 3, "folder_b should have 3 files");
    }

    /// list_files_needing_quick_in_folder: scoped to a single folder.
    #[test]
    fn list_files_needing_quick_in_folder_scope() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_a = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        let folder_b = db.upsert_folder(root_id, Path::new("/r/b")).unwrap();

        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_a, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_b, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Only folder_a's file should appear.
        let candidates = db.list_files_needing_quick_in_folder(folder_a).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].name, "a.jpg");

        // folder_b's file should appear when querying folder_b.
        let candidates_b = db.list_files_needing_quick_in_folder(folder_b).unwrap();
        assert_eq!(candidates_b.len(), 1);
        assert_eq!(candidates_b[0].name, "b.jpg");
    }

    // ── subtree_previews tests ────────────────────────────────────────────────

    /// subtree_previews: includes files from nested subfolders but NOT from
    /// sibling folders that share the same prefix string.
    ///
    /// "/r/a" must not pull in files from "/r/ab" — this is exactly the
    /// correctness property the range trick (`>= prefix||'/'` AND `< prefix||'0'`)
    /// is designed to enforce against SQLite's case-insensitive LIKE.
    #[test]
    fn subtree_previews_excludes_prefix_siblings() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        // The folder we will query.
        let folder_a     = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        // A nested subfolder — must be included.
        let folder_a_sub = db.upsert_folder(root_id, Path::new("/r/a/sub")).unwrap();
        // A sibling whose path starts with the same bytes as "/r/a" — must NOT be included.
        let folder_ab    = db.upsert_folder(root_id, Path::new("/r/ab")).unwrap();

        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_a,     name: "root.jpg".into(),  size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_a_sub, name: "nested.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_ab,    name: "sibling.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
        ]).unwrap();

        let result = db.subtree_previews(&["/r/a".to_string()], 100).unwrap();

        let files = result.get("/r/a").expect("key /r/a must be present");
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();

        assert!(names.contains(&"root.jpg"),   "direct child must appear");
        assert!(names.contains(&"nested.jpg"), "nested subfolder child must appear");
        assert!(!names.contains(&"sibling.jpg"), "/r/ab sibling must NOT appear");
    }

    /// A drive-root prefix (`C:/`) and a plain `/` prefix cover their whole
    /// subtree, and a drive prefix does not leak into another drive.
    #[test]
    fn subtree_previews_work_for_drive_and_slash_roots() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("C:/"), None).unwrap();
        let top = db.upsert_folder(root_id, Path::new("C:/")).unwrap();
        let sub = db.upsert_folder(root_id, Path::new("C:/pics")).unwrap();
        let other = db.upsert_folder(root_id, Path::new("D:/pics")).unwrap();
        db.upsert_files_stat(vec![
            FileStat { folder_id: top, name: "t.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: sub, name: "s.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id: other, name: "o.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
        ]).unwrap();
        let result = db.subtree_previews(&["C:/".to_string(), "/".to_string()], 100).unwrap();
        let mut c: Vec<&str> = result["C:/"].iter().map(|f| f.name.as_str()).collect();
        c.sort();
        assert_eq!(c, ["s.jpg", "t.jpg"]);
        assert!(result["/"].is_empty(), "no folder here lives under a Unix root");
    }

    /// subtree_previews: `limit` is respected — result has at most `limit` files
    /// per prefix even when the subtree contains more.
    #[test]
    fn subtree_previews_respects_limit() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id   = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/big")).unwrap();

        // Insert 10 files.
        let stats: Vec<FileStat> = (0..10).map(|i| FileStat {
            folder_id,
            name: format!("img{i:02}.jpg"),
            size: i,
            mtime: i,
            kind: FileKind::SupportedImage,
        }).collect();
        db.upsert_files_stat(stats).unwrap();

        // Request at most 4.
        let result = db.subtree_previews(&["/r/big".to_string()], 4).unwrap();
        let files = result.get("/r/big").expect("key must be present");
        assert_eq!(files.len(), 4, "limit=4 must be obeyed");
    }

    // ── list_library_sections tests ───────────────────────────────────────────

    /// list_library_sections excludes empty folders and is ordered by path.
    #[test]
    fn list_library_sections_excludes_empty_folders_and_orders_by_path() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_b = db.upsert_folder(root_id, Path::new("/r/b")).unwrap();
        let folder_a = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        let folder_c = db.upsert_folder(root_id, Path::new("/r/c")).unwrap(); // will stay empty

        // 3 files in /r/b, 1 file in /r/a, 0 files in /r/c.
        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_b, name: "x.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_b, name: "y.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_b, name: "z.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_a, name: "p.jpg".into(), size: 4, mtime: 4, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Suppress unused-var warning; folder_c is only needed to exist in DB.
        let _ = folder_c;

        let sections = db.list_library_sections().unwrap();

        // Empty folder /r/c must not appear.
        assert_eq!(sections.len(), 2, "only non-empty folders should appear");

        // Must be ordered by path: /r/a < /r/b.
        assert_eq!(sections[0].path, "/r/a");
        assert_eq!(sections[0].count, 1);
        assert_eq!(sections[1].path, "/r/b");
        assert_eq!(sections[1].count, 3);

        // folder_ids must match.
        assert_eq!(sections[0].folder_id, folder_a);
        assert_eq!(sections[1].folder_id, folder_b);
    }

    // ── Section date/recent/display_name ─────────────────────────

    /// `date` falls back through override -> min(taken_at) -> None, and
    /// `recent` is always max(mtime) regardless of which date source won.
    #[test]
    fn section_date_falls_back_override_then_taken_at_then_none() {
        use crate::types::FileQuick;

        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();

        // Folder with no taken_at on any file: undated, though recent still has mtime.
        let folder_mtime_only = db.upsert_folder(root_id, Path::new("/r/mtime-only")).unwrap();
        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_mtime_only, name: "a.jpg".into(), size: 1, mtime: 5000, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_mtime_only, name: "b.jpg".into(), size: 1, mtime: 9000, kind: FileKind::SupportedImage },
        ]).unwrap();
        let sections = db.list_library_sections().unwrap();
        let s = sections.iter().find(|s| s.folder_id == folder_mtime_only).unwrap();
        assert_eq!(s.date, None);
        assert_eq!(s.recent, Some(9000));

        // Folder with one dated file: date should be min(taken_at), ignoring
        // the undated file.
        let folder_taken_at = db.upsert_folder(root_id, Path::new("/r/taken-at")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id: folder_taken_at, name: "c.jpg".into(), size: 1, mtime: 1000, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_taken_at, name: "d.jpg".into(), size: 1, mtime: 7000, kind: FileKind::SupportedImage },
        ]).unwrap();
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1], taken_at: Some(2_000_000), width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::NoEmbedded,
        }).unwrap();
        let sections = db.list_library_sections().unwrap();
        let s = sections.iter().find(|s| s.folder_id == folder_taken_at).unwrap();
        assert_eq!(s.date, Some(2_000_000), "the photo date is the folder date");
        assert_eq!(s.recent, Some(7000), "recent is always max(mtime)");

        // A date_override beats both.
        db.set_folder_meta(folder_taken_at, None, Some(42), None, false).unwrap();
        let sections = db.list_library_sections().unwrap();
        let s = sections.iter().find(|s| s.folder_id == folder_taken_at).unwrap();
        assert_eq!(s.date, Some(42), "date_override must win over taken_at");
    }

    /// `display_name` round-trips through `set_folder_meta`, and
    /// `get_library_section` is the single-folder equivalent of the row
    /// `list_library_sections` would return.
    #[test]
    fn set_folder_meta_round_trips_display_name() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();
        db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1000, kind: FileKind::SupportedImage },
        ]).unwrap();

        db.set_folder_meta(folder_id, Some("Trip to the lake".to_owned()), Some(1_253_232_000_000), None, false).unwrap();

        let section = db.get_library_section(folder_id).unwrap().unwrap();
        assert_eq!(section.display_name.as_deref(), Some("Trip to the lake"));
        assert_eq!(section.date, Some(1_253_232_000_000));

        // Clearing both fields (a removed sidecar override) clears the cache.
        db.set_folder_meta(folder_id, None, None, None, false).unwrap();
        let section = db.get_library_section(folder_id).unwrap().unwrap();
        assert_eq!(section.display_name, None);
        assert_eq!(section.date, None, "an undated folder has no date once the override clears");
    }

    // ── list_files_ordered tests ──────────────────────────────────────────────

    /// list_files_ordered puts NULL taken_at last, earlier taken_at first,
    /// and breaks ties by name — independent of thumb_state.
    #[test]
    fn list_files_ordered_taken_at_then_name_null_last() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/pics")).unwrap();

        // Insert 4 files with varying taken_at and thumb_state.
        let ids = db.upsert_files_stat(vec![
            // b: no taken_at → should sort last
            FileStat { folder_id, name: "b_null.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            // a: taken_at = 300 (latest timestamped)
            FileStat { folder_id, name: "a_late.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
            // c: taken_at = 100 (earliest)
            FileStat { folder_id, name: "c_early.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
            // d: taken_at = 100 (same as c — should sort after c by name)
            FileStat { folder_id, name: "d_early2.jpg".into(), size: 4, mtime: 4, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Set taken_at for a, c, d via quick pass.
        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1], taken_at: Some(300), width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        }).unwrap();
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[2], taken_at: Some(100), width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::NoEmbedded,
        }).unwrap();
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[3], taken_at: Some(100), width: None, height: None, orientation: None, lat: None, lon: None,
            // Different thumb_state — must NOT affect position.
            thumb_state: ThumbState::Generated,
        }).unwrap();

        let files = db.list_files_ordered(folder_id).unwrap();
        assert_eq!(files.len(), 4);

        // Expected order: c_early (100), d_early2 (100, name > c), a_late (300), b_null (NULL).
        assert_eq!(files[0].name, "c_early.jpg",  "earliest taken_at first");
        assert_eq!(files[1].name, "d_early2.jpg", "same taken_at: name tie-break");
        assert_eq!(files[2].name, "a_late.jpg",   "later taken_at");
        assert_eq!(files[3].name, "b_null.jpg",   "NULL taken_at last");
    }

    /// list_files_ordered is stable — re-querying after a thumb_state change
    /// must return the same order.
    #[test]
    fn list_files_ordered_stable_across_thumb_state_change() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/stable")).unwrap();

        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "first.jpg".into(),  size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "second.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[0], taken_at: Some(1000), width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::None,
        }).unwrap();
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1], taken_at: Some(2000), width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::None,
        }).unwrap();

        let before = db.list_files_ordered(folder_id).unwrap();
        assert_eq!(before[0].name, "first.jpg");
        assert_eq!(before[1].name, "second.jpg");

        // Advance "second.jpg" to Generated — must not change order.
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[1],
            hash: "aaaa000000000000000000000000000000000002".into(),
            taken_at: Some(2000),
            width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        let after = db.list_files_ordered(folder_id).unwrap();
        assert_eq!(after[0].name, "first.jpg",  "order must not change after thumb_state update");
        assert_eq!(after[1].name, "second.jpg");
    }

    // ── FTS5 / search_files tests ───────────────────

    /// FTS5 smoke: the schema creates the virtual table without erroring.
    /// This also verifies FTS5 is compiled into the bundled rusqlite.
    #[test]
    fn fts5_schema_creates_successfully() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        // If FTS5 is unavailable, open_test_db would already have panicked.
        // Double-check by querying the table.
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![FileStat {
            folder_id, name: "x.jpg".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        // Apply a caption — this exercises the INSERT trigger.
        db.apply_sidecar_meta(folder_id, vec![SidecarMeta {
            location: None,
            tags: Vec::new(),
            date_override: None, updated_at: None,
            hidden: false,
            name: "x.jpg".into(), rating: 0, caption: Some("hello fts".into()), has_edits: false, edit_digest: None,
        }]).unwrap();
        let results = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("hello".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, ids[0]);
    }

    /// `files.place` follows the effective coordinates (ingest, then a sidecar
    /// location, then its removal), and `list_places` / `list_files_in_place`
    /// group by it.
    #[test]
    fn places_group_by_nearest_city_and_follow_location_changes() {
        // The table is compiled in from data/cities1000.txt by build.rs; a
        // checkout that has not run scripts/fetch-geonames.sh has an empty
        // one, and that is a missing download, not a bug in grouping.
        if crate::geonames::nearest(-33.9, 151.2).is_none() {
            eprintln!("skipping: no GeoNames table in this build (run scripts/fetch-geonames.sh)");
            return;
        }
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(
            ["a.jpg", "b.jpg", "c.jpg"]
                .iter()
                .enumerate()
                .map(|(i, n)| FileStat { folder_id, name: (*n).into(), size: i as i64 + 1, mtime: 1, kind: FileKind::SupportedImage })
                .collect(),
        ).unwrap();
        let ingest = |id: i64, hash: &str, gps: Option<(f64, f64)>| FileIngest {
            duration_ms: None,
            id, hash: hash.into(), taken_at: None, width: None, height: None, orientation: None,
            lat: gps.map(|g| g.0), lon: gps.map(|g| g.1), keywords: Vec::new(), thumb_state: ThumbState::Generated,
        };
        // a: Sydney; b: open Pacific, no city in range; c: no coordinates.
        db.update_file_ingest(ingest(ids[0], "aaaa", Some((-33.9, 151.2)))).unwrap();
        db.update_file_ingest(ingest(ids[1], "bbbb", Some((-40.0, -140.0)))).unwrap();
        db.update_file_ingest(ingest(ids[2], "cccc", None)).unwrap();
        let city = crate::geonames::nearest(-33.9, 151.2)
            .map(|p| format!("{}, {}", p.name, p.admin1.unwrap_or_default()))
            .unwrap_or_else(|| UNKNOWN_PLACE.to_string());

        let places = db.list_places().unwrap();
        assert!(places.iter().all(|p| p.count >= 1) && places.iter().map(|p| p.count).sum::<i64>() == 2);
        let in_unknown = db.list_files_in_place(UNKNOWN_PLACE.into()).unwrap();
        assert!(in_unknown.iter().any(|f| f.id == ids[1]), "out-of-range photo groups as Unknown place");
        assert!(db.list_files_in_place("Nowhere".into()).unwrap().is_empty());

        // Placing b in Sydney regroups it; removing the location restores it.
        let meta = |loc: Option<(f64, f64, String)>| SidecarMeta {
            name: "b.jpg".into(), rating: 0, caption: None, has_edits: false, edit_digest: None, hidden: false,
            date_override: None, updated_at: None, tags: Vec::new(), location: loc,
        };
        db.apply_sidecar_meta(folder_id, vec![meta(Some((-33.9, 151.2, "user".into())))]).unwrap();
        let in_city = db.list_files_in_place(city.clone()).unwrap();
        assert!(in_city.iter().any(|f| f.id == ids[0]) && in_city.iter().any(|f| f.id == ids[1]));
        db.apply_sidecar_meta(folder_id, vec![meta(None)]).unwrap();
        let in_unknown = db.list_files_in_place(UNKNOWN_PLACE.into()).unwrap();
        assert!(in_unknown.iter().any(|f| f.id == ids[1]));
        assert!(db.list_files_in_place(city).unwrap().iter().all(|f| f.id != ids[1]));
    }

    /// A sidecar location wins over EXIF in the row, the filter and the lookup;
    /// removing it reveals the EXIF value again.
    #[test]
    fn sidecar_location_wins_over_exif_and_reveals_it_when_removed() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        let ingest = |id: i64, hash: &str, gps: Option<(f64, f64)>| FileIngest {
            duration_ms: None,
            id, hash: hash.into(), taken_at: None, width: None, height: None, orientation: None,
            lat: gps.map(|g| g.0), lon: gps.map(|g| g.1), keywords: Vec::new(), thumb_state: ThumbState::Generated,
        };
        db.update_file_ingest(ingest(ids[0], "aaaa", Some((-33.9, 151.2)))).unwrap();
        db.update_file_ingest(ingest(ids[1], "bbbb", None)).unwrap();
        // a: user moves the camera's pin; b: user places one where EXIF had none.
        let meta = |name: &str, loc: Option<(f64, f64, String)>| SidecarMeta {
            name: name.into(), rating: 0, caption: None, hidden: false, date_override: None, updated_at: None,
            tags: Vec::new(), location: loc, has_edits: false, edit_digest: None,
        };
        db.apply_sidecar_meta(folder_id, vec![
            meta("a.jpg", Some((-37.8, 144.9, "user".into()))),
            meta("b.jpg", Some((51.5, -0.1, "picasa".into()))),
        ]).unwrap();
        let rows = db.list_files_ordered(folder_id).unwrap();
        let a = rows.iter().find(|f| f.id == ids[0]).unwrap();
        assert_eq!((a.lat, a.lon, a.location_source.as_deref()), (Some(-37.8), Some(144.9), Some("user")));
        let b = rows.iter().find(|f| f.id == ids[1]).unwrap();
        assert_eq!((b.lat, b.location_source.as_deref()), (Some(51.5), Some("picasa")));
        assert_eq!(db.get_file_location(ids[0]).unwrap(), Some((-37.8, 144.9, "user".to_string())));
        let located = db.search_files(SearchFilter {
            place: None,
            text: None, min_rating: None, date_from: None, date_to: None, has_location: Some(true),
            updated_since: None, tag: None, folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(located.len(), 2, "b counts as located through the sidecar");

        // Remove both sidecar locations: a falls back to EXIF, b has none.
        db.apply_sidecar_meta(folder_id, vec![meta("a.jpg", None), meta("b.jpg", None)]).unwrap();
        let rows = db.list_files_ordered(folder_id).unwrap();
        let a = rows.iter().find(|f| f.id == ids[0]).unwrap();
        assert_eq!((a.lat, a.location_source.as_deref()), (Some(-33.9), Some("exif")));
        let b = rows.iter().find(|f| f.id == ids[1]).unwrap();
        assert_eq!((b.lat, b.location_source.as_deref()), (None, None));
    }

    /// Sidecar tags and file keywords ride their own paths, show on the row
    /// separately, search by token and by exact tag, and are counted by
    /// list_tags.
    #[test]
    fn tags_from_sidecar_and_file_are_indexed_and_searchable() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            id: ids[0], hash: "aaaa".into(), taken_at: None, width: None, height: None, orientation: None,
            lat: None, lon: None, keywords: vec!["kwtokentag".into(), "second tag".into()], thumb_state: ThumbState::Generated,
        }).unwrap();
        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, name: "a.jpg".into(), rating: 0, caption: None, hidden: false, date_override: None, updated_at: None, tags: vec!["beach".into()], has_edits: false, edit_digest: None },
            SidecarMeta { location: None, name: "b.jpg".into(), rating: 0, caption: None, hidden: false, date_override: None, updated_at: None, tags: vec!["Beach".into(), "family".into()], has_edits: false, edit_digest: None },
        ]).unwrap();

        let rows = db.list_files_ordered(folder_id).unwrap();
        let a = rows.iter().find(|f| f.id == ids[0]).unwrap();
        assert_eq!(a.tags, vec!["beach"]);
        assert_eq!(a.file_tags, vec!["kwtokentag", "second tag"]);
        let b = rows.iter().find(|f| f.id == ids[1]).unwrap();
        assert_eq!(b.tags, vec!["Beach", "family"]);
        assert!(b.file_tags.is_empty());

        let search = |text: Option<&str>, tag: Option<&str>| db.search_files(SearchFilter {
            place: None,
            text: text.map(Into::into), min_rating: None, date_from: None, date_to: None, has_location: None,
            updated_since: None, tag: tag.map(Into::into), folder_prefix: None, limit: None,
        }).unwrap().iter().map(|f| f.id).collect::<Vec<_>>();
        assert_eq!(search(Some("kwtoken"), None), vec![ids[0]], "token search reaches file keywords");
        assert_eq!(search(None, Some("BEACH")).len(), 2, "exact tag, case-insensitive");
        assert_eq!(search(None, Some("family")), vec![ids[1]]);

        let counts = db.list_tags().unwrap();
        assert_eq!(counts[0].count, 2, "beach is on both files: {counts:?}");
        assert_eq!(counts.len(), 4);

        // Re-ingest with no keywords clears the file-sourced tags only.
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            id: ids[0], hash: "aaaa".into(), taken_at: None, width: None, height: None, orientation: None,
            lat: None, lon: None, keywords: Vec::new(), thumb_state: ThumbState::Generated,
        }).unwrap();
        let a = db.list_files_ordered(folder_id).unwrap().into_iter().find(|f| f.id == ids[0]).unwrap();
        assert!(a.file_tags.is_empty());
        assert_eq!(a.tags, vec!["beach"]);
        // Deleting the row drops its tags (FK cascade).
        db.delete_file(ids[1]).unwrap();
        assert_eq!(db.list_tags().unwrap().iter().map(|t| t.tag.as_str()).collect::<Vec<_>>(), vec!["beach"]);
    }

    /// A moved row keeps its id and lands in the other folder's listing; the
    /// source folder's listing and count drop it.
    #[test]
    fn set_file_folder_repoints_the_row() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let src = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        let dst = db.upsert_folder(root_id, Path::new("/r/b")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id: src, name: "x.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: src, name: "y.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        db.set_file_folder(ids[1], dst).unwrap();
        assert_eq!(db.list_files(src).unwrap().iter().map(|f| f.id).collect::<Vec<_>>(), vec![ids[0]]);
        assert_eq!(db.list_files(dst).unwrap().iter().map(|f| f.id).collect::<Vec<_>>(), vec![ids[1]]);
        assert_eq!(db.get_file_path(ids[1]).unwrap().unwrap(), PathBuf::from("/r/b/y.jpg"));
    }

    /// A sidecar date override is what every listing calls taken_at and what the
    /// folder date is built from; updated_since picks out recently touched
    /// files; the folder description is cached.
    #[test]
    fn date_override_updated_since_and_description() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        let ingest = |id: i64, hash: &str, taken_at: i64| FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id, hash: hash.into(), taken_at: Some(taken_at), width: None, height: None, orientation: None,
            lat: None, lon: None, thumb_state: ThumbState::Generated,
        };
        db.update_file_ingest(ingest(ids[0], "aaaa", 1_000_000)).unwrap();
        db.update_file_ingest(ingest(ids[1], "bbbb", 2_000_000)).unwrap();
        // b's EXIF says later, but the user says it was taken first.
        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, tags: Vec::new(), name: "b.jpg".into(), rating: 0, caption: None, hidden: false, date_override: Some(500_000), updated_at: Some(7_000), has_edits: false, edit_digest: None },
        ]).unwrap();

        let rows = db.list_files_ordered(folder_id).unwrap();
        assert_eq!(rows.iter().map(|f| f.id).collect::<Vec<_>>(), vec![ids[1], ids[0]], "override orders b first");
        let b = rows.iter().find(|f| f.id == ids[1]).unwrap();
        assert_eq!((b.taken_at, b.date_override), (Some(500_000), Some(500_000)));
        assert_eq!(rows.iter().find(|f| f.id == ids[0]).unwrap().date_override, None);
        assert_eq!(db.list_library_sections().unwrap()[0].date, Some(500_000), "folder date follows the override");

        let recent = db.search_files(SearchFilter {
            place: None,
            tag: None,
            text: None, min_rating: None, date_from: None, date_to: None, has_location: None,
            updated_since: Some(6_000), folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(recent.iter().map(|f| f.id).collect::<Vec<_>>(), vec![ids[1]]);

        db.set_folder_meta(folder_id, Some("Trip".into()), None, Some("A fine week".into()), false).unwrap();
        let section = db.get_library_section(folder_id).unwrap().unwrap();
        assert_eq!(section.description.as_deref(), Some("A fine week"));
        db.set_folder_meta(folder_id, None, None, None, false).unwrap();
        assert_eq!(db.get_library_section(folder_id).unwrap().unwrap().description, None);
    }

    static SHOW_HIDDEN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A hidden file leaves every listing, its folder's count and the search
    /// results until show_hidden() is on; the flag is reset even if an assertion
    /// fails, so other tests never see it.
    #[test]
    fn hidden_files_are_left_out_unless_show_hidden() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                set_show_hidden(false);
            }
        }
        // SHOW_HIDDEN is process-wide; serialise the tests that flip it.
        let _guard = SHOW_HIDDEN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = Reset;
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, name: "b.jpg".into(), rating: 0, caption: Some("secret".into()), hidden: true, has_edits: false, edit_digest: None },
        ]).unwrap();

        let visible = db.list_files_ordered(folder_id).unwrap();
        assert_eq!(visible.iter().map(|f| f.id).collect::<Vec<_>>(), vec![ids[0]]);
        assert_eq!(db.list_library_sections().unwrap()[0].count, 1);
        let search = |text: &str| db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some(text.into()), min_rating: None, date_from: None, date_to: None,
            has_location: None, folder_prefix: None, limit: None,
        }).unwrap();
        assert!(search("secret").is_empty(), "hidden files stay out of search");

        set_show_hidden(true);
        let all = db.list_files_ordered(folder_id).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().find(|f| f.id == ids[1]).unwrap().hidden, "the row says it is hidden");
        assert_eq!(db.list_library_sections().unwrap()[0].count, 2);
        assert_eq!(search("secret").len(), 1);

        // Un-hiding through the per-file meta path.
        set_show_hidden(false);
        db.update_file_meta(ids[1], folder_id, 0, Some("secret".into()), false, None, false, None, None, Vec::new(), None, 5).unwrap();
        assert_eq!(db.list_files_ordered(folder_id).unwrap().len(), 2);
    }

    /// A folder flagged hidden drops out of the sections, file lists, search and
    /// tag counts until show_hidden() is on; the folder listing itself stays
    /// ungated and reports the flag.
    #[test]
    fn hidden_folder_is_left_out_unless_show_hidden() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                set_show_hidden(false);
            }
        }
        // SHOW_HIDDEN is process-wide; serialise the tests that flip it.
        let _guard = SHOW_HIDDEN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = Reset;
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let other_id = db.upsert_folder(root_id, Path::new("/r/q")).unwrap();
        db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: other_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, tags: vec!["trip".into()], date_override: None, updated_at: None, name: "a.jpg".into(), rating: 0, caption: Some("secret".into()), hidden: false, has_edits: false, edit_digest: None },
        ]).unwrap();
        db.set_folder_meta(folder_id, None, None, None, true).unwrap();

        let search = |text: &str| db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some(text.into()), min_rating: None, date_from: None, date_to: None,
            has_location: None, folder_prefix: None, limit: None,
        }).unwrap();

        assert_eq!(db.list_library_sections().unwrap().len(), 1, "only the visible folder has a section");
        assert!(db.get_library_section(folder_id).unwrap().is_none());
        assert!(db.list_files(folder_id).unwrap().is_empty());
        assert!(db.list_files_ordered(folder_id).unwrap().is_empty());
        assert!(search("secret").is_empty(), "a hidden folder stays out of search");
        assert!(db.list_tags().unwrap().is_empty(), "and out of tag counts");
        let row = db.list_folders().unwrap().into_iter().find(|f| f.id == folder_id).unwrap();
        assert!(row.hidden, "the folder listing is ungated and carries the flag");

        set_show_hidden(true);
        let sections = db.list_library_sections().unwrap();
        assert_eq!(sections.len(), 2);
        assert!(sections.iter().find(|s| s.folder_id == folder_id).unwrap().hidden);
        assert_eq!(db.list_files(folder_id).unwrap().len(), 1);
        assert_eq!(search("secret").len(), 1);
        assert_eq!(db.list_tags().unwrap().len(), 1);

        set_show_hidden(false);
        db.set_folder_meta(folder_id, None, None, None, false).unwrap();
        assert_eq!(db.list_library_sections().unwrap().len(), 2, "unhidden folder is back");
    }

    /// Lat/lon ride the ingest, the "Has location" filter stands on its own, and
    /// a changed file drops its stale location.
    #[test]
    fn has_location_filter_and_get_file_location() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();
        let ingest = |id: i64, hash: &str, gps: Option<(f64, f64)>| FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id, hash: hash.into(), taken_at: None, width: None, height: None, orientation: None,
            lat: gps.map(|g| g.0), lon: gps.map(|g| g.1), thumb_state: ThumbState::Generated,
        };
        db.update_file_ingest(ingest(ids[0], "aaaa", Some((-33.9, 151.2)))).unwrap();
        db.update_file_ingest(ingest(ids[1], "bbbb", None)).unwrap();

        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: None, min_rating: None, date_from: None, date_to: None, has_location: Some(true),
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(r.len(), 1, "only the geotagged file");
        assert_eq!(r[0].id, ids[0]);
        assert_eq!((r[0].lat, r[0].lon), (Some(-33.9), Some(151.2)));
        assert_eq!(db.get_file_location(ids[0]).unwrap(), Some((-33.9, 151.2, "exif".to_string())));
        assert_eq!(db.get_file_location(ids[1]).unwrap(), None);
        assert_eq!(db.list_files(folder_id).unwrap().iter().find(|f| f.id == ids[1]).unwrap().lat, None);

        // Same name, new size: the stat upsert must not keep a location that
        // belonged to the old bytes.
        db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 999, mtime: 1, kind: FileKind::SupportedImage },
        ]).unwrap();
        assert_eq!(db.get_file_location(ids[0]).unwrap(), None);
    }

    /// Caption text search: hit and miss.
    #[test]
    fn search_files_text_hit_and_miss() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Write captions through the real write path so triggers fire.
        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "a.jpg".into(), rating: 0, caption: Some("Lake at dusk".into()), has_edits: false, edit_digest: None },
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "b.jpg".into(), rating: 0, caption: Some("Mountain sunrise".into()), has_edits: false, edit_digest: None },
        ]).unwrap();

        let hit = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("lake".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(hit.len(), 1, "expected exactly one hit for 'lake'");
        assert_eq!(hit[0].id, ids[0]);

        let miss = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("ocean".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert!(miss.is_empty(), "non-matching term should return empty");
    }

    /// Caption update re-indexes: the UPDATE trigger fires so old term stops
    /// matching and the new term matches.
    #[test]
    fn search_files_caption_update_reindexes() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![FileStat {
            folder_id, name: "photo.jpg".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        let file_id = ids[0];

        // Write initial caption.
        db.apply_sidecar_meta(folder_id, vec![SidecarMeta {
            location: None,
            tags: Vec::new(),
            date_override: None, updated_at: None,
            hidden: false,
            name: "photo.jpg".into(), rating: 0, caption: Some("sunset".into()), has_edits: false, edit_digest: None,
        }]).unwrap();

        // 'sunset' matches.
        let r1 = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("sunset".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(r1.len(), 1, "old caption should match");

        // Update caption — triggers the UPDATE OF caption trigger.
        db.update_file_meta(file_id, folder_id, 0, Some("moonrise".into()), false, None, false, None, None, Vec::new(), None, 999).unwrap();

        // Old term no longer matches.
        let r2 = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("sunset".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert!(r2.is_empty(), "old term should not match after caption update");

        // New term matches.
        let r3 = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("moonrise".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(r3.len(), 1, "new term should match after caption update");
        assert_eq!(r3[0].id, file_id);
    }

    /// Delete removes file from FTS index.
    #[test]
    fn search_files_delete_removes_from_index() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![FileStat {
            folder_id, name: "del.jpg".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        let file_id = ids[0];

        db.apply_sidecar_meta(folder_id, vec![SidecarMeta {
            location: None,
            tags: Vec::new(),
            date_override: None, updated_at: None,
            hidden: false,
            name: "del.jpg".into(), rating: 0, caption: Some("delete me".into()), has_edits: false, edit_digest: None,
        }]).unwrap();

        // Confirm it is indexed.
        let before = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("delete".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(before.len(), 1);

        // Delete the file — the DELETE trigger must clean up FTS.
        db.delete_file(file_id).unwrap();

        let after = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("delete".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert!(after.is_empty(), "FTS index should not contain deleted file");
    }

    /// min_rating filter works and combines with text.
    #[test]
    fn search_files_min_rating_filter() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        db.upsert_files_stat(vec![
            FileStat { folder_id, name: "low.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "high.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "low.jpg".into(),  rating: 2, caption: Some("river".into()), has_edits: false, edit_digest: None },
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "high.jpg".into(), rating: 5, caption: Some("river".into()), has_edits: false, edit_digest: None },
        ]).unwrap();

        // Rating >= 4 should return only "high.jpg".
        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: None, min_rating: Some(4),
            date_from: None, date_to: None, folder_prefix: None, limit: None, has_location: None,
        }).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "high.jpg");

        // Combined: text + rating.
        let r2 = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("river".into()), min_rating: Some(4),
            date_from: None, date_to: None, folder_prefix: None, limit: None, has_location: None,
        }).unwrap();
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].name, "high.jpg");
    }

    /// date_from / date_to filter correctly and combine with text.
    #[test]
    fn search_files_date_filter() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "early.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "late.jpg".into(),  size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Set taken_at via quick pass.
        use crate::types::FileQuick;
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[0], taken_at: Some(1_000_000), width: None, height: None,
            orientation: None,
            lat: None, lon: None, thumb_state: ThumbState::None,
        }).unwrap();
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1], taken_at: Some(9_000_000), width: None, height: None,
            orientation: None,
            lat: None, lon: None, thumb_state: ThumbState::None,
        }).unwrap();

        // Apply captions for the text+date combo test.
        db.apply_sidecar_meta(folder_id, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "early.jpg".into(), rating: 0, caption: Some("valley".into()), has_edits: false, edit_digest: None },
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "late.jpg".into(),  rating: 0, caption: Some("valley".into()), has_edits: false, edit_digest: None },
        ]).unwrap();

        // date_to = 5_000_000 should include only "early.jpg".
        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: None, min_rating: None,
            date_from: None, date_to: Some(5_000_000),
            folder_prefix: None, limit: None, has_location: None,
        }).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "early.jpg");

        // date_from = 5_000_000 should include only "late.jpg".
        let r2 = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: None, min_rating: None,
            date_from: Some(5_000_000), date_to: None,
            folder_prefix: None, limit: None, has_location: None,
        }).unwrap();
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].name, "late.jpg");

        // text + date: 'valley' AND date_to should shrink the set.
        let r3 = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("valley".into()), min_rating: None,
            date_from: None, date_to: Some(5_000_000),
            folder_prefix: None, limit: None, has_location: None,
        }).unwrap();
        assert_eq!(r3.len(), 1);
        assert_eq!(r3[0].name, "early.jpg");
    }

    /// folder_prefix filter restricts results to a subtree (same range trick as
    /// subtree_previews — must NOT match prefix-sibling folders like /r/ab).
    #[test]
    fn search_files_folder_prefix_filter() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_a    = db.upsert_folder(root_id, Path::new("/r/a")).unwrap();
        let folder_a_sub = db.upsert_folder(root_id, Path::new("/r/a/sub")).unwrap();
        let folder_ab   = db.upsert_folder(root_id, Path::new("/r/ab")).unwrap(); // sibling

        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_a,     name: "in_a.jpg".into(),    size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_a_sub, name: "in_sub.jpg".into(),  size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_ab,    name: "in_ab.jpg".into(),   size: 3, mtime: 3, kind: FileKind::SupportedImage },
        ]).unwrap();

        // Apply same rating so min_rating alone selects all three.
        db.apply_sidecar_meta(folder_a, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "in_a.jpg".into(), rating: 3, caption: None, has_edits: false, edit_digest: None },
        ]).unwrap();
        db.apply_sidecar_meta(folder_a_sub, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "in_sub.jpg".into(), rating: 3, caption: None, has_edits: false, edit_digest: None },
        ]).unwrap();
        db.apply_sidecar_meta(folder_ab, vec![
            SidecarMeta { location: None, tags: Vec::new(), date_override: None, updated_at: None, hidden: false, name: "in_ab.jpg".into(), rating: 3, caption: None, has_edits: false, edit_digest: None },
        ]).unwrap();

        // folder_prefix = "/r/a" must include /r/a and /r/a/sub but NOT /r/ab.
        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: None, min_rating: Some(1),
            date_from: None, date_to: None,
            folder_prefix: Some("/r/a".into()), limit: None, has_location: None,
        }).unwrap();
        let names: Vec<&str> = r.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"in_a.jpg"),   "/r/a direct child must appear");
        assert!(names.contains(&"in_sub.jpg"), "/r/a/sub child must appear");
        assert!(!names.contains(&"in_ab.jpg"), "/r/ab sibling must NOT appear");
    }

    /// All-empty filter returns empty vec (the browse path handles that).
    #[test]
    fn search_files_empty_filter_returns_empty() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id, name: "x.jpg".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();

        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: None, min_rating: None,
            date_from: None, date_to: None,
            folder_prefix: None, limit: None, has_location: None,
        }).unwrap();
        assert!(r.is_empty(), "all-empty filter must return empty, not the whole library");
    }

    /// After a simulated DB rebuild (version bump wipe) + rescan via
    /// apply_sidecar_meta, FTS search still works.
    #[test]
    fn search_files_works_after_rebuild() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("rebuild.db");

        {
            // First open: insert data + caption.
            let db = Db::open(&db_path).expect("open 1");
            let root_id = db.add_root(Path::new("/r"), None).unwrap();
            let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
            db.upsert_files_stat(vec![FileStat {
                folder_id, name: "photo.jpg".into(), size: 1, mtime: 1,
                kind: FileKind::SupportedImage,
            }]).unwrap();
            db.apply_sidecar_meta(folder_id, vec![SidecarMeta {
                location: None,
                tags: Vec::new(),
                date_override: None, updated_at: None,
                hidden: false,
                name: "photo.jpg".into(), rating: 0,
                caption: Some("rebuild test".into()), has_edits: false, edit_digest: None,
            }]).unwrap();
            // Drop Db — closes the write connection.
        }

        // Simulate a version bump by mangling user_version to 0, forcing wipe.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 0").unwrap();
        }

        // Second open: open_or_recreate wipes and recreates the DB.
        let db2 = Db::open(&db_path).expect("open 2 after rebuild");

        // Rescan: re-insert structure and apply sidecar meta.
        let root_id2 = db2.add_root(Path::new("/r"), None).unwrap();
        let folder_id2 = db2.upsert_folder(root_id2, Path::new("/r/p")).unwrap();
        db2.upsert_files_stat(vec![FileStat {
            folder_id: folder_id2, name: "photo.jpg".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        db2.apply_sidecar_meta(folder_id2, vec![SidecarMeta {
            location: None,
            tags: Vec::new(),
            date_override: None, updated_at: None,
            hidden: false,
            name: "photo.jpg".into(), rating: 0,
            caption: Some("rebuild test".into()), has_edits: false, edit_digest: None,
        }]).unwrap();

        let results = db2.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("rebuild".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(results.len(), 1, "FTS should work after rebuild+rescan");
        assert_eq!(results[0].name, "photo.jpg");
    }

    /// Filename substring match, with no caption at all.
    #[test]
    fn search_files_matches_filename_substring() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id, name: "IMG_1234.JPG".into(), size: 1, mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();

        for term in ["1234", "img_12"] {
            let r = db.search_files(SearchFilter {
            place: None,
                tag: None,
                updated_since: None,
                text: Some(term.into()),
                min_rating: None, date_from: None, date_to: None, has_location: None,
                folder_prefix: None, limit: None,
            }).unwrap();
            assert_eq!(r.len(), 1, "'{term}' should match IMG_1234.JPG by filename");
            assert_eq!(r[0].name, "IMG_1234.JPG");
        }

        let miss = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("5678".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert!(miss.is_empty(), "'5678' should not match IMG_1234.JPG");
    }

    /// A token matches a folder path segment, not just an exact folder_prefix
    /// filter.
    #[test]
    fn search_files_matches_folder_path_segment() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/pics"), None).unwrap();
        let folder_2019 = db.upsert_folder(root_id, Path::new("/pics/2019/trip")).unwrap();
        let folder_2020 = db.upsert_folder(root_id, Path::new("/pics/2020/home")).unwrap();

        db.upsert_files_stat(vec![
            FileStat { folder_id: folder_2019, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id: folder_2020, name: "b.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("2019".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        let names: Vec<&str> = r.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["a.jpg"], "'2019' should match only files under /pics/2019/trip");
    }

    /// Tokens AND across fields, not just within one field.
    #[test]
    fn search_files_tokens_and_across_fields() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/pics"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/pics/2019/trip")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id, name: "a.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage,
        }]).unwrap();
        db.apply_sidecar_meta(folder_id, vec![SidecarMeta {
            location: None,
            tags: Vec::new(),
            date_override: None, updated_at: None,
            hidden: false,
            name: "a.jpg".into(), rating: 0, caption: Some("lake at dusk".into()), has_edits: false, edit_digest: None,
        }]).unwrap();

        let hit = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("lake 2019".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(hit.len(), 1, "'lake' (caption) AND '2019' (folder path) should both match a.jpg");

        let miss = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("lake 2020".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert!(miss.is_empty(), "'2020' has no match, so the AND across tokens should fail");
    }

    /// Filename matching folds ASCII case via lower(), same as the existing
    /// caption FTS match.
    #[test]
    fn search_files_filename_match_is_case_insensitive() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id, name: "Sunset.JPG".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage,
        }]).unwrap();

        let r = db.search_files(SearchFilter {
            place: None,
            tag: None,
            updated_since: None,
            text: Some("SUNSET".into()),
            min_rating: None, date_from: None, date_to: None, has_location: None,
            folder_prefix: None, limit: None,
        }).unwrap();
        assert_eq!(r.len(), 1, "'SUNSET' should match Sunset.JPG regardless of case");
        assert_eq!(r[0].name, "Sunset.JPG");
    }

    /// subtree_previews: ordering is by taken_at (NULLS LAST) then id — stable
    /// regardless of thumb_state, so the preview set never reshuffles while
    /// thumbnails are being generated.
    #[test]
    fn subtree_previews_stable_order_ignores_thumb_state() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        let root_id   = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, Path::new("/r/p")).unwrap();

        // Insert three files in name order: unthumbed, embedded, generated.
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "a_none.jpg".into(),      size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "b_embedded.jpg".into(),  size: 2, mtime: 2, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "c_generated.jpg".into(), size: 3, mtime: 3, kind: FileKind::SupportedImage },
        ]).unwrap();

        // b → EmbeddedShown (1)
        db.update_file_quick(FileQuick {
            keywords: Vec::new(),
            id: ids[1],
            taken_at: Some(200),
            width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::EmbeddedShown,
        }).unwrap();

        // c → Generated (2) via ingest
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[2],
            hash: "aabbcc0000000000000000000000000000000001".into(),
            taken_at: Some(100),
            width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        let result = db.subtree_previews(&["/r/p".to_string()], 10).unwrap();
        let files = result.get("/r/p").expect("key must be present");

        assert_eq!(files.len(), 3);
        // taken_at ascending NULLS LAST, regardless of thumb_state:
        // c (taken_at=100), b (taken_at=200), a (taken_at NULL).
        assert_eq!(files[0].name, "c_generated.jpg", "earliest taken_at sorts first");
        assert_eq!(files[1].name, "b_embedded.jpg",  "later taken_at sorts second");
        assert_eq!(files[2].name, "a_none.jpg",       "NULL taken_at sorts last");

        // Thumb-state changes must NOT reorder the set (the flashing-tiles bug):
        // generate a thumb for b and assert identical order.
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids[1],
            hash: "aabbcc0000000000000000000000000000000002".into(),
            taken_at: Some(200),
            width: None, height: None, orientation: None, lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();
        let result2 = db.subtree_previews(&["/r/p".to_string()], 10).unwrap();
        let names: Vec<_> = result2.get("/r/p").unwrap().iter().map(|f| f.name.clone()).collect();
        assert_eq!(names, vec!["c_generated.jpg", "b_embedded.jpg", "a_none.jpg"]);
    }

    // ── Albums mirror ──────────────────────────────────

    #[test]
    fn rebuild_albums_mirror_matches_input() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        db.rebuild_albums_mirror(vec![
            ("id-1".into(), "Summer".into(), 1000, vec!["aaaa".into(), "bbbb".into()]),
            ("id-2".into(), "Winter".into(), 2000, vec!["cccc".into()]),
        ]).unwrap();

        let mut albums = db.list_albums().unwrap();
        albums.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].id, "id-1");
        assert_eq!(albums[0].name, "Summer");
        assert_eq!(albums[0].updated, 1000);
        assert_eq!(albums[0].photo_count, 2);
        assert_eq!(albums[1].photo_count, 1);

        assert_eq!(db.get_album_hashes("id-1").unwrap(), vec!["aaaa", "bbbb"]);
        assert_eq!(db.get_album_hashes("id-2").unwrap(), vec!["cccc"]);
    }

    /// A second rebuild wipes whatever the first left behind -- startup must
    /// never accumulate mirror rows across restarts.
    #[test]
    fn rebuild_albums_mirror_replaces_not_accumulates() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        db.rebuild_albums_mirror(vec![("id-1".into(), "Old".into(), 1, vec!["aaaa".into()])]).unwrap();
        db.rebuild_albums_mirror(vec![("id-2".into(), "New".into(), 2, vec!["bbbb".into()])]).unwrap();

        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].id, "id-2");
    }

    /// `upsert_album_mirror` is the per-mutation path (create/rename/add/
    /// remove all funnel through it): a second call with a different hash
    /// list replaces the file rows and updates name/updated in place --
    /// exercising "mutation updates both stores" on the DB side (the JSON
    /// side is albums.rs's own tests; a real command call exercises both
    /// together but needs a live AppHandle this test layer doesn't have).
    #[test]
    fn upsert_album_mirror_replaces_files_on_mutation() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        db.upsert_album_mirror("id-1", "Trip", 100, &["aaaa".to_string()]).unwrap();
        assert_eq!(db.get_album_hashes("id-1").unwrap(), vec!["aaaa"]);

        // Simulate add_to_album: hash list grows, name/updated change.
        db.upsert_album_mirror("id-1", "Trip", 200, &["aaaa".to_string(), "bbbb".to_string()]).unwrap();
        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].updated, 200);
        assert_eq!(albums[0].photo_count, 2);
        assert_eq!(db.get_album_hashes("id-1").unwrap(), vec!["aaaa", "bbbb"]);

        // Simulate remove_from_album: hash list shrinks.
        db.upsert_album_mirror("id-1", "Trip", 300, &["bbbb".to_string()]).unwrap();
        assert_eq!(db.get_album_hashes("id-1").unwrap(), vec!["bbbb"]);
    }

    #[test]
    fn delete_album_mirror_cascades_to_album_files() {
        let dir = TempDir::new().unwrap();
        let db = open_test_db(&dir);

        db.upsert_album_mirror("id-1", "Trip", 100, &["aaaa".to_string()]).unwrap();
        db.delete_album_mirror("id-1").unwrap();

        assert!(db.list_albums().unwrap().is_empty());
        assert!(db.get_album_hashes("id-1").unwrap().is_empty());
    }
}
