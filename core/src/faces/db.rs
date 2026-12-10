//! `faces.db`: derived, rebuildable face data, kept in its own SQLite file at
//! `<app_data_dir>/faces.db`, keyed by content hash rather than `files.id` so
//! it survives a main-DB schema bump, a file move, or a rename.
//!
//! Unlike `db::Db` (the main library DB's writer-thread + reader-pool split),
//! [`FacesDb`] wraps a single connection behind a mutex: the face pass is one
//! background worker pool writing serially, plus occasional command calls
//! from the UI, nowhere near the main DB's concurrent sidecar-write traffic
//! that split exists for.
//!
//! `hash -> files.id` resolution (a `FaceRow`'s `file_id`) is deliberately
//! NOT done here: this file knows nothing about the main library DB. The
//! commands in `lib.rs` that need it hold both `Db` and `FacesDb` and do the
//! join themselves (see [`RawFaceRow`] / [`FaceRow::from_raw`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use super::cluster::{self, Centroid};

/// Bump to force every file to be re-detected/re-embedded. The replaced scan
/// takes every face for the hash with it, manual ones included;
/// `faces::seed::apply_tags` then re-derives them from the sidecar, as a
/// detection if the new model finds the face and as a manual face otherwise.
/// A rescan at a new version replaces a hash's `face_scans` row (and, via `ON
/// DELETE CASCADE`, its `faces` rows) rather than requiring a full `faces.db`
/// rebuild -- the point of keying this file by hash at all.
pub const MODEL_VER: i64 = 1;

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS face_scans (
  hash       TEXT PRIMARY KEY,
  model_ver  INTEGER NOT NULL,
  width      INTEGER NOT NULL,
  height     INTEGER NOT NULL,
  n_faces    INTEGER NOT NULL,
  scanned_at INTEGER NOT NULL,
  last_path  TEXT
);
CREATE TABLE IF NOT EXISTS people (
  id         INTEGER PRIMARY KEY,
  name       TEXT,
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS faces (
  id         INTEGER PRIMARY KEY,
  hash       TEXT NOT NULL REFERENCES face_scans(hash) ON DELETE CASCADE,
  idx        INTEGER NOT NULL,
  l REAL NOT NULL, t REAL NOT NULL, r REAL NOT NULL, b REAL NOT NULL,
  score      REAL NOT NULL,
  kps        BLOB NOT NULL,
  embedding  BLOB NOT NULL,
  person_id  INTEGER REFERENCES people(id) ON DELETE SET NULL,
  confirmed  INTEGER NOT NULL DEFAULT 0,
  ignored    INTEGER NOT NULL DEFAULT 0,
  manual     INTEGER NOT NULL DEFAULT 0,
  UNIQUE(hash, idx)
);
CREATE INDEX IF NOT EXISTS faces_person ON faces(person_id);
CREATE INDEX IF NOT EXISTS faces_hash ON faces(hash);
CREATE TABLE IF NOT EXISTS suggestion_rejections (
  cluster_id  INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
  person_id   INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
  rejected_at INTEGER NOT NULL,
  PRIMARY KEY (cluster_id, person_id)
);
";

/// Splits a name on whitespace and `_`, lowercases, drops empty tokens and
/// sorts, so `Doe_Jane` and `Jane Doe` compare equal.
pub(crate) fn name_tokens(name: &str) -> Vec<String> {
    let mut tokens: Vec<String> = name
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect();
    tokens.sort();
    tokens
}

/// True for an embedding that is all zeros: a manual face made with no image
/// or engine at hand. Such a face must never enter a centroid or a cosine,
/// since a zero vector has no direction.
pub(crate) fn is_zero_embedding(e: &[f32; 128]) -> bool {
    e.iter().all(|x| *x == 0.0)
}

/// Creates missing tables, then brings an older file up to date. `faces.db`
/// has no version gate (it is derived and rebuildable), so each change is
/// a guarded step here instead.
fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    // `manual` arrived after the first release of the table.
    let has_manual = {
        let mut stmt = conn.prepare("PRAGMA table_info(faces)")?;
        let names = stmt.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
        names.iter().any(|n| n == "manual")
    };
    if !has_manual {
        conn.execute_batch("ALTER TABLE faces ADD COLUMN manual INTEGER NOT NULL DEFAULT 0;")?;
    }
    // `last_path` arrived after the first release of the table.
    let has_last_path = {
        let mut stmt = conn.prepare("PRAGMA table_info(face_scans)")?;
        let names = stmt.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
        names.iter().any(|n| n == "last_path")
    };
    if !has_last_path {
        conn.execute_batch("ALTER TABLE face_scans ADD COLUMN last_path TEXT;")?;
    }
    // A report table from an abandoned design; manual faces replaced it.
    conn.execute_batch("DROP TABLE IF EXISTS unplaced_face_tags;")?;
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

// ── Row types shared with the API layer ────────────

#[derive(Debug, Clone, Serialize)]
pub struct PersonRow {
    pub id: i64,
    pub name: Option<String>,
    pub face_count: i64,
    pub suggested_count: i64,
    /// Unnamed clusters the suggestion queue offers as this person. `FacesDb`
    /// leaves it 0; `list_named_people` in `lib.rs` fills it from the queue,
    /// which lives on `FacesState`.
    pub queued_count: i64,
    pub cover_face_id: i64,
}

/// Totals for the "Unnamed People" page header.
#[derive(Debug, Clone, Serialize)]
pub struct UnnamedSummary {
    /// Faces belonging to unnamed people.
    pub face_total: i64,
    /// Unnamed people with 2 or more faces.
    pub multi_total: i64,
    /// Unnamed people with exactly 1 face.
    pub single_total: i64,
}

/// Which half of the unnamed set a page comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterKind {
    Multi,
    Single,
}

/// One unnamed cluster with a capped set of preview faces.
#[derive(Debug, Clone)]
pub struct ClusterPreview {
    pub id: i64,
    /// Total faces in the cluster, not `faces.len()`.
    pub face_count: i64,
    pub faces: Vec<RawFaceRow>,
}

/// A face row before `hash -> file_id` resolution. See the module doc for
/// why that resolution isn't done in this file.
#[derive(Debug, Clone)]
pub struct RawFaceRow {
    pub id: i64,
    pub hash: String,
    pub rect: [f32; 4],
    pub score: f32,
    pub person_id: Option<i64>,
    pub person_name: Option<String>,
    pub confirmed: bool,
    /// No detection behind it: an imported tag or a drawn rectangle.
    pub manual: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FaceRow {
    pub id: i64,
    pub file_id: Option<i64>,
    pub hash: String,
    pub rect: [f32; 4],
    pub score: f32,
    pub person_id: Option<i64>,
    pub person_name: Option<String>,
    pub confirmed: bool,
    pub manual: bool,
}

impl FaceRow {
    pub fn from_raw(raw: RawFaceRow, file_id: Option<i64>) -> Self {
        Self {
            id: raw.id,
            file_id,
            hash: raw.hash,
            rect: raw.rect,
            score: raw.score,
            person_id: raw.person_id,
            person_name: raw.person_name,
            confirmed: raw.confirmed,
            manual: raw.manual,
        }
    }
}

/// Result of [`FacesDb::recluster_unnamed`].
#[derive(Debug, Clone, Serialize)]
pub struct ReclusterResult {
    pub reassigned: i64,
    pub people_before: i64,
    pub people_after: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FacesStatus {
    pub running: bool,
    pub scanned: i64,
    pub total: i64,
    pub faces: i64,
    pub people: i64,
}

/// One detected+embedded+clustered face, ready for [`FacesDb::record_scan`].
pub struct NewFace {
    pub rect: [f32; 4],
    pub score: f32,
    pub kps: [[f32; 2]; 5],
    pub embedding: [f32; 128],
    pub person_id: i64,
}

/// Result of [`FacesDb::record_scan`].
pub struct RecordScanResult {
    /// The new face ids, in the same order as the `faces` argument.
    pub face_ids: Vec<i64>,
    /// Old `person_id` -> freshly-created `person_id`, one entry for every
    /// face whose assigned person no longer existed in `people` by the time
    /// this scan committed. That happens when the pass's in-memory centroid
    /// (loaded once at the start of a run) still points at a person that
    /// `name_person`/`move_face`/`ignore_faces` deleted in the meantime --
    /// rather than fail the `person_id` foreign key and roll back the whole
    /// file's detections, `record_scan` opens a fresh unnamed person and
    /// reports the substitution so the caller (`faces::pass`) can repoint
    /// its own centroid list to match. Empty in the common case.
    pub substitutions: HashMap<i64, i64>,
}

#[derive(Debug)]
pub enum FacesDbError {
    EmptyName,
    /// `merge_people` called with the same id on both sides.
    SameId,
    /// `merge_people`: source or target id has no `people` row.
    NotFound,
    Sqlite(rusqlite::Error),
}

impl std::fmt::Display for FacesDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FacesDbError::EmptyName => write!(f, "name must not be empty"),
            FacesDbError::SameId => write!(f, "cannot merge a person into themself"),
            FacesDbError::NotFound => write!(f, "person not found"),
            FacesDbError::Sqlite(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FacesDbError {}

impl From<rusqlite::Error> for FacesDbError {
    fn from(e: rusqlite::Error) -> Self {
        FacesDbError::Sqlite(e)
    }
}

// ── Blob encoding: 128 x f32 LE for embeddings, 10 x f32 LE for kps ───────

fn encode_f32_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn decode_f32_blob(bytes: &[u8]) -> Vec<f32> {
    bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// Decodes an `embedding` blob into a fixed `[f32; 128]`, zero-padding a
/// short blob rather than panicking (defensive; every write path always
/// stores exactly 128 floats).
fn blob_to_embedding(blob: &[u8]) -> [f32; 128] {
    let v = decode_f32_blob(blob);
    let mut arr = [0f32; 128];
    let n = v.len().min(128);
    arr[..n].copy_from_slice(&v[..n]);
    arr
}

fn flatten_kps(kps: &[[f32; 2]; 5]) -> [f32; 10] {
    let mut out = [0f32; 10];
    for i in 0..5 {
        out[2 * i] = kps[i][0];
        out[2 * i + 1] = kps[i][1];
    }
    out
}

// ── FacesDb ────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct FacesDb {
    conn: Arc<Mutex<Connection>>,
}

impl FacesDb {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        init_schema(&conn)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    /// Opens an in-memory database, for tests only.
    #[cfg(test)]
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        init_schema(&conn)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap()
    }

    // ── faces::pass: candidate filtering + writing one file's result ─────

    /// Hashes already recorded at `model_ver`: a rescan skips these. Bumping
    /// `MODEL_VER` empties this set for everyone.
    pub fn scanned_hashes(&self, model_ver: i64) -> rusqlite::Result<std::collections::HashSet<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT hash FROM face_scans WHERE model_ver = ?1")?;
        let rows = stmt.query_map([model_ver], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    /// Every non-ignored, assigned, detected face's embedding, grouped by
    /// person -- what `faces::pass` loads once at the start of a run to
    /// rebuild the in-memory centroids. Manual faces are left out, like every
    /// other centroid here: see `manual_faces_summary`.
    pub fn person_embeddings(&self) -> rusqlite::Result<HashMap<i64, Vec<[f32; 128]>>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT person_id, embedding FROM faces WHERE person_id IS NOT NULL AND ignored = 0 AND manual = 0",
        )?;
        let mut out: HashMap<i64, Vec<[f32; 128]>> = HashMap::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let v = decode_f32_blob(&blob);
            let mut arr = [0f32; 128];
            let n = v.len().min(128);
            arr[..n].copy_from_slice(&v[..n]);
            if !is_zero_embedding(&arr) {
                out.entry(pid).or_default().push(arr);
            }
        }
        Ok(out)
    }

    /// Creates a new unnamed person, returning its id.
    pub fn create_person(&self) -> rusqlite::Result<i64> {
        let conn = self.lock();
        conn.execute("INSERT INTO people (name, created_at) VALUES (NULL, ?1)", params![now_ms()])?;
        Ok(conn.last_insert_rowid())
    }

    /// Replaces `hash`'s scan result and faces in one transaction. An
    /// existing row for `hash` (a rescan) is replaced wholesale: `INSERT OR
    /// REPLACE` deletes the old `face_scans` row first, cascading away its
    /// old `faces` rows, so stale detections from a previous model version
    /// never linger. Any person left with no faces by that cascade is
    /// deleted.
    ///
    /// Each face's `person_id` is checked against `people` before the
    /// insert: a stale one (its person deleted by `name_person`/`move_face`/
    /// `ignore_faces` after the pass's in-memory centroid was built, but
    /// before this scan committed) gets a fresh unnamed person instead of
    /// failing the foreign key and rolling back the whole file. See
    /// [`RecordScanResult`].
    pub fn record_scan(
        &self,
        hash: &str,
        model_ver: i64,
        width: i64,
        height: i64,
        faces: &[NewFace],
    ) -> rusqlite::Result<RecordScanResult> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        // `hash`'s current faces (if any) are about to be cascaded away by
        // the INSERT OR REPLACE below; their people need re-checking once
        // that's done, before those people look emptied by faces that
        // simply moved to the new scan's rows.
        let old_people: Vec<i64> = {
            let mut stmt =
                tx.prepare("SELECT DISTINCT person_id FROM faces WHERE hash = ?1 AND person_id IS NOT NULL")?;
            let rows = stmt.query_map(params![hash], |r| r.get::<_, i64>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };

        tx.execute(
            "INSERT OR REPLACE INTO face_scans (hash, model_ver, width, height, n_faces, scanned_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![hash, model_ver, width, height, faces.len() as i64, now_ms()],
        )?;

        let mut substitutions: HashMap<i64, i64> = HashMap::new();
        let mut ids = Vec::with_capacity(faces.len());
        for (idx, f) in faces.iter().enumerate() {
            let person_id = resolve_person_id(&tx, f.person_id, &mut substitutions)?;
            tx.execute(
                "INSERT INTO faces (hash, idx, l, t, r, b, score, kps, embedding, person_id, confirmed, ignored)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0)",
                params![
                    hash,
                    idx as i64,
                    f.rect[0] as f64,
                    f.rect[1] as f64,
                    f.rect[2] as f64,
                    f.rect[3] as f64,
                    f.score as f64,
                    encode_f32_blob(&flatten_kps(&f.kps)),
                    encode_f32_blob(&f.embedding),
                    person_id,
                ],
            )?;
            ids.push(tx.last_insert_rowid());
        }

        for pid in old_people {
            delete_person_if_empty(&tx, pid)?;
        }

        tx.commit()?;
        Ok(RecordScanResult { face_ids: ids, substitutions })
    }

    // ── Commands ─────────────────────────────────────────

    /// Named people first (alphabetical), then unnamed by `face_count` desc.
    /// Only people with at least one face are returned -- `record_scan` (both
    /// the rescan cascade and a stale `person_id` substitution) and
    /// `move_face`/`ignore_faces` (via `delete_person_if_empty`) maintain the
    /// invariant that an empty person is deleted immediately, so this filter
    /// should never actually drop a row in practice; it's here so a caller
    /// never sees a person with no cover face, even transiently.
    pub fn list_people(&self) -> rusqlite::Result<Vec<PersonRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT p.id, p.name,
                (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id) AS face_count,
                (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id AND f.confirmed = 0) AS suggested_count,
                (SELECT f.id FROM faces f WHERE f.person_id = p.id ORDER BY f.score DESC LIMIT 1) AS cover_face_id
             FROM people p
             WHERE EXISTS (SELECT 1 FROM faces f WHERE f.person_id = p.id)
             ORDER BY (p.name IS NULL), p.name COLLATE NOCASE, face_count DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let name: Option<String> = r.get(1)?;
            let suggested_count: i64 = if name.is_some() { r.get(3)? } else { 0 };
            Ok(PersonRow {
                id: r.get(0)?,
                name,
                face_count: r.get(2)?,
                suggested_count,
                queued_count: 0,
                cover_face_id: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Faces for one person, score desc.
    pub fn person_faces(&self, person_id: i64) -> rusqlite::Result<Vec<RawFaceRow>> {
        let conn = self.lock();
        query_raw_faces(&conn, "WHERE f.person_id = ?1 ORDER BY f.score DESC", person_id)
    }

    /// Named people only, alphabetical. `list_people` also returns every
    /// unnamed cluster (12,000+ rows on a large library); the sidebar only
    /// needs the named few, so this is the narrower query. Same columns and
    /// row mapping as `list_people`.
    pub fn list_named_people(&self) -> rusqlite::Result<Vec<PersonRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT p.id, p.name,
                (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id) AS face_count,
                (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id AND f.confirmed = 0) AS suggested_count,
                (SELECT f.id FROM faces f WHERE f.person_id = p.id ORDER BY f.score DESC LIMIT 1) AS cover_face_id
             FROM people p
             WHERE p.name IS NOT NULL
               AND EXISTS (SELECT 1 FROM faces f WHERE f.person_id = p.id)
             ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PersonRow {
                id: r.get(0)?,
                name: r.get(1)?,
                face_count: r.get(2)?,
                suggested_count: r.get(3)?,
                queued_count: 0,
                cover_face_id: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Counts for the unnamed set in one pass. Grouping by `person_id`
    /// already leaves out ignored faces, because `ignore_faces` nulls it.
    pub fn unnamed_summary(&self) -> rusqlite::Result<UnnamedSummary> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COALESCE(SUM(n), 0),
                    COALESCE(SUM(n > 1), 0),
                    COALESCE(SUM(n = 1), 0)
             FROM (SELECT COUNT(*) AS n
                   FROM faces f JOIN people p ON p.id = f.person_id
                   WHERE p.name IS NULL
                   GROUP BY f.person_id)",
            [],
            |r| {
                Ok(UnnamedSummary {
                    face_total: r.get(0)?,
                    multi_total: r.get(1)?,
                    single_total: r.get(2)?,
                })
            },
        )
    }

    /// One page of unnamed clusters, biggest first, each with up to
    /// `faces_per_cluster` of its best faces (score desc). Two statements
    /// however many clusters are on the page: the page of ids, then one
    /// windowed query for their faces. This replaces one `person_faces` round
    /// trip per cluster.
    pub fn unnamed_clusters(
        &self,
        kind: ClusterKind,
        offset: i64,
        limit: i64,
        faces_per_cluster: i64,
    ) -> rusqlite::Result<Vec<ClusterPreview>> {
        if limit <= 0 || faces_per_cluster <= 0 {
            return Ok(Vec::new());
        }
        let having = match kind {
            ClusterKind::Multi => "COUNT(*) > 1",
            ClusterKind::Single => "COUNT(*) = 1",
        };
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT f.person_id, COUNT(*)
             FROM faces f JOIN people p ON p.id = f.person_id
             WHERE p.name IS NULL
             GROUP BY f.person_id
             HAVING {having}
             ORDER BY COUNT(*) DESC, f.person_id ASC
             LIMIT ?1 OFFSET ?2"
        ))?;
        let mut clusters: Vec<ClusterPreview> = stmt
            .query_map(params![limit, offset.max(0)], |r| {
                Ok(ClusterPreview { id: r.get(0)?, face_count: r.get(1)?, faces: Vec::new() })
            })?
            .collect::<rusqlite::Result<_>>()?;
        attach_preview_faces(&conn, &mut clusters, faces_per_cluster)?;
        Ok(clusters)
    }

    /// Preview faces for a known list of clusters, in the caller's order (the
    /// suggestion page: the ids come from the in-memory index, not from a
    /// query). A cluster the index still remembers but the DB no longer has
    /// comes back with no faces; the caller drops it.
    pub fn cluster_previews(
        &self,
        clusters: &[(i64, i64)],
        faces_per_cluster: i64,
    ) -> rusqlite::Result<Vec<ClusterPreview>> {
        let mut out: Vec<ClusterPreview> = clusters
            .iter()
            .map(|&(id, face_count)| ClusterPreview { id, face_count, faces: Vec::new() })
            .collect();
        if out.is_empty() || faces_per_cluster <= 0 {
            return Ok(out);
        }
        let conn = self.lock();
        attach_preview_faces(&conn, &mut out, faces_per_cluster)?;
        Ok(out)
    }

    /// Every detected face for one hash, in detection order -- for the
    /// viewer overlay (`lib.rs`'s `file_faces` resolves `file_id -> hash`
    /// first). Empty if the hash has never been through the face pass.
    pub fn faces_for_hash(&self, hash: &str) -> rusqlite::Result<Vec<RawFaceRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT f.id, f.hash, f.l, f.t, f.r, f.b, f.score, f.person_id, p.name, f.confirmed, f.manual
             FROM faces f LEFT JOIN people p ON p.id = f.person_id
             WHERE f.hash = ?1
             ORDER BY f.idx ASC",
        )?;
        let rows = stmt.query_map(params![hash], row_to_raw_face)?;
        rows.collect()
    }

    /// Renames a person (trimmed, non-empty). Merges into an existing
    /// person with the same name (case-insensitive) if one exists: every
    /// face repoints to the survivor and the now-empty duplicate is
    /// deleted. Returns the survivor's row.
    ///
    /// Putting a name on a cluster that had none also confirms its faces.
    /// That is the user ruling on the cluster, and the orange "?" is for the
    /// machine's later guesses about an established person, not for faces
    /// somebody just named. It is also what gets the name into the photos:
    /// the sidecar carries confirmed faces of named people only, so an
    /// unconfirmed named cluster used to write nothing at all.
    ///
    /// Renaming a person who already had a name leaves `confirmed` alone.
    /// Those are the user's own rulings, face by face, and a rename is not a
    /// ruling on any of them -- same reasoning as `merge_people`.
    pub fn name_person(&self, person_id: i64, name: &str) -> Result<PersonRow, FacesDbError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(FacesDbError::EmptyName);
        }

        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM people WHERE id != ?1 AND name IS NOT NULL AND name = ?2 COLLATE NOCASE",
                params![person_id, trimmed],
                |r| r.get(0),
            )
            .optional()?;

        let was_unnamed: bool = tx
            .query_row("SELECT name IS NULL FROM people WHERE id = ?1", params![person_id], |r| r.get(0))
            .optional()?
            .unwrap_or(false);

        // Before any repoint, so this can only ever reach the faces being
        // named. Running it after a merge would sweep up the faces the target
        // person already had, confirming suggestions the user has not seen.
        if was_unnamed {
            tx.execute("UPDATE faces SET confirmed = 1 WHERE person_id = ?1", params![person_id])?;
        }

        let survivor = if let Some(target_id) = existing {
            tx.execute(
                "UPDATE faces SET person_id = ?1 WHERE person_id = ?2",
                params![target_id, person_id],
            )?;
            tx.execute("DELETE FROM people WHERE id = ?1", params![person_id])?;
            target_id
        } else {
            tx.execute("UPDATE people SET name = ?1 WHERE id = ?2", params![trimmed, person_id])?;
            person_id
        };

        let row = person_row(&tx, survivor)?;
        tx.commit()?;
        row.ok_or_else(|| FacesDbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    /// Repoints one face to `person_id`, or to a freshly-created unnamed
    /// person when `person_id` is `None`. Marks the face confirmed (a
    /// direct user action, unlike the auto-clustering assignment). Deletes
    /// the face's *previous* person if that leaves it with no faces, and
    /// returns that deleted person's id (`None` if nothing was deleted) so
    /// the caller can drop a live pass's stale centroid for it.
    pub fn move_face(&self, face_id: i64, person_id: Option<i64>) -> rusqlite::Result<Option<i64>> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let old_person: Option<i64> =
            tx.query_row("SELECT person_id FROM faces WHERE id = ?1", params![face_id], |r| r.get(0)).optional()?.flatten();

        let target = match person_id {
            Some(pid) => pid,
            None => {
                tx.execute("INSERT INTO people (name, created_at) VALUES (NULL, ?1)", params![now_ms()])?;
                tx.last_insert_rowid()
            }
        };

        tx.execute(
            "UPDATE faces SET person_id = ?1, confirmed = 1, ignored = 0 WHERE id = ?2",
            params![target, face_id],
        )?;

        let deleted = match old_person {
            Some(old) if old != target => {
                let emptied = delete_person_if_empty(&tx, old)?;
                if emptied { Some(old) } else { None }
            }
            _ => None,
        };

        tx.commit()?;
        Ok(deleted)
    }

    /// Puts a name on one face and nothing else (the viewer's name box).
    /// The face moves to the person already carrying that name
    /// (case-insensitive, like `name_person`), or to a new person created
    /// with it, and is confirmed. The rest of the face's old cluster stays
    /// where it was: naming the cluster is `name_person`'s job, not this.
    /// Returns the person the face landed on, and the old person if moving
    /// the face away emptied and deleted it.
    pub fn name_face(&self, face_id: i64, name: &str) -> Result<(PersonRow, Option<i64>), FacesDbError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(FacesDbError::EmptyName);
        }

        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let old_person: Option<i64> = tx
            .query_row("SELECT person_id FROM faces WHERE id = ?1", params![face_id], |r| r.get(0))
            .optional()?
            .ok_or(FacesDbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;

        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM people WHERE name IS NOT NULL AND name = ?1 COLLATE NOCASE",
                params![trimmed],
                |r| r.get(0),
            )
            .optional()?;
        let target = match existing {
            Some(id) => id,
            None => {
                tx.execute("INSERT INTO people (name, created_at) VALUES (?1, ?2)", params![trimmed, now_ms()])?;
                tx.last_insert_rowid()
            }
        };

        tx.execute(
            "UPDATE faces SET person_id = ?1, confirmed = 1, ignored = 0 WHERE id = ?2",
            params![target, face_id],
        )?;

        let deleted = match old_person {
            Some(old) if old != target => delete_person_if_empty(&tx, old)?.then_some(old),
            _ => None,
        };

        let row = person_row(&tx, target)?;
        tx.commit()?;
        let row = row.ok_or(FacesDbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        Ok((row, deleted))
    }

    /// Sets `confirmed = 1` on every listed face ("Confirm all").
    pub fn confirm_faces(&self, face_ids: &[i64]) -> rusqlite::Result<()> {
        if face_ids.is_empty() {
            return Ok(());
        }
        let conn = self.lock();
        let placeholders = placeholders(face_ids.len());
        conn.execute(
            &format!("UPDATE faces SET confirmed = 1 WHERE id IN ({placeholders})"),
            rusqlite::params_from_iter(face_ids.iter()),
        )?;
        Ok(())
    }

    /// Sets `ignored = 1` and clears `person_id` on every listed face,
    /// deleting any person left with no faces as a result and returning
    /// those deleted ids so the caller can drop a live pass's stale
    /// centroids for them.
    pub fn ignore_faces(&self, face_ids: &[i64]) -> rusqlite::Result<Vec<i64>> {
        if face_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let placeholders = placeholders(face_ids.len());
        let old_people: Vec<i64> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT DISTINCT person_id FROM faces WHERE id IN ({placeholders}) AND person_id IS NOT NULL"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(face_ids.iter()), |r| r.get::<_, i64>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };

        tx.execute(
            &format!("UPDATE faces SET ignored = 1, person_id = NULL WHERE id IN ({placeholders})"),
            rusqlite::params_from_iter(face_ids.iter()),
        )?;

        let mut deleted = Vec::new();
        for pid in old_people {
            if delete_person_if_empty(&tx, pid)? {
                deleted.push(pid);
            }
        }

        tx.commit()?;
        Ok(deleted)
    }

    /// Forgets `hashes` entirely: their `face_scans` rows and, by cascade,
    /// every face on them, named or not. Any person left with no faces is
    /// deleted too. Returns how many scans were removed and the deleted
    /// people's ids, so the caller can drop a live pass's centroids for them.
    pub fn delete_scans(&self, hashes: &[String]) -> rusqlite::Result<(usize, Vec<i64>)> {
        if hashes.is_empty() {
            return Ok((0, Vec::new()));
        }
        let mut removed = 0;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let mut old_people: HashSet<i64> = HashSet::new();
        for chunk in hashes.chunks(500) {
            let placeholders = placeholders(chunk.len());
            {
                let mut stmt = tx.prepare(&format!(
                    "SELECT DISTINCT person_id FROM faces WHERE hash IN ({placeholders}) AND person_id IS NOT NULL"
                ))?;
                let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| r.get::<_, i64>(0))?;
                for pid in rows {
                    old_people.insert(pid?);
                }
            }
            removed += tx.execute(
                &format!("DELETE FROM face_scans WHERE hash IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )?;
        }
        let mut deleted = Vec::new();
        for pid in old_people {
            if delete_person_if_empty(&tx, pid)? {
                deleted.push(pid);
            }
        }
        tx.commit()?;
        Ok((removed, deleted))
    }

    /// Deletes a person outright ("Delete person, faces back to unnamed").
    /// Every one of `person_id`'s faces repoints to one freshly created
    /// unnamed person, `confirmed` reset to 0 -- the cluster stays together,
    /// just stripped of the identity attached to it, so a mis-click is one
    /// rename away from undone. Unlike `move_face`'s per-face target, this
    /// never needs a substitution report: the target person is created fresh
    /// in the same transaction, so it can't already be stale.
    ///
    /// Resetting `confirmed` is also what lets the sidecar persister clear
    /// these faces' names on its own: `confirmed_named_tags` requires both a
    /// confirmed face and a named person, and this leaves neither, so no
    /// nudge beyond enqueuing the usual per-hash persist is needed.
    pub fn delete_person(&self, person_id: i64) -> rusqlite::Result<i64> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        tx.execute("INSERT INTO people (name, created_at) VALUES (NULL, ?1)", params![now_ms()])?;
        let new_person = tx.last_insert_rowid();

        tx.execute(
            "UPDATE faces SET person_id = ?1, confirmed = 0 WHERE person_id = ?2",
            params![new_person, person_id],
        )?;
        tx.execute("DELETE FROM people WHERE id = ?1", params![person_id])?;

        tx.commit()?;
        Ok(new_person)
    }

    /// Merges `source_id` into `target_id` (sidebar drag-to- merge). Every
    /// face of `source_id` repoints to `target_id` with its `confirmed` flag
    /// left exactly as-is -- unlike `name_person`'s merge path this isn't a
    /// rename the user is actively confirming, just a consolidation of two
    /// clusters the user has already decided are the same person. `source_id`
    /// is then deleted. Errors on equal ids (merging a person into themself)
    /// or either id missing.
    pub fn merge_people(&self, source_id: i64, target_id: i64) -> Result<PersonRow, FacesDbError> {
        if source_id == target_id {
            return Err(FacesDbError::SameId);
        }

        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let source_exists: bool = tx
            .query_row("SELECT 1 FROM people WHERE id = ?1", params![source_id], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        let target_exists: bool = tx
            .query_row("SELECT 1 FROM people WHERE id = ?1", params![target_id], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if !source_exists || !target_exists {
            return Err(FacesDbError::NotFound);
        }

        tx.execute("UPDATE faces SET person_id = ?1 WHERE person_id = ?2", params![target_id, source_id])?;
        tx.execute("DELETE FROM people WHERE id = ?1", params![source_id])?;

        let row = person_row(&tx, target_id)?;
        tx.commit()?;
        row.ok_or_else(|| FacesDbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    // ── Suggestion queue (faces::suggest) ──────────────────────

    /// Every assigned, non-ignored face's embedding with whether its person
    /// is named and whether the face is confirmed: what
    /// `SuggestionIndex::build` folds into centroids. A callback rather
    /// than a `Vec`, so 75k embeddings never sit decoded at once.
    pub fn for_each_assigned_embedding(
        &self,
        mut f: impl FnMut(i64, bool, bool, &[f32; 128]),
    ) -> rusqlite::Result<()> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT f.person_id, p.name IS NOT NULL, f.confirmed, f.embedding
             FROM faces f JOIN people p ON p.id = f.person_id
             WHERE f.ignored = 0 AND f.manual = 0",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: i64 = row.get(0)?;
            let named: bool = row.get(1)?;
            let confirmed: bool = row.get(2)?;
            let blob: Vec<u8> = row.get(3)?;
            let e = blob_to_embedding(&blob);
            if !is_zero_embedding(&e) {
                f(pid, named, confirmed, &e);
            }
        }
        Ok(())
    }

    /// One named person's anchor centroid on the same terms as
    /// `SuggestionIndex::build`: confirmed, non-ignored faces, falling back
    /// to every non-ignored face when none is confirmed. `None` for a
    /// person with no faces (or no such person) -- the index drops them.
    pub fn named_person_centroid(&self, person_id: i64) -> rusqlite::Result<Option<[f32; 128]>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT embedding, confirmed FROM faces WHERE person_id = ?1 AND ignored = 0 AND manual = 0",
        )?;
        let mut sum_confirmed = [0f32; 128];
        let mut n_confirmed = 0usize;
        let mut sum_all = [0f32; 128];
        let mut n_all = 0usize;
        let mut rows = stmt.query(params![person_id])?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            let confirmed: bool = row.get(1)?;
            let e = blob_to_embedding(&blob);
            if is_zero_embedding(&e) {
                continue;
            }
            for (s, x) in sum_all.iter_mut().zip(e.iter()) {
                *s += x;
            }
            n_all += 1;
            if confirmed {
                for (s, x) in sum_confirmed.iter_mut().zip(e.iter()) {
                    *s += x;
                }
                n_confirmed += 1;
            }
        }
        Ok(if n_confirmed > 0 {
            Some(super::suggest::normalise(sum_confirmed))
        } else if n_all > 0 {
            Some(super::suggest::normalise(sum_all))
        } else {
            None
        })
    }

    /// Accepts "cluster `cluster_id` is `person_id`": every face of the
    /// cluster repoints to the person with `confirmed = 1` -- unlike
    /// `merge_people`, this is the user ruling on the cluster, the same
    /// ruling `name_person` records when a cluster gets a name -- and the
    /// cluster row is deleted, which cascades away its rejections. Errors
    /// (`NotFound`) unless `cluster_id` is an unnamed person and
    /// `person_id` a named one, so a stale suggestion can never fold two
    /// named people together or confirm faces into a nameless cluster.
    pub fn accept_suggestion(&self, cluster_id: i64, person_id: i64) -> Result<PersonRow, FacesDbError> {
        if cluster_id == person_id {
            return Err(FacesDbError::SameId);
        }
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let cluster_unnamed: bool = tx
            .query_row("SELECT name IS NULL FROM people WHERE id = ?1", params![cluster_id], |r| r.get(0))
            .optional()?
            .unwrap_or(false);
        let person_named: bool = tx
            .query_row("SELECT name IS NOT NULL FROM people WHERE id = ?1", params![person_id], |r| r.get(0))
            .optional()?
            .unwrap_or(false);
        if !cluster_unnamed || !person_named {
            return Err(FacesDbError::NotFound);
        }

        tx.execute(
            "UPDATE faces SET person_id = ?1, confirmed = 1 WHERE person_id = ?2",
            params![person_id, cluster_id],
        )?;
        tx.execute("DELETE FROM people WHERE id = ?1", params![cluster_id])?;

        let row = person_row(&tx, person_id)?;
        tx.commit()?;
        row.ok_or_else(|| FacesDbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    /// Records "cluster `cluster_id` is not `person_id`". Idempotent. The
    /// row goes away with either person (`ON DELETE CASCADE`), so an
    /// accepted or renamed-away cluster leaves nothing behind.
    pub fn reject_suggestion(&self, cluster_id: i64, person_id: i64) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO suggestion_rejections (cluster_id, person_id, rejected_at)
             VALUES (?1, ?2, ?3)",
            params![cluster_id, person_id, now_ms()],
        )?;
        Ok(())
    }

    /// Every rejected `(cluster_id, person_id)` pair.
    pub fn rejected_suggestions(&self) -> rusqlite::Result<HashSet<(i64, i64)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT cluster_id, person_id FROM suggestion_rejections")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        rows.collect()
    }

    /// True if `hash` already has a `face_scans` row at `model_ver`. Unlike
    /// `scanned_hashes`'s once-per-run snapshot, this is a live check: the
    /// face pass's per-run duplicate-content guard (two file rows with the
    /// same content can both be candidates when neither has a hash yet) uses
    /// it to tell whether some other worker already finished this hash
    /// earlier in the same run.
    pub fn is_scanned(&self, hash: &str, model_ver: i64) -> rusqlite::Result<bool> {
        let conn = self.lock();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM face_scans WHERE hash = ?1 AND model_ver = ?2",
            params![hash, model_ver],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    /// Counts for `faces_status`: scanned files at the current model version,
    /// total detected faces, and total people. `running` and `total` (JPEG
    /// files across online roots) come from the caller -- this file knows
    /// nothing about the main library DB.
    pub fn counts(&self, model_ver: i64) -> rusqlite::Result<(i64, i64, i64)> {
        let conn = self.lock();
        let scanned: i64 = conn.query_row(
            "SELECT COUNT(*) FROM face_scans WHERE model_ver = ?1",
            params![model_ver],
            |r| r.get(0),
        )?;
        let faces: i64 = conn.query_row("SELECT COUNT(*) FROM faces", [], |r| r.get(0))?;
        let people: i64 = conn.query_row(
            "SELECT COUNT(*) FROM people p WHERE EXISTS (SELECT 1 FROM faces f WHERE f.person_id = p.id)",
            [],
            |r| r.get(0),
        )?;
        Ok((scanned, faces, people))
    }

    // ── Additions ──────────────────

    /// The hash a face belongs to. Used by the persister after
    /// `move_face`/`confirm_faces`/`ignore_faces`, which get an id back from
    /// their own SQL and need the hash to know which sidecar to touch.
    pub fn face_hash(&self, face_id: i64) -> rusqlite::Result<Option<String>> {
        let conn = self.lock();
        conn.query_row("SELECT hash FROM faces WHERE id = ?1", params![face_id], |r| r.get(0)).optional()
    }

    /// `face_hash` in bulk, for resolving a whole People grid at once. Face
    /// ids with no row are absent from the map. Chunked at 500 per query to
    /// stay under SQLite's default bound-parameter limit.
    pub fn face_hashes(&self, face_ids: &[i64]) -> rusqlite::Result<HashMap<i64, String>> {
        let conn = self.lock();
        let mut found = HashMap::new();
        for chunk in face_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let mut stmt =
                conn.prepare(&format!("SELECT id, hash FROM faces WHERE id IN ({placeholders})"))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, hash) = row?;
                found.insert(id, hash);
            }
        }
        Ok(found)
    }

    /// Remembers the path the pass last read `hash` at. A hint for the
    /// reverse lookup (hash to file after a library wipe), not identity: the
    /// hash stays the key. Kept separate from `record_scan` so its many
    /// callers are untouched.
    pub fn touch_scan_path(&self, hash: &str, path: &str) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute("UPDATE face_scans SET last_path = ?2 WHERE hash = ?1", params![hash, path])?;
        Ok(())
    }

    /// Hash to last-seen path, for the hashes that have one. Hashes with no
    /// scan row, or a scan row never touched, are absent. Chunked at 500
    /// per query like `face_hashes`.
    pub fn scan_paths(&self, hashes: &[String]) -> rusqlite::Result<HashMap<String, String>> {
        let conn = self.lock();
        let mut found = HashMap::new();
        for chunk in hashes.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let mut stmt = conn.prepare(&format!(
                "SELECT hash, last_path FROM face_scans WHERE last_path IS NOT NULL AND hash IN ({placeholders})"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (hash, path) = row?;
                found.insert(hash, path);
            }
        }
        Ok(found)
    }

    /// Finds an existing person by name or creates one. Used by
    /// `faces::seed::apply_tags` to resolve a sidecar tag's name to a
    /// `people` row. Tries the trimmed, case-insensitive exact match first
    /// (the same rule `name_person`'s merge uses), then a token-set match, so
    /// `Doe_Jane` adopts an existing `Jane Doe`. The sidecar text is never
    /// rewritten.
    pub fn find_or_create_person(&self, name: &str) -> rusqlite::Result<i64> {
        let trimmed = name.trim();
        let conn = self.lock();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM people WHERE name IS NOT NULL AND name = ?1 COLLATE NOCASE",
                params![trimmed],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let tokens = name_tokens(trimmed);
        if !tokens.is_empty() {
            let mut stmt = conn.prepare("SELECT id, name FROM people WHERE name IS NOT NULL ORDER BY id")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, existing_name) = row?;
                if name_tokens(&existing_name) == tokens {
                    return Ok(id);
                }
            }
        }
        conn.execute(
            "INSERT INTO people (name, created_at) VALUES (?1, ?2)",
            params![trimmed, now_ms()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// True if `hash` has any `face_scans` row, at any `model_ver`. A tag on
    /// a hash with no row is pending: the pass has not reached it, so there
    /// is nothing to judge it against yet.
    pub fn has_any_scan(&self, hash: &str) -> rusqlite::Result<bool> {
        let conn = self.lock();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM face_scans WHERE hash = ?1", params![hash], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// Adds a manual face: a rectangle and a name with no detection behind
    /// it, confirmed from the start. `idx` goes past the hash's highest so it
    /// never collides with a detection. `embedding` is all zeros when no
    /// image or engine was at hand. Needs the hash's `face_scans` row (the
    /// foreign key).
    pub fn insert_manual_face(
        &self,
        hash: &str,
        rect: [f32; 4],
        kps: &[[f32; 2]; 5],
        embedding: &[f32; 128],
        person_id: i64,
    ) -> rusqlite::Result<i64> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let idx: i64 = tx.query_row("SELECT COALESCE(MAX(idx), -1) + 1 FROM faces WHERE hash = ?1", params![hash], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO faces (hash, idx, l, t, r, b, score, kps, embedding, person_id, confirmed, ignored, manual)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0.0, ?7, ?8, ?9, 1, 0, 1)",
            params![
                hash,
                idx,
                rect[0] as f64,
                rect[1] as f64,
                rect[2] as f64,
                rect[3] as f64,
                encode_f32_blob(&flatten_kps(kps)),
                encode_f32_blob(embedding),
                person_id,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Sets a face's `person_id` and marks it confirmed: unlike a clustering
    /// assignment, a sidecar tag or Picasa import is treated as
    /// user-confirmed truth, not a suggestion. Deletes the face's previous
    /// person if that leaves it with no faces, same rule as `move_face`,
    /// returning the deleted id for a live pass to drop its centroid.
    pub fn set_face_person_confirmed(&self, face_id: i64, person_id: i64) -> rusqlite::Result<Option<i64>> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let old_person: Option<i64> = tx
            .query_row("SELECT person_id FROM faces WHERE id = ?1", params![face_id], |r| r.get(0))
            .optional()?
            .flatten();

        tx.execute(
            "UPDATE faces SET person_id = ?1, confirmed = 1, ignored = 0 WHERE id = ?2",
            params![person_id, face_id],
        )?;

        let deleted = match old_person {
            Some(old) if old != person_id => {
                let emptied = delete_person_if_empty(&tx, old)?;
                if emptied { Some(old) } else { None }
            }
            _ => None,
        };

        tx.commit()?;
        Ok(deleted)
    }

    /// Re-clusters unnamed faces from scratch against the people the user has
    /// actually confirmed. Anchors are the centroid of each *named* person's
    /// *confirmed* faces only -- an unconfirmed suggestion under a named
    /// person is not trusted evidence of what that person looks like, and
    /// this call is precisely the "some of these suggestions were wrong"
    /// recovery path. Every non-ignored, non-confirmed face is detached and
    /// re-assigned incrementally at `join_threshold` (the same rule
    /// `faces::pass` applies to each new face), then any unnamed person left
    /// with no faces by the detach is deleted. A named person is never
    /// deleted here, even if it ends up with none, so the name survives for
    /// the next scan or import to re-attach to.
    pub fn recluster_unnamed(&self, join_threshold: f32) -> rusqlite::Result<ReclusterResult> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;

        let people_before = count_people_with_faces(&tx)?;

        // Anchors: one centroid per named person, seeded from confirmed,
        // non-ignored faces only.
        let mut anchor_embeddings: HashMap<i64, Vec<[f32; 128]>> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT f.person_id, f.embedding FROM faces f
                 JOIN people p ON p.id = f.person_id
                 WHERE p.name IS NOT NULL AND f.confirmed = 1 AND f.ignored = 0 AND f.manual = 0",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let pid: i64 = row.get(0)?;
                let blob: Vec<u8> = row.get(1)?;
                let e = blob_to_embedding(&blob);
                if !is_zero_embedding(&e) {
                    anchor_embeddings.entry(pid).or_default().push(e);
                }
            }
        }
        let mut centroids: Vec<Centroid> = Vec::with_capacity(anchor_embeddings.len());
        for (pid, embeddings) in anchor_embeddings {
            let mut iter = embeddings.into_iter();
            if let Some(first) = iter.next() {
                let mut c = Centroid::new(pid, first);
                for e in iter {
                    c.add(&e);
                }
                centroids.push(c);
            }
        }

        // Detach every non-ignored, non-confirmed face -- these are exactly
        // the rows this call is entitled to move.
        let detached: Vec<(i64, [f32; 128], Option<i64>)> = {
            let mut stmt =
                tx.prepare("SELECT id, embedding, person_id FROM faces WHERE confirmed = 0 AND ignored = 0")?;
            let rows = stmt.query_map([], |r| {
                let id: i64 = r.get(0)?;
                let blob: Vec<u8> = r.get(1)?;
                let person_id: Option<i64> = r.get(2)?;
                Ok((id, blob, person_id))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, blob, person_id) = row?;
                out.push((id, blob_to_embedding(&blob), person_id));
            }
            out
        };

        let old_people: HashSet<i64> = detached.iter().filter_map(|(_, _, pid)| *pid).collect();
        tx.execute("UPDATE faces SET person_id = NULL WHERE confirmed = 0 AND ignored = 0", [])?;
        for pid in old_people {
            delete_unnamed_person_if_empty(&tx, pid)?;
        }

        // Re-assign incrementally, same rule `faces::pass::process_one` uses
        // per new face -- every reassignment lands as a fresh suggestion
        // (confirmed = 0), whether it joined a named anchor, an unnamed
        // cluster formed earlier in this same loop, or started a new one.
        for (face_id, embedding, _old_person_id) in &detached {
            let best = centroids
                .iter()
                .map(|c| (c.person_id, cluster::cosine(&c.mean(), embedding)))
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
            let person_id = match best {
                Some((pid, sim)) if sim >= join_threshold => pid,
                _ => create_person_tx(&tx)?,
            };
            tx.execute(
                "UPDATE faces SET person_id = ?1, confirmed = 0 WHERE id = ?2",
                params![person_id, face_id],
            )?;
            match centroids.iter_mut().find(|c| c.person_id == person_id) {
                Some(c) => c.add(embedding),
                None => centroids.push(Centroid::new(person_id, *embedding)),
            }
        }

        let people_after = count_people_with_faces(&tx)?;
        tx.commit()?;
        Ok(ReclusterResult { reassigned: detached.len() as i64, people_before, people_after })
    }
}

/// The windowed half of `unnamed_clusters`: up to `faces_per_cluster` best
/// faces (score desc) for every cluster in `clusters`, one `row_number()`
/// query however many clusters there are.
fn attach_preview_faces(
    conn: &Connection,
    clusters: &mut [ClusterPreview],
    faces_per_cluster: i64,
) -> rusqlite::Result<()> {
    if clusters.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = clusters.iter().map(|c| c.id).collect();
    let cap_idx = ids.len() + 1;
    let mut stmt = conn.prepare(&format!(
        "SELECT id, hash, l, t, r, b, score, person_id, name, confirmed, manual FROM (
            SELECT f.id, f.hash, f.l, f.t, f.r, f.b, f.score, f.person_id, p.name, f.confirmed, f.manual,
                   row_number() OVER (PARTITION BY f.person_id ORDER BY f.score DESC) AS rn
            FROM faces f LEFT JOIN people p ON p.id = f.person_id
            WHERE f.person_id IN ({})
         ) WHERE rn <= ?{cap_idx}
         ORDER BY person_id, rn",
        placeholders(ids.len())
    ))?;
    let mut args: Vec<i64> = ids.clone();
    args.push(faces_per_cluster);
    let faces = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_to_raw_face)?;
    let mut by_id: HashMap<i64, usize> = HashMap::new();
    for (i, c) in clusters.iter().enumerate() {
        by_id.insert(c.id, i);
    }
    for face in faces {
        let face = face?;
        if let Some(&i) = face.person_id.and_then(|pid| by_id.get(&pid)) {
            clusters[i].faces.push(face);
        }
    }
    Ok(())
}

fn placeholders(n: usize) -> String {
    (1..=n).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ")
}

fn person_row(conn: &Connection, person_id: i64) -> rusqlite::Result<Option<PersonRow>> {
    conn.query_row(
        "SELECT p.id, p.name,
            (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id) AS face_count,
            (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id AND f.confirmed = 0) AS suggested_count,
            (SELECT f.id FROM faces f WHERE f.person_id = p.id ORDER BY f.score DESC LIMIT 1) AS cover_face_id
         FROM people p WHERE p.id = ?1",
        params![person_id],
        |r| {
            let name: Option<String> = r.get(1)?;
            let suggested_count: i64 = if name.is_some() { r.get(3)? } else { 0 };
            Ok(PersonRow {
                id: r.get(0)?,
                name,
                face_count: r.get(2)?,
                suggested_count,
                queued_count: 0,
                cover_face_id: r.get(4)?,
            })
        },
    )
    .optional()
}

/// Deletes `person_id` if it now has zero faces ("People left with no faces
/// are deleted"). Returns whether it was deleted.
fn delete_person_if_empty(conn: &Connection, person_id: i64) -> rusqlite::Result<bool> {
    let count: i64 =
        conn.query_row("SELECT COUNT(*) FROM faces WHERE person_id = ?1", params![person_id], |r| r.get(0))?;
    if count == 0 {
        conn.execute("DELETE FROM people WHERE id = ?1", params![person_id])?;
    }
    Ok(count == 0)
}

/// Like [`delete_person_if_empty`], but only ever deletes an *unnamed* person
/// (`name IS NULL`). Used by `recluster_unnamed`, which must never delete a
/// named person just because it has no faces right now -- the name is meant
/// to survive for the next scan or import to re-attach to.
fn delete_unnamed_person_if_empty(conn: &Connection, person_id: i64) -> rusqlite::Result<()> {
    let count: i64 =
        conn.query_row("SELECT COUNT(*) FROM faces WHERE person_id = ?1", params![person_id], |r| r.get(0))?;
    if count == 0 {
        conn.execute("DELETE FROM people WHERE id = ?1 AND name IS NULL", params![person_id])?;
    }
    Ok(())
}

/// Count of people with at least one face -- the `people_before`/
/// `people_after` figures `recluster_unnamed` reports.
fn count_people_with_faces(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM people p WHERE EXISTS (SELECT 1 FROM faces f WHERE f.person_id = p.id)",
        [],
        |r| r.get(0),
    )
}

/// Creates a new unnamed person within an existing transaction -- the
/// `recluster_unnamed` counterpart to [`FacesDb::create_person`], which
/// opens (and commits) its own lock/transaction and so can't be called
/// from inside another one.
fn create_person_tx(tx: &rusqlite::Transaction) -> rusqlite::Result<i64> {
    tx.execute("INSERT INTO people (name, created_at) VALUES (NULL, ?1)", params![now_ms()])?;
    Ok(tx.last_insert_rowid())
}

/// Looks up `person_id` in `substitutions` first, then in `people` itself;
/// creates a fresh unnamed person and records the substitution if it's in
/// neither (see [`RecordScanResult`]).
fn resolve_person_id(
    tx: &rusqlite::Transaction,
    person_id: i64,
    substitutions: &mut HashMap<i64, i64>,
) -> rusqlite::Result<i64> {
    if let Some(&substituted) = substitutions.get(&person_id) {
        return Ok(substituted);
    }
    let exists: bool = tx
        .query_row("SELECT 1 FROM people WHERE id = ?1", params![person_id], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if exists {
        return Ok(person_id);
    }
    tx.execute("INSERT INTO people (name, created_at) VALUES (NULL, ?1)", params![now_ms()])?;
    let fresh = tx.last_insert_rowid();
    substitutions.insert(person_id, fresh);
    Ok(fresh)
}

impl FacesDb {
    /// How many manual faces there are and how many photos carry one, for the
    /// review list. A manual face is counted, shown and searched like any
    /// other, but it is the one kind of face whose embedding steers nothing:
    /// no centroid, anchor or suggestion reads it. The detector missed these
    /// faces for a reason (small, blurred, side-on), and they are embedded
    /// through a frontal template, so they are the worst embeddings in the
    /// library and `confirmed = 1` would otherwise put them straight into a
    /// named person's anchor. The embedding is still stored, so re-admitting
    /// them is one condition per query once a measurement says they help.
    pub fn manual_faces_summary(&self) -> rusqlite::Result<ManualFacesSummary> {
        let conn = self.lock();
        conn.query_row("SELECT COUNT(*), COUNT(DISTINCT hash) FROM faces WHERE manual = 1", [], |r| {
            Ok(ManualFacesSummary { total: r.get(0)?, files: r.get(1)? })
        })
    }

    /// One page of manual faces, newest first.
    pub fn list_manual_faces(&self, offset: i64, limit: i64) -> rusqlite::Result<Vec<RawFaceRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT f.id, f.hash, f.l, f.t, f.r, f.b, f.score, f.person_id, p.name, f.confirmed, f.manual
             FROM faces f LEFT JOIN people p ON p.id = f.person_id
             WHERE f.manual = 1 ORDER BY f.id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit, offset.max(0)], row_to_raw_face)?;
        rows.collect()
    }

    #[cfg(test)]
    pub(crate) fn embedding_of(&self, face_id: i64) -> rusqlite::Result<[f32; 128]> {
        let conn = self.lock();
        let blob: Vec<u8> = conn.query_row("SELECT embedding FROM faces WHERE id = ?1", params![face_id], |r| r.get(0))?;
        Ok(blob_to_embedding(&blob))
    }
}

/// Totals for the manual-faces review list.
#[derive(Debug, Clone, Serialize)]
pub struct ManualFacesSummary {
    pub total: i64,
    pub files: i64,
}

fn query_raw_faces(conn: &Connection, where_clause: &str, arg: i64) -> rusqlite::Result<Vec<RawFaceRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT f.id, f.hash, f.l, f.t, f.r, f.b, f.score, f.person_id, p.name, f.confirmed, f.manual
         FROM faces f LEFT JOIN people p ON p.id = f.person_id
         {where_clause}"
    ))?;
    let rows = stmt.query_map(params![arg], row_to_raw_face)?;
    rows.collect()
}

fn row_to_raw_face(r: &rusqlite::Row) -> rusqlite::Result<RawFaceRow> {
    Ok(RawFaceRow {
        id: r.get(0)?,
        hash: r.get(1)?,
        rect: [r.get::<_, f64>(2)? as f32, r.get::<_, f64>(3)? as f32, r.get::<_, f64>(4)? as f32, r.get::<_, f64>(5)? as f32],
        score: r.get::<_, f64>(6)? as f32,
        person_id: r.get(7)?,
        person_name: r.get(8)?,
        confirmed: r.get::<_, i64>(9)? != 0,
        manual: r.get::<_, i64>(10)? != 0,
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn embedding(seed: f32) -> [f32; 128] {
        let mut v = [0f32; 128];
        v[0] = seed;
        v[1] = 1.0;
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in v.iter_mut() {
            *x /= norm;
        }
        v
    }

    fn one_face(person_id: i64, score: f32) -> NewFace {
        NewFace {
            rect: [0.1, 0.1, 0.5, 0.5],
            score,
            kps: [[0.2, 0.2]; 5],
            embedding: embedding(score),
            person_id,
        }
    }

    #[test]
    fn scan_paths_returns_only_touched_hashes() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.9)]).unwrap();
        db.record_scan("hash2", MODEL_VER, 640, 480, &[]).unwrap();
        db.touch_scan_path("hash1", "/mnt/a/x.jpg").unwrap();

        let wanted = vec!["hash1".to_string(), "hash2".to_string(), "nope".to_string()];
        let found = db.scan_paths(&wanted).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found.get("hash1").map(String::as_str), Some("/mnt/a/x.jpg"));
    }

    #[test]
    fn record_scan_then_person_faces_round_trips() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let ids = db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.95)]).unwrap().face_ids;
        assert_eq!(ids.len(), 1);

        let faces = db.person_faces(pid).unwrap();
        assert_eq!(faces.len(), 1);
        assert_eq!(faces[0].id, ids[0]);
        assert_eq!(faces[0].hash, "hash1");
        assert!((faces[0].score - 0.95).abs() < 1e-6);
        assert!(!faces[0].confirmed);
    }

    #[test]
    fn face_hashes_maps_ids_to_hashes() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let first = db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.9)]).unwrap().face_ids;
        // Two faces in one photo: both ids map to the same hash, which is what
        // lets face_files collapse them to one stop in the viewer.
        let second = db
            .record_scan("hash2", MODEL_VER, 640, 480, &[one_face(pid, 0.8), one_face(pid, 0.7)])
            .unwrap()
            .face_ids;

        let ids = [first[0], second[0], second[1], 99999];
        let hashes = db.face_hashes(&ids).unwrap();

        assert_eq!(hashes.len(), 3, "an id with no face row is absent");
        assert_eq!(hashes[&first[0]], "hash1");
        assert_eq!(hashes[&second[0]], "hash2");
        assert_eq!(hashes[&second[1]], "hash2");
    }

    #[test]
    fn scanned_hashes_reflects_model_ver() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.9)]).unwrap();
        let scanned = db.scanned_hashes(MODEL_VER).unwrap();
        assert!(scanned.contains("hash1"));
        assert!(db.scanned_hashes(MODEL_VER + 1).unwrap().is_empty());
    }

    #[test]
    fn rescan_replaces_faces_for_the_same_hash() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.9), one_face(pid, 0.8)]).unwrap();
        assert_eq!(db.person_faces(pid).unwrap().len(), 2);

        // Rescanning the same hash (e.g. a bumped model_ver) replaces its
        // faces wholesale via the face_scans cascade.
        db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.7)]).unwrap();
        assert_eq!(db.person_faces(pid).unwrap().len(), 1);
    }

    #[test]
    fn record_scan_deletes_a_person_left_empty_by_the_rescan_cascade() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("hash1", MODEL_VER, 640, 480, &[one_face(pid, 0.9)]).unwrap();
        assert_eq!(db.list_people().unwrap().len(), 1);

        // Rescanning the same hash with zero faces (e.g. a bumped
        // model_ver that now detects nothing) cascades away pid's only
        // face; pid must not linger as an empty row.
        db.record_scan("hash1", MODEL_VER, 640, 480, &[]).unwrap();
        assert!(db.list_people().unwrap().is_empty());
    }

    #[test]
    fn record_scan_substitutes_a_person_deleted_after_clustering_assigned_it() {
        let db = FacesDb::open_in_memory().unwrap();
        let stale_pid = db.create_person().unwrap();
        let ids = db.record_scan("h0", MODEL_VER, 1, 1, &[one_face(stale_pid, 0.9)]).unwrap().face_ids;
        // Emptying and deleting stale_pid stands in for a pass's in-memory
        // centroid outliving the person a concurrent command just deleted
        // (name_person merge / move_face / ignore_faces).
        db.ignore_faces(&ids).unwrap();
        assert!(db.person_faces(stale_pid).unwrap().is_empty());
        assert!(!db.list_people().unwrap().iter().any(|p| p.id == stale_pid));

        // The face pass would otherwise still hand this deleted id to
        // record_scan (its in-memory centroid was built before the delete
        // above); this must substitute a person that actually exists
        // rather than fail the person_id foreign key and roll back "h1"'s
        // whole detection.
        let result = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(stale_pid, 0.8)]).unwrap();
        assert_eq!(result.substitutions.len(), 1);
        let fresh_pid = result.substitutions[&stale_pid];

        let faces = db.person_faces(fresh_pid).unwrap();
        assert_eq!(faces.len(), 1);
        assert_eq!(faces[0].hash, "h1");
    }

    #[test]
    fn list_people_orders_named_before_unnamed_and_excludes_empty() {
        let db = FacesDb::open_in_memory().unwrap();
        let alice = db.create_person().unwrap();
        let bob = db.create_person().unwrap();
        let unnamed = db.create_person().unwrap();
        let empty = db.create_person().unwrap();

        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(alice, 0.9)]).unwrap();
        db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(bob, 0.9)]).unwrap();
        db.record_scan("h3", MODEL_VER, 1, 1, &[one_face(unnamed, 0.9), one_face(unnamed, 0.8)]).unwrap();
        // `empty` gets no faces at all -- must not appear in the list.
        let _ = empty;

        db.name_person(bob, "Bob").unwrap();
        db.name_person(alice, "Alice").unwrap();

        let people = db.list_people().unwrap();
        let names: Vec<Option<String>> = people.iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, vec![Some("Alice".to_string()), Some("Bob".to_string()), None]);
        assert!(!people.iter().any(|p| p.id == empty));
    }

    #[test]
    fn name_person_rejects_empty_name() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap();
        let err = db.name_person(pid, "   ").unwrap_err();
        assert!(matches!(err, FacesDbError::EmptyName));
    }

    #[test]
    fn name_person_merges_on_case_insensitive_collision() {
        let db = FacesDb::open_in_memory().unwrap();
        let a = db.create_person().unwrap();
        let b = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(a, 0.9)]).unwrap();
        db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(b, 0.9)]).unwrap();

        db.name_person(a, "Grandma").unwrap();
        let survivor = db.name_person(b, "grandma").unwrap();

        assert_eq!(survivor.id, a);
        assert_eq!(survivor.face_count, 2, "both faces should now belong to the survivor");
        // The merged-away person is gone.
        assert!(db.person_faces(b).unwrap().is_empty());
        let people = db.list_people().unwrap();
        assert_eq!(people.len(), 1);
    }

    #[test]
    fn name_person_confirms_the_cluster_it_names() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap();
        db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(pid, 0.8)]).unwrap();

        let named = db.name_person(pid, "Grandma").unwrap();

        assert_eq!(named.suggested_count, 0, "naming a cluster is the ruling on it");
        assert!(db.person_faces(pid).unwrap().iter().all(|f| f.confirmed));
    }

    #[test]
    fn name_person_merge_confirms_the_arriving_faces_only() {
        let db = FacesDb::open_in_memory().unwrap();

        // Grandma is established, and the pass has since put one more face in
        // her pool: a suggestion she is still carrying.
        let target = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(target, 0.9)]).unwrap();
        db.name_person(target, "Grandma").unwrap();
        let pending =
            db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(target, 0.8)]).unwrap().face_ids;

        // An unnamed cluster the user now names "grandma", which merges.
        let cluster = db.create_person().unwrap();
        let arriving =
            db.record_scan("h3", MODEL_VER, 1, 1, &[one_face(cluster, 0.9)]).unwrap().face_ids;

        let survivor = db.name_person(cluster, "grandma").unwrap();
        assert_eq!(survivor.id, target);

        let faces = db.person_faces(target).unwrap();
        let confirmed = |id: i64| faces.iter().find(|f| f.id == id).unwrap().confirmed;
        assert!(confirmed(arriving[0]), "the named cluster's faces arrive decided");
        assert!(!confirmed(pending[0]), "the target's own suggestion is untouched");
        assert_eq!(survivor.suggested_count, 1);
    }

    #[test]
    fn renaming_a_named_person_leaves_confirmed_alone() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap();
        db.name_person(pid, "Gran").unwrap();
        // The pass suggests another face for her after the name went on.
        db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(pid, 0.8)]).unwrap();

        // A rename is not a ruling on the suggestions sitting in the pool.
        let renamed = db.name_person(pid, "Grandma").unwrap();
        assert_eq!(renamed.suggested_count, 1);
    }

    #[test]
    fn move_face_to_null_creates_a_new_person_and_confirms() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap().face_ids;

        db.move_face(ids[0], None).unwrap();

        // The old person had exactly one face, now moved away -- it should
        // be deleted.
        assert!(db.person_faces(pid).unwrap().is_empty());
        let people = db.list_people().unwrap();
        assert_eq!(people.len(), 1);
        assert_ne!(people[0].id, pid);
        let moved = db.person_faces(people[0].id).unwrap();
        assert!(moved[0].confirmed);
    }

    #[test]
    fn name_face_moves_only_that_face_to_a_new_named_person() {
        let db = FacesDb::open_in_memory().unwrap();
        let cluster = db.create_person().unwrap();
        let ids = db
            .record_scan("h1", MODEL_VER, 1, 1, &[one_face(cluster, 0.9), one_face(cluster, 0.8), one_face(cluster, 0.7)])
            .unwrap()
            .face_ids;

        let (person, deleted) = db.name_face(ids[0], "Person_A").unwrap();

        assert_eq!(person.name.as_deref(), Some("Person_A"));
        assert_ne!(person.id, cluster);
        assert_eq!(deleted, None);
        let moved = db.person_faces(person.id).unwrap();
        assert_eq!(moved.len(), 1);
        assert!(moved[0].confirmed);
        // The rest of the cluster keeps no name and stays unconfirmed.
        let rest = db.person_faces(cluster).unwrap();
        assert_eq!(rest.len(), 2);
        assert!(rest.iter().all(|f| !f.confirmed));
        let people = db.list_people().unwrap();
        assert!(people.iter().any(|p| p.id == cluster && p.name.is_none()));
    }

    #[test]
    fn name_face_joins_an_existing_person_case_insensitively() {
        let db = FacesDb::open_in_memory().unwrap();
        let named = db.find_or_create_person("Person_A").unwrap();
        let cluster = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(named, 0.9)]).unwrap();
        let ids = db
            .record_scan("h2", MODEL_VER, 1, 1, &[one_face(cluster, 0.9), one_face(cluster, 0.8)])
            .unwrap()
            .face_ids;

        let (person, _) = db.name_face(ids[1], "person_a").unwrap();

        assert_eq!(person.id, named);
        assert_eq!(db.person_faces(named).unwrap().len(), 2);
        assert_eq!(db.person_faces(cluster).unwrap().len(), 1);
    }

    #[test]
    fn name_face_deletes_the_old_person_it_empties() {
        let db = FacesDb::open_in_memory().unwrap();
        let cluster = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(cluster, 0.9)]).unwrap().face_ids;

        let (_, deleted) = db.name_face(ids[0], "Person_A").unwrap();

        assert_eq!(deleted, Some(cluster));
        assert!(db.list_people().unwrap().iter().all(|p| p.id != cluster));
    }

    #[test]
    fn name_face_rejects_an_empty_name() {
        let db = FacesDb::open_in_memory().unwrap();
        let cluster = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(cluster, 0.9)]).unwrap().face_ids;

        assert!(matches!(db.name_face(ids[0], "  "), Err(FacesDbError::EmptyName)));
        assert_eq!(db.person_faces(cluster).unwrap().len(), 1);
    }

    #[test]
    fn ignore_faces_clears_person_and_cleans_up_empty_person() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap().face_ids;

        db.ignore_faces(&ids).unwrap();

        assert!(db.list_people().unwrap().is_empty());
        assert!(db.person_faces(pid).unwrap().is_empty());
    }

    /// Deleting a scan takes its faces with it and deletes a person left with
    /// none; a person with faces elsewhere stays.
    #[test]
    fn delete_scans_removes_faces_and_empty_people() {
        let db = FacesDb::open_in_memory().unwrap();
        let gone = db.create_person().unwrap();
        let kept = db.create_person().unwrap();
        db.record_scan("stock", MODEL_VER, 1, 1, &[one_face(gone, 0.9), one_face(kept, 0.8)]).unwrap();
        db.record_scan("family", MODEL_VER, 1, 1, &[one_face(kept, 0.9)]).unwrap();

        let (removed, deleted) = db.delete_scans(&["stock".to_string()]).unwrap();

        assert_eq!(removed, 1);
        assert_eq!(deleted, vec![gone]);
        assert!(!db.is_scanned("stock", MODEL_VER).unwrap());
        assert_eq!(db.person_faces(kept).unwrap().len(), 1);
        assert_eq!(db.delete_scans(&[]).unwrap(), (0, vec![]));
    }

    // ── delete_person, merge_people ─────────────────────────────

    #[test]
    fn delete_person_repoints_faces_to_a_fresh_unnamed_unconfirmed_person() {
        let db = FacesDb::open_in_memory().unwrap();
        let person_a = db.find_or_create_person("Person_A").unwrap();
        let ids = db
            .record_scan("h1", MODEL_VER, 1, 1, &[one_face(person_a, 0.9), one_face(person_a, 0.8)])
            .unwrap()
            .face_ids;
        db.confirm_faces(&ids).unwrap();

        let new_person = db.delete_person(person_a).unwrap();

        assert_ne!(new_person, person_a);
        assert!(db.person_faces(person_a).unwrap().is_empty(), "the old person row is gone");
        assert!(!db.list_people().unwrap().iter().any(|p| p.id == person_a));

        let faces = db.person_faces(new_person).unwrap();
        assert_eq!(faces.len(), 2, "the cluster stays together under the new person");
        assert!(faces.iter().all(|f| !f.confirmed), "faces go back to being suggestions");
        assert!(faces.iter().all(|f| f.person_name.is_none()));
    }

    #[test]
    fn merge_people_repoints_faces_and_deletes_the_source() {
        let db = FacesDb::open_in_memory().unwrap();
        let person_a = db.find_or_create_person("Person_A").unwrap();
        let person_b = db.find_or_create_person("Person_B").unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(person_a, 0.9)]).unwrap();
        let b_ids = db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(person_b, 0.8)]).unwrap().face_ids;
        db.confirm_faces(&b_ids).unwrap();

        let survivor = db.merge_people(person_b, person_a).unwrap();

        assert_eq!(survivor.id, person_a);
        assert_eq!(survivor.name.as_deref(), Some("Person_A"));
        assert_eq!(survivor.face_count, 2, "both faces now belong to the target");
        assert!(!db.list_people().unwrap().iter().any(|p| p.id == person_b), "the source is deleted");

        // confirmed is left as-is, unlike delete_person's reset.
        let faces = db.person_faces(person_a).unwrap();
        let moved = faces.iter().find(|f| f.hash == "h2").unwrap();
        assert!(moved.confirmed, "merge_people must not touch the confirmed flag");
    }

    #[test]
    fn merge_people_rejects_equal_ids() {
        let db = FacesDb::open_in_memory().unwrap();
        let person_a = db.find_or_create_person("Person_A").unwrap();
        let err = db.merge_people(person_a, person_a).unwrap_err();
        assert!(matches!(err, FacesDbError::SameId));
    }

    #[test]
    fn merge_people_errors_when_either_id_is_missing() {
        let db = FacesDb::open_in_memory().unwrap();
        let person_a = db.find_or_create_person("Person_A").unwrap();
        assert!(matches!(db.merge_people(999999, person_a).unwrap_err(), FacesDbError::NotFound));
        assert!(matches!(db.merge_people(person_a, 999999).unwrap_err(), FacesDbError::NotFound));
    }

    #[test]
    fn accept_suggestion_confirms_into_the_person_and_drops_the_cluster() {
        let db = FacesDb::open_in_memory().unwrap();
        let person = db.find_or_create_person("Person_A").unwrap();
        let cluster = db.create_person().unwrap();
        let own = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(person, 0.9)]).unwrap().face_ids;
        db.confirm_faces(&own).unwrap();
        db.record_scan("h2", MODEL_VER, 1, 1, &[one_face(cluster, 0.8)]).unwrap();
        db.reject_suggestion(cluster, person).unwrap();
        assert_eq!(db.rejected_suggestions().unwrap().len(), 1);

        let row = db.accept_suggestion(cluster, person).unwrap();

        assert_eq!(row.id, person);
        assert_eq!(row.face_count, 2);
        assert_eq!(row.suggested_count, 0, "accepted faces are confirmed, not suggestions");
        assert!(db.person_faces(person).unwrap().iter().all(|f| f.confirmed));
        assert!(!db.list_people().unwrap().iter().any(|p| p.id == cluster), "the cluster is deleted");
        assert!(db.rejected_suggestions().unwrap().is_empty(), "its rejections cascade away");
    }

    #[test]
    fn accept_suggestion_refuses_a_named_cluster_or_an_unnamed_target() {
        let db = FacesDb::open_in_memory().unwrap();
        let person_a = db.find_or_create_person("Person_A").unwrap();
        let person_b = db.find_or_create_person("Person_B").unwrap();
        let cluster = db.create_person().unwrap();
        assert!(matches!(db.accept_suggestion(person_b, person_a).unwrap_err(), FacesDbError::NotFound));
        assert!(matches!(db.accept_suggestion(cluster, 999999).unwrap_err(), FacesDbError::NotFound));
        assert!(matches!(db.accept_suggestion(person_a, cluster).unwrap_err(), FacesDbError::NotFound));
        assert!(matches!(db.accept_suggestion(cluster, cluster).unwrap_err(), FacesDbError::SameId));
    }

    #[test]
    fn reject_suggestion_is_idempotent_and_read_back() {
        let db = FacesDb::open_in_memory().unwrap();
        let person = db.find_or_create_person("Person_A").unwrap();
        let cluster = db.create_person().unwrap();
        db.reject_suggestion(cluster, person).unwrap();
        db.reject_suggestion(cluster, person).unwrap();
        let rejected = db.rejected_suggestions().unwrap();
        assert_eq!(rejected.len(), 1);
        assert!(rejected.contains(&(cluster, person)));
    }

    #[test]
    fn named_person_centroid_prefers_confirmed_faces() {
        let db = FacesDb::open_in_memory().unwrap();
        let person = db.find_or_create_person("Person_A").unwrap();
        let ids = db
            .record_scan("h1", MODEL_VER, 1, 1, &[one_face(person, 0.9), one_face(person, 0.1)])
            .unwrap()
            .face_ids;
        // No confirmed face yet: the mean of both.
        let all = db.named_person_centroid(person).unwrap().unwrap();
        db.confirm_faces(&ids[..1]).unwrap();
        let confirmed_only = db.named_person_centroid(person).unwrap().unwrap();
        assert!((confirmed_only[0] - embedding(0.9)[0]).abs() < 1e-6);
        assert!((all[0] - confirmed_only[0]).abs() > 1e-3, "the unconfirmed face no longer counts");
        assert!(db.named_person_centroid(999999).unwrap().is_none());
    }

    #[test]
    fn confirm_faces_sets_the_flag() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap().face_ids;
        db.confirm_faces(&ids).unwrap();
        assert!(db.person_faces(pid).unwrap()[0].confirmed);
    }

    #[test]
    fn faces_for_hash_is_empty_when_never_scanned() {
        let db = FacesDb::open_in_memory().unwrap();
        assert!(db.faces_for_hash("nope").unwrap().is_empty());
    }

    #[test]
    fn person_embeddings_excludes_ignored_and_unassigned() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9), one_face(pid, 0.8)]).unwrap().face_ids;
        db.ignore_faces(&ids[..1]).unwrap();

        let embeddings = db.person_embeddings().unwrap();
        assert_eq!(embeddings.get(&pid).map(|v| v.len()), Some(1));
    }

    // ── face_hash, find_or_create_person, set_face_person_confirmed ──

    #[test]
    fn face_hash_returns_the_scanned_hash() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9)]).unwrap().face_ids;
        assert_eq!(db.face_hash(ids[0]).unwrap(), Some("h1".to_string()));
        assert_eq!(db.face_hash(999999).unwrap(), None);
    }

    #[test]
    fn name_tokens_ignores_case_order_underscores_and_blanks() {
        assert_eq!(name_tokens("Doe_Jane"), name_tokens("  jane   DOE "));
        assert_eq!(name_tokens("__a__b_"), vec!["a".to_string(), "b".to_string()]);
        assert!(name_tokens(" _ ").is_empty());
    }

    #[test]
    fn find_or_create_person_matches_on_token_set() {
        let db = FacesDb::open_in_memory().unwrap();
        let jane = db.find_or_create_person("Jane Doe").unwrap();
        assert_eq!(db.find_or_create_person("Doe_Jane").unwrap(), jane);
        assert_eq!(db.find_or_create_person("jane doe").unwrap(), jane);
        assert_ne!(db.find_or_create_person("Jane Roe").unwrap(), jane);
    }

    const KPS: [[f32; 2]; 5] = [[0.2, 0.2]; 5];

    #[test]
    fn is_zero_embedding_tells_zero_from_real() {
        assert!(is_zero_embedding(&[0f32; 128]));
        assert!(!is_zero_embedding(&embedding(0.5)));
    }

    #[test]
    fn manual_faces_take_the_next_idx_and_read_back_confirmed() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(unnamed, 0.9)]).unwrap();
        let jane = db.find_or_create_person("Jane Doe").unwrap();
        let id = db.insert_manual_face("h1", [0.5, 0.5, 0.9, 0.9], &KPS, &[0f32; 128], jane).unwrap();

        let faces = db.faces_for_hash("h1").unwrap();
        assert_eq!(faces.len(), 2);
        let manual = faces.iter().find(|f| f.id == id).unwrap();
        assert!(manual.confirmed);
        assert!(manual.manual);
        assert!(!faces.iter().find(|f| f.id != id).unwrap().manual);
        assert_eq!(manual.person_name.as_deref(), Some("Jane Doe"));
        let conn = db.lock();
        let (idx, flag): (i64, i64) =
            conn.query_row("SELECT idx, manual FROM faces WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((idx, flag), (1, 1));
    }

    #[test]
    fn zero_embedding_faces_stay_out_of_centroids() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(unnamed, 0.9)]).unwrap();
        let jane = db.find_or_create_person("Jane Doe").unwrap();
        db.insert_manual_face("h1", [0.5, 0.5, 0.9, 0.9], &KPS, &[0f32; 128], jane).unwrap();
        assert!(!db.person_embeddings().unwrap().contains_key(&jane));
        assert!(db.named_person_centroid(jane).unwrap().is_none());
        let mut seen = 0;
        db.for_each_assigned_embedding(|pid, _, _, _| {
            if pid == jane {
                seen += 1;
            }
        })
        .unwrap();
        assert_eq!(seen, 0);

        // A manual face with a real embedding is stored but steers nothing
        // either (see `manual_faces_summary`): no centroid, no anchor.
        let id = db.insert_manual_face("h1", [0.1, 0.1, 0.3, 0.3], &KPS, &embedding(0.7), jane).unwrap();
        assert!(!is_zero_embedding(&db.embedding_of(id).unwrap()));
        assert!(!db.person_embeddings().unwrap().contains_key(&jane));
        assert!(db.named_person_centroid(jane).unwrap().is_none());
        let mut seen = 0;
        db.for_each_assigned_embedding(|pid, _, _, _| {
            if pid == jane {
                seen += 1;
            }
        })
        .unwrap();
        assert_eq!(seen, 0);
        // With no anchor for the person, a recluster cannot pull the unnamed
        // detection in, even though its embedding is close to the manual one.
        db.recluster_unnamed(0.55).unwrap();
        let det = db.faces_for_hash("h1").unwrap().into_iter().find(|f| !f.manual).unwrap();
        assert_ne!(det.person_id, Some(jane), "a manual face anchors nothing");
        let det = det.id;

        // Confirming a detected face for the person gives it an anchor again.
        db.set_face_person_confirmed(det, jane).unwrap();
        assert!(db.named_person_centroid(jane).unwrap().is_some());
        assert_eq!(db.person_embeddings().unwrap().get(&jane).map(|v| v.len()), Some(1));
    }

    #[test]
    fn manual_faces_summary_and_page_newest_first() {
        let db = FacesDb::open_in_memory().unwrap();
        let s = db.manual_faces_summary().unwrap();
        assert_eq!((s.total, s.files), (0, 0));
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(unnamed, 0.9)]).unwrap();
        db.record_scan("h2", MODEL_VER, 1, 1, &[]).unwrap();
        let jane = db.find_or_create_person("Jane Doe").unwrap();
        let a = db.insert_manual_face("h1", [0.5, 0.5, 0.9, 0.9], &KPS, &[0f32; 128], jane).unwrap();
        let b = db.insert_manual_face("h2", [0.1, 0.1, 0.3, 0.3], &KPS, &[0f32; 128], jane).unwrap();
        let c = db.insert_manual_face("h2", [0.5, 0.5, 0.7, 0.7], &KPS, &[0f32; 128], jane).unwrap();
        let s = db.manual_faces_summary().unwrap();
        assert_eq!((s.total, s.files), (3, 2));
        let page = db.list_manual_faces(0, 2).unwrap();
        assert_eq!(page.iter().map(|f| f.id).collect::<Vec<_>>(), vec![c, b]);
        assert!(page.iter().all(|f| f.manual && f.person_name.as_deref() == Some("Jane Doe")));
        assert_eq!(db.list_manual_faces(2, 2).unwrap().iter().map(|f| f.id).collect::<Vec<_>>(), vec![a]);
        assert!(db.list_manual_faces(3, 2).unwrap().is_empty());
    }

    #[test]
    fn open_adds_the_manual_column_to_an_older_file() {
        let dir = std::env::temp_dir().join(format!("qicasa-faces-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("faces.db");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE face_scans (hash TEXT PRIMARY KEY, model_ver INTEGER NOT NULL, width INTEGER NOT NULL,
                   height INTEGER NOT NULL, n_faces INTEGER NOT NULL, scanned_at INTEGER NOT NULL);
                 CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, created_at INTEGER NOT NULL);
                 CREATE TABLE faces (id INTEGER PRIMARY KEY, hash TEXT NOT NULL REFERENCES face_scans(hash) ON DELETE CASCADE,
                   idx INTEGER NOT NULL, l REAL NOT NULL, t REAL NOT NULL, r REAL NOT NULL, b REAL NOT NULL,
                   score REAL NOT NULL, kps BLOB NOT NULL, embedding BLOB NOT NULL,
                   person_id INTEGER REFERENCES people(id) ON DELETE SET NULL,
                   confirmed INTEGER NOT NULL DEFAULT 0, ignored INTEGER NOT NULL DEFAULT 0, UNIQUE(hash, idx));
                 CREATE TABLE unplaced_face_tags (hash TEXT NOT NULL);
                 INSERT INTO face_scans VALUES ('h1', 1, 1, 1, 1, 0);
                 INSERT INTO faces (hash, idx, l, t, r, b, score, kps, embedding) VALUES ('h1', 0, 0, 0, 1, 1, 0.9, x'', x'');",
            )
            .unwrap();
        }
        let db = FacesDb::open(&path).unwrap();
        {
            let conn = db.lock();
            let flag: i64 = conn.query_row("SELECT manual FROM faces", [], |r| r.get(0)).unwrap();
            assert_eq!(flag, 0);
            let leftover: i64 = conn
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'unplaced_face_tags'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(leftover, 0);
        }
        drop(db);
        // A second open finds the column already there.
        FacesDb::open(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_or_create_person_is_case_insensitive_and_idempotent() {
        let db = FacesDb::open_in_memory().unwrap();
        let a = db.find_or_create_person("Alice").unwrap();
        let b = db.find_or_create_person("  alice  ").unwrap();
        assert_eq!(a, b, "trimmed, case-insensitive match should find the same person");

        let c = db.find_or_create_person("Bob").unwrap();
        assert_ne!(a, c);
    }

    #[test]
    fn set_face_person_confirmed_moves_and_confirms_and_cleans_up() {
        let db = FacesDb::open_in_memory().unwrap();
        let old = db.create_person().unwrap();
        let ids = db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(old, 0.9)]).unwrap().face_ids;
        let new = db.find_or_create_person("Alice").unwrap();

        let deleted = db.set_face_person_confirmed(ids[0], new).unwrap();
        assert_eq!(deleted, Some(old), "the vacated person had no other faces");

        let faces = db.person_faces(new).unwrap();
        assert_eq!(faces.len(), 1);
        assert!(faces[0].confirmed);
    }

    // ── recluster_unnamed ─────────────────────

    fn embedding_near(seed: f32, dim: usize) -> [f32; 128] {
        let mut v = [0.01f32; 128];
        v[dim] = seed;
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in v.iter_mut() {
            *x /= norm;
        }
        v
    }

    fn face_with_embedding(person_id: i64, embedding: [f32; 128]) -> NewFace {
        NewFace { rect: [0.1, 0.1, 0.5, 0.5], score: 0.9, kps: [[0.2, 0.2]; 5], embedding, person_id }
    }

    #[test]
    fn recluster_unnamed_keeps_confirmed_anchors_and_reassigns_the_rest() {
        let db = FacesDb::open_in_memory().unwrap();

        // Alice: one confirmed anchor face plus one unconfirmed suggestion
        // with the same embedding (a duplicate is the simplest "near-
        // duplicate" fixture: guaranteed to rejoin the anchor).
        let alice = db.find_or_create_person("Alice").unwrap();
        let anchor_embedding = embedding_near(1.0, 0);
        let ids = db
            .record_scan(
                "h1",
                MODEL_VER,
                1,
                1,
                &[face_with_embedding(alice, anchor_embedding), face_with_embedding(alice, anchor_embedding)],
            )
            .unwrap()
            .face_ids;
        db.set_face_person_confirmed(ids[0], alice).unwrap();
        // ids[1] stays confirmed = 0 (a suggestion) -- it is what gets detached.

        // An unrelated unnamed cluster, far away in embedding space, made
        // of only unconfirmed faces -- entirely detached and re-clustered.
        let unnamed = db.create_person().unwrap();
        db.record_scan("h2", MODEL_VER, 1, 1, &[face_with_embedding(unnamed, embedding_near(1.0, 64))]).unwrap();

        let people_before = db.list_people().unwrap().len();
        let result = db.recluster_unnamed(cluster::JOIN_THRESHOLD).unwrap();

        assert_eq!(result.people_before, people_before as i64);
        assert_eq!(result.reassigned, 2, "both unconfirmed faces were detached and reassigned");

        // The confirmed anchor is untouched: still Alice, still confirmed.
        let alice_faces = db.person_faces(alice).unwrap();
        assert!(alice_faces.iter().any(|f| f.id == ids[0] && f.confirmed));

        // The near-duplicate suggestion rejoins Alice's cluster (close to
        // her anchor) but only as a fresh, unconfirmed suggestion.
        let rejoined = alice_faces.iter().find(|f| f.id == ids[1]);
        assert!(rejoined.is_some(), "a near-duplicate embedding should rejoin Alice's anchor");
        assert!(!rejoined.unwrap().confirmed);

        // The far-away face reformed its own unnamed cluster rather than
        // joining Alice.
        let people_after = db.list_people().unwrap();
        assert!(people_after.iter().any(|p| p.name.is_none()), "the far-away face should form its own cluster");
    }

    #[test]
    fn recluster_unnamed_never_deletes_a_named_person_even_if_left_empty() {
        let db = FacesDb::open_in_memory().unwrap();
        let alice = db.find_or_create_person("Alice").unwrap();
        // Alice has only an unconfirmed suggestion, no confirmed anchor --
        // reclustering detaches it, and Alice ends up with zero faces.
        db.record_scan("h1", MODEL_VER, 1, 1, &[face_with_embedding(alice, embedding_near(1.0, 0))]).unwrap();

        db.recluster_unnamed(cluster::JOIN_THRESHOLD).unwrap();

        // Alice the row must still exist even though list_people (which
        // requires a face) no longer lists her.
        let alice_again = db.find_or_create_person("Alice").unwrap();
        assert_eq!(alice_again, alice, "the same person row must still exist, not a freshly created one");
    }

    #[test]
    fn counts_reflect_scans_faces_and_people() {
        let db = FacesDb::open_in_memory().unwrap();
        let pid = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(pid, 0.9), one_face(pid, 0.8)]).unwrap();
        let (scanned, faces, people) = db.counts(MODEL_VER).unwrap();
        assert_eq!(scanned, 1);
        assert_eq!(faces, 2);
        assert_eq!(people, 1);
    }

    #[test]
    fn list_named_people_returns_named_only_and_skips_empty() {
        let db = FacesDb::open_in_memory().unwrap();
        let b = db.create_person().unwrap();
        let a = db.create_person().unwrap();
        let unnamed = db.create_person().unwrap();
        let empty_named = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 1, 1, &[one_face(b, 0.9), one_face(a, 0.8), one_face(unnamed, 0.7)]).unwrap();
        db.name_person(b, "bob_b").unwrap();
        db.name_person(a, "Person_A").unwrap();
        // `name_person` refuses a faceless person, so name it directly.
        db.lock().execute("UPDATE people SET name = 'Person_Empty' WHERE id = ?1", params![empty_named]).unwrap();

        let people = db.list_named_people().unwrap();
        let names: Vec<Option<String>> = people.iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, vec![Some("bob_b".to_string()), Some("Person_A".to_string())]);
        assert!(people.iter().all(|p| p.face_count == 1 && p.cover_face_id > 0));
    }

    /// Builds unnamed clusters of the given sizes, one hash per cluster,
    /// scores descending within each. Returns the person ids.
    fn unnamed_of_sizes(db: &FacesDb, sizes: &[usize]) -> Vec<i64> {
        sizes
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let pid = db.create_person().unwrap();
                let faces: Vec<NewFace> = (0..n).map(|k| one_face(pid, 0.9 - 0.1 * k as f32)).collect();
                db.record_scan(&format!("u{i}"), MODEL_VER, 1, 1, &faces).unwrap();
                pid
            })
            .collect()
    }

    #[test]
    fn unnamed_summary_counts_unnamed_only() {
        let db = FacesDb::open_in_memory().unwrap();
        unnamed_of_sizes(&db, &[3, 2, 1, 1, 1]);
        let named = db.create_person().unwrap();
        db.record_scan("n", MODEL_VER, 1, 1, &[one_face(named, 0.9), one_face(named, 0.8)]).unwrap();
        db.name_person(named, "Person_A").unwrap();

        let s = db.unnamed_summary().unwrap();
        assert_eq!((s.face_total, s.multi_total, s.single_total), (8, 2, 3));
    }

    #[test]
    fn unnamed_summary_is_zero_when_empty() {
        let db = FacesDb::open_in_memory().unwrap();
        let s = db.unnamed_summary().unwrap();
        assert_eq!((s.face_total, s.multi_total, s.single_total), (0, 0, 0));
    }

    #[test]
    fn unnamed_clusters_multi_orders_caps_and_pages() {
        let db = FacesDb::open_in_memory().unwrap();
        let pids = unnamed_of_sizes(&db, &[2, 4, 3, 1]);

        let page = db.unnamed_clusters(ClusterKind::Multi, 0, 10, 2).unwrap();
        let ids: Vec<i64> = page.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![pids[1], pids[2], pids[0]], "biggest first, singleton excluded");
        assert_eq!(page.iter().map(|c| c.face_count).collect::<Vec<_>>(), vec![4, 3, 2]);
        for c in &page {
            assert_eq!(c.faces.len(), 2, "capped at faces_per_cluster");
            assert!(c.faces[0].score > c.faces[1].score, "score desc");
            assert!(c.faces.iter().all(|f| f.person_id == Some(c.id)));
        }
        assert!((page[0].faces[0].score - 0.9).abs() < 1e-6);

        let second = db.unnamed_clusters(ClusterKind::Multi, 1, 1, 5).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, pids[2]);
        assert_eq!(second[0].faces.len(), 3);

        assert!(db.unnamed_clusters(ClusterKind::Multi, 3, 10, 2).unwrap().is_empty());
        assert!(db.unnamed_clusters(ClusterKind::Multi, 0, 0, 2).unwrap().is_empty());
        assert!(db.unnamed_clusters(ClusterKind::Multi, 0, 10, 0).unwrap().is_empty());
    }

    #[test]
    fn unnamed_clusters_single_returns_one_face_clusters_only() {
        let db = FacesDb::open_in_memory().unwrap();
        let pids = unnamed_of_sizes(&db, &[3, 1, 1]);
        let named = db.create_person().unwrap();
        db.record_scan("n", MODEL_VER, 1, 1, &[one_face(named, 0.9)]).unwrap();
        db.name_person(named, "Person_A").unwrap();

        let page = db.unnamed_clusters(ClusterKind::Single, 0, 10, 3).unwrap();
        let ids: Vec<i64> = page.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![pids[1], pids[2]], "tie on size breaks by person id");
        assert!(page.iter().all(|c| c.face_count == 1 && c.faces.len() == 1));
    }
}
