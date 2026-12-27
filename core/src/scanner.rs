//! Scan & reconciliation pipeline (Picasa model).
//!
//! Three-pass design:
//!   1. **Stat pass** — walk the root directory with walkdir, upsert folder and
//!      file stat rows (name/size/mtime/kind).  Read the folder's `.qicasa.json`
//!      when its mtime differs from `folders.sidecar_mtime`.  Emits
//!      "scan:progress" events with `phase="stat"`.
//!
//!   2. **Quick pass** (new) — runs immediately after stat, before quality.
//!      Reads a ≤128 KiB prefix of each supported image whose `thumb_state=0`
//!      and `hash IS NULL`.  From the prefix: parses EXIF (taken_at, orientation,
//!      dims), extracts the embedded EXIF thumbnail (~160 px), bakes orientation,
//!      writes to `<cache_dir>/thumbs/q/<file_id>.jpg`.  One DB write per file
//!      (`update_file_quick`).  Uses 2-4 I/O threads.  Emits `phase="quick"`.
//!
//!   3. **Quality pass** (the former "ingest pass") — a thread pool of N workers
//!      (cores-1) each reads a file once: SHA-1 + JPEG decode via turbojpeg with
//!      DCT scaling + Lanczos3 resize to 256 px.  Writes the content-addressed
//!      thumbnail to `<cache_dir>/thumbs/<size>/<prefix>/<hash>.jpg` and deletes
//!      the quick-cache file.  Emits `phase="ingest"`.
//!
//! **Offline-volume safety:** before reconciling any root the scanner runs two
//! checks and bails early (marking the root offline) if they fail:
//!   (a) root path does not exist → offline, skip.
//!   (b) root path exists but is an empty directory while the DB has files and
//!       the recorded marker child is absent → treat as an unmounted mount point,
//!       offline, skip.
//! Rows for an offline root are NEVER deleted.
//!
//! **Rename detection:** runs only for candidates whose folder is in the set of
//! folders that had rows deleted during this scan — the only situation where a
//! rename can re-associate.
//!
//! ## Headless / benchmark usage
//!
//! `run_scan` and `run_ingest_pass` accept any `E: ScanEmitter + Clone + Send +
//! 'static` for progress events.  Pass the app's own emitter, or [`NoopEmitter`]
//! from headless tools.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};

use crate::db::{Db, IngestCandidate};
use crate::sidecar;
use crate::thumbnails;
use crate::types::{FileIngest, FileKind, FileQuick, FileStat, ThumbState};

// ── Progress emission abstraction ─────────────────────────────────────────────

/// Trait for emitting scan-progress and folder-changed events.
///
/// The app implements this with its own emitter.  Headless tools and tests can
/// use [`NoopEmitter`] or a custom implementation.
///
/// Implementations must be `Clone + Send + 'static` so they can be cheaply
/// cloned into each ingest worker thread.
pub trait ScanEmitter: Clone + Send + 'static {
    fn emit_progress(&self, root_id: i64, phase: &'static str, done: usize, total: usize);
    fn emit_folder_changed(&self, folder_id: i64);
    /// Emitted once at the end of a Picasa import run that created or changed any
    /// album. Default no-op: only the app's emitter needs to actually fire it,
    /// since headless emitters (tests) never touch albums.
    fn emit_albums_changed(&self) {}
    /// Emitted (throttled) by the face pass whenever cluster membership may have
    /// changed. Default no-op, same reasoning as `emit_albums_changed`.
    fn emit_people_changed(&self) {}
    /// Progress of an export or contact sheet run, `done` of `total` files.
    /// Default no-op.
    fn emit_export_progress(&self, _done: usize, _total: usize) {}
    /// Progress of an Immich import, `done` of `total` assets. Default no-op.
    fn emit_immich_import_progress(&self, _done: usize, _total: usize) {}
}

/// Emitter that does nothing — for headless use (bench binary, tests).
#[derive(Clone)]
pub struct NoopEmitter;

impl ScanEmitter for NoopEmitter {
    fn emit_progress(&self, _root_id: i64, _phase: &'static str, _done: usize, _total: usize) {}
    fn emit_folder_changed(&self, _folder_id: i64) {}
}

// ── Constants ─────────────────────────────────────────────────────────────────

/// The thumbnail cache sub-directory name inside app_cache_dir.
const THUMB_CACHE_SUBDIR: &str = "thumbs";

/// Thumbnail longest-edge size for the grid.
pub const THUMB_SIZE: u32 = 256;
/// Viewer thumbnail size: 1280 longest edge for the fullscreen overlay.
pub const VIEW_THUMB_SIZE: u32 = 1280;

/// Throttle progress events to at most 1 per this interval.
pub(crate) const PROGRESS_THROTTLE: Duration = Duration::from_millis(250); // ~4/sec

/// Maximum prefix bytes read during the quick pass.
pub(crate) const QUICK_PREFIX_BYTES: u64 = 128 * 1024; // 128 KiB

/// Number of worker threads for the quick pass (I/O-light).
const QUICK_PASS_THREADS: usize = 4;

/// Flush a quick-pass batch after this many items.
const QUICK_BATCH_SIZE: usize = 200;

/// Flush a quick-pass batch after this interval even if not full.
const QUICK_BATCH_INTERVAL: Duration = Duration::from_millis(250);

/// Minimum decoded longest edge for turbojpeg DCT scaling (quality pass).
/// 2× the thumb size (512 px) gives headroom for Lanczos3 at 256 px.
/// On 20 MP JPEGs (longest edge ~5504 px) this selects scale 1/8 → ~688 px
/// longest edge after DCT, about 64× fewer pixels than full resolution.
const QUALITY_MIN_EDGE: u32 = THUMB_SIZE * 2; // 512
/// Min decode edge for the viewer thumbnail: ≥ 2× the 1280 target.
const VIEW_MIN_EDGE: u32 = VIEW_THUMB_SIZE * 2; // 2560

/// Extensions classified as SupportedImage (kind=0).
const SUPPORTED_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "tif", "tiff", "bmp",
    // HEIC/HEIF through the pure-Rust `heic` decoder.
    "heic", "heif", "hif",
    // Camera RAW, shown through the embedded JPEG preview (`raw_preview`; must
    // match `raw_preview::RAW_EXTS`, a test checks). The first nine have
    // TIFF-container support; the second row is found only by the generic JPEG
    // scan (cr3 is ISOBMFF; raf has its own header reader), with no real sample
    // files tested yet.
    "raw", "cr2", "nef", "arw", "dng", "orf", "sr2", "rw2", "pef",
    "cr3", "raf", "srw", "3fr", "iiq", "rwl", "nrw", "mrw", "erf", "kdc", "dcr", "mos", "x3f",
    // Seattle FilmWorks scans, converted to a JPEG on read (`sfw`). Most are
    // named .jpg and are caught by content, not by this entry.
    "sfw",
];

// ── IngestQueue — shared prioritizable work queue ────────────────────────────

/// Shared ingest work queue that workers drain and the caller can reprioritize.
///
/// Internally holds a `VecDeque<IngestCandidate>` behind a `Mutex` so that:
/// - Workers can pop from the front.
/// - `prioritize_folder` can re-order items while workers are running.
///
/// A `Condvar` wakes workers when new work is pushed or `closed` is set.
pub struct IngestQueue {
    inner: Mutex<IngestQueueInner>,
    condvar: Condvar,
}

struct IngestQueueInner {
    queue: VecDeque<IngestCandidate>,
    /// When true, no more work will be added; workers should exit after draining.
    closed: bool,
}

impl IngestQueue {
    /// Create a new queue pre-populated with `candidates` and left OPEN
    /// (more items may be pushed later).
    pub fn new(candidates: Vec<IngestCandidate>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(IngestQueueInner {
                queue: VecDeque::from(candidates),
                closed: false,
            }),
            condvar: Condvar::new(),
        })
    }

    /// Create a new, empty, OPEN queue.  Workers started against this queue
    /// will block on `pop` until items are pushed or the queue is closed.
    pub fn new_empty() -> Arc<Self> {
        Self::new(vec![])
    }

    /// Move all pending candidates belonging to `folder_id` to the front of the
    /// queue.  Safe to call at any time (including when no scan is running or
    /// for an unknown folder — both are silent no-ops).
    pub fn prioritize_folder(&self, folder_id: i64) {
        let mut inner = self.inner.lock().unwrap();
        // Partition: matching items first, others after, preserving relative order.
        let (priority, rest): (VecDeque<_>, VecDeque<_>) =
            inner.queue.drain(..).partition(|c| c.folder_id == folder_id);
        inner.queue = priority;
        inner.queue.extend(rest);
        // No condvar notify needed — workers are already awake waiting on items.
    }

    /// Push `items` to the FRONT of the queue in the given order, skipping any
    /// item whose `id` is already present anywhere in the queue.
    ///
    /// After insertion, wakes all waiting workers so they can pick up the new work.
    ///
    /// Safe to call while workers are running.
    pub fn push_front(&self, items: Vec<IngestCandidate>) {
        if items.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        // Build a set of ids already queued so we can deduplicate.
        let existing_ids: std::collections::HashSet<i64> =
            inner.queue.iter().map(|c| c.id).collect();
        // Prepend in reverse order so the final front-order matches the input order.
        for item in items.into_iter().rev() {
            if !existing_ids.contains(&item.id) {
                inner.queue.push_front(item);
            }
        }
        // Wake workers that may be blocking on an empty queue.
        self.condvar.notify_all();
    }

    /// Return the number of items currently in the queue.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Mark the queue as closed (no more items will be pushed).
    /// Workers will drain remaining items then exit.
    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        self.condvar.notify_all();
    }

    /// Pop the next item from the front of the queue.
    /// Blocks if the queue is empty but not yet closed.
    /// Returns `None` when the queue is both empty and closed.
    fn pop(&self) -> Option<IngestCandidate> {
        let mut inner = self.inner.lock().unwrap();
        loop {
            if let Some(item) = inner.queue.pop_front() {
                return Some(item);
            }
            if inner.closed {
                return None;
            }
            inner = self.condvar.wait(inner).unwrap();
        }
    }
}

// ── Extension classification ──────────────────────────────────────────────────

/// The kind of a file by its name, or `None` to leave it out of the library.
/// Video files count only while the user has videos turned on
/// (`video::included`); otherwise they get no row and are never opened.
pub fn classify_extension(name: &str) -> Option<FileKind> {
    classify_extension_with(name, crate::video::included())
}

fn classify_extension_with(name: &str, include_videos: bool) -> Option<FileKind> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    if SUPPORTED_EXTS.contains(&ext.as_str()) {
        return Some(FileKind::SupportedImage);
    }
    if include_videos && crate::video::is_video_ext(&ext) {
        return Some(FileKind::Video);
    }
    None // non-media, skip
}

// ── Serde payloads for AppHandleEmitter ──────────────────────────────────────

#[derive(Clone, serde::Serialize)]
pub struct ScanProgressPayload {
    pub root_id: i64,
    pub phase: &'static str,
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, serde::Serialize)]
pub struct FolderChangedPayload {
    pub folder_id: i64,
}

// ── Offline safety check ──────────────────────────────────────────────────────

/// Returns `true` if the root is online and reconciliation should proceed.
/// Side-effect: calls `db.set_root_online(false)` and returns `false` when
/// either offline condition is detected.
pub fn check_root_online(db: &Db, root_id: i64, root_path: &Path, marker: Option<&str>) -> bool {
    // (a) Path does not exist at all.
    if !root_path.exists() {
        let _ = db.set_root_online(root_id, false);
        eprintln!("[scanner] root {} offline: path does not exist", root_path.display());
        return false;
    }

    // (b) Root exists but appears to be an empty mount point.
    if let Some(marker_name) = marker {
        let has_db_files = match db.list_folders() {
            Ok(folders) => folders.iter().any(|f| f.root_id == root_id),
            Err(_) => false,
        };
        if has_db_files {
            // Check whether the root directory contains the marker child.
            let marker_present = root_path.join(marker_name).exists()
                || std::fs::read_dir(root_path)
                    .map(|mut rd| rd.any(|e| {
                        e.map(|e| e.file_name().to_string_lossy() == marker_name)
                            .unwrap_or(false)
                    }))
                    .unwrap_or(false);

            if !marker_present {
                // Check if directory is effectively empty (no children at all).
                let is_empty = std::fs::read_dir(root_path)
                    .map(|rd| rd.count() == 0)
                    .unwrap_or(false);
                if is_empty {
                    let _ = db.set_root_online(root_id, false);
                    eprintln!(
                        "[scanner] root {} offline: empty dir, marker '{}' absent (likely unmounted)",
                        root_path.display(),
                        marker_name
                    );
                    return false;
                }
            }
        }
    }

    let _ = db.set_root_online(root_id, true);
    true
}

// ── Stat pass ─────────────────────────────────────────────────────────────────

/// Run the stat pass for a single root, then schedule the ingest pass.
/// Also reconciles each folder (deletes rows for files no longer on disk).
///
/// `cache_dir` is `<app_cache_dir>` — thumbnails live under `<cache_dir>/thumbs/`.
///
/// `emitter` receives progress events; pass [`NoopEmitter`] for headless use.
///
/// `queue_slot` is an optional shared slot where the ingest queue is stored
/// while it is active.  Pass a slot from `AppState` so that `prioritize_folder`
/// commands can reorder work.  Pass `None` for headless/watcher use.
///
/// `scan_lock` serializes full-root scans: the second root's scan thread blocks
/// here until the first root's scan completes.  Pass `None` for headless use
/// (bench binary, tests) or for watcher-triggered small-folder reconciles.
#[allow(clippy::too_many_arguments)]
pub fn run_scan<E: ScanEmitter>(
    db: Db,
    emitter: E,
    root_id: i64,
    root_path: PathBuf,
    cache_dir: PathBuf,
    queue_slot: Option<Arc<Mutex<Option<Arc<IngestQueue>>>>>,
    scan_lock: Option<Arc<Mutex<()>>>,
    ignored: HashSet<PathBuf>,
) {
    // Acquire the global scan coordinator lock (blocking) so that at most one
    // full-root scan runs at a time.  Held for the duration of all three passes.
    // The guard is dropped at end of function.
    let _scan_guard = scan_lock.as_ref().map(|lock| lock.lock().unwrap());

    // Ignoring a whole root isn't a state the Folder Manager offers (that's
    // remove_root), but a no-op here is cheap and keeps this function honest
    // about the rule rather than relying on the caller.
    if crate::scan_rules::is_ignored(&root_path, &ignored) {
        eprintln!("[scanner] run_scan skipped: root {} is ignored", root_path.display());
        return;
    }

    // ── Offline check ────────────────────────────────────────────────────────
    let roots = match db.list_roots() {
        Ok(r) => r,
        Err(e) => { eprintln!("[scanner] list_roots error: {e}"); return; }
    };
    let root_row = match roots.iter().find(|r| r.id == root_id) {
        Some(r) => r.clone(),
        None => { eprintln!("[scanner] root {root_id} not found in DB"); return; }
    };
    if !check_root_online(&db, root_id, &root_path, root_row.marker.as_deref()) {
        return;
    }

    eprintln!("[scanner] stat pass: root {} ({})", root_id, root_path.display());

    // ── Walk the tree ────────────────────────────────────────────────────────
    // Group entries by folder so we can batch upsert and reconcile per folder.

    // folder_path -> Vec<PendingEntry (without folder_id yet)>
    struct PendingEntry {
        name: String,
        size: i64,
        mtime: i64,
        kind: FileKind,
    }
    let mut folder_entries: HashMap<PathBuf, Vec<PendingEntry>> = HashMap::new();
    let thumb_root = cache_dir.join(THUMB_CACHE_SUBDIR);

    let walker = walkdir::WalkDir::new(&root_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            // Skip hidden dirs (but allow hidden files at the root — actually
            // the design says "skip hidden dirs", so we check dir-ness).
            if e.file_type().is_dir() {
                if name.starts_with('.') {
                    return false; // hidden dir
                }
                // Skip the thumbnail cache directory.
                if e.path() == thumb_root {
                    return false;
                }
                // An ignored directory is never descended into, so nothing under
                // it is walked at all.
                if crate::scan_rules::is_ignored(e.path(), &ignored) {
                    return false;
                }
            }
            true
        });

    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy();

        // Skip hidden files.
        if file_name.starts_with('.') {
            continue;
        }

        let kind = match classify_extension(&file_name) {
            Some(k) => k,
            None => continue, // non-media
        };

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                eprintln!("[scanner] metadata error for {}: {e}", path.display());
                continue;
            }
        };

        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let folder_path = match path.parent() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };

        folder_entries.entry(folder_path).or_default().push(PendingEntry {
            name: file_name.into_owned(),
            size,
            mtime,
            kind,
        });
    }

    // Also ensure the root folder itself appears even if it has no media files.
    folder_entries.entry(root_path.clone()).or_default();

    // Snapshot the walked folder paths before the loop below drains the map --
    // needed by the prune sweep to tell "not on disk" from "just has no files".
    let walked_paths: HashSet<PathBuf> = folder_entries.keys().cloned().collect();

    let total_folders = folder_entries.len();
    let mut done_folders = 0usize;
    let mut last_emit = Instant::now();
    let mut changed_folders: Vec<i64> = Vec::new();
    // Track folders where rows were deleted — rename detection runs only for these.
    let mut folders_with_deletions: HashSet<i64> = HashSet::new();

    for (folder_path, entries) in folder_entries {
        // Upsert the folder and read back its stored sidecar_mtime in one call.
        // (Was a per-folder `list_folders` scan → O(folders²) rescan.)
        let (folder_id, db_sidecar_mtime) = match db.upsert_folder_meta(root_id, &folder_path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[scanner] upsert_folder error for {}: {e}", folder_path.display());
                continue;
            }
        };

        // Build stat list for this folder.
        let stats: Vec<FileStat> = entries
            .iter()
            .map(|e| FileStat {
                folder_id,
                name: e.name.clone(),
                size: e.size,
                mtime: e.mtime,
                kind: e.kind,
            })
            .collect();

        let disk_names: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();

        // Upsert the stat rows FIRST — the file rows must exist before sidecar
        // metadata is applied to them. On a rebuilt (freshly-deleted) cache the
        // files don't exist yet, so applying sidecar meta before this insert
        // matched zero rows and silently dropped ratings/captions (the
        // disposable-cache invariant was broken for the whole-scan path).
        if !stats.is_empty() {
            if let Err(e) = db.upsert_files_stat(stats) {
                eprintln!("[scanner] upsert_files_stat error in {}: {e}", folder_path.display());
            }
        }

        // Stamp/prune orphaned sidecar entries before reading the sidecar mtime
        // below, so a rewrite here is picked up by this same scan.
        reconcile_sidecar_orphans(&folder_path, &disk_names);

        // Now reconcile sidecar metadata into the (now-present) file rows.
        let sidecar_path = folder_path.join(".qicasa.json");
        let disk_sidecar_mtime = sidecar_path
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);

        if disk_sidecar_mtime != db_sidecar_mtime {
            if let Ok(Some(sf)) = sidecar::load(&folder_path) {
                let metas: Vec<crate::types::SidecarMeta> = sf
                    .files
                    .iter()
                    .map(|(name, entry)| crate::types::SidecarMeta {
                        name: name.clone(),
                        rating: entry.rating as i64,
                        caption: entry.caption.clone(),
                        hidden: entry.hidden,
                        date_override: entry.taken.as_deref().and_then(sidecar::datetime_to_ms),
                        updated_at: entry.updated.as_deref().map(crate::rfc3339_to_ms),
                        tags: entry.tag_list(),
                        location: entry.location.as_ref().map(|l| (l.lat, l.lon, l.source.clone())),
                        has_edits: entry.has_edits(),
                        edit_digest: entry.edit_digest(),
                    })
                    .collect();
                if !metas.is_empty() {
                    let _ = db.apply_sidecar_meta(folder_id, metas);
                }
                // Cache the sidecar's folder override. No folder object means
                // (None, None), which clears a cached override the user just
                // removed. `hidden` is mirrored the same way.
                let (name, date_ms, description, hidden) = match &sf.folder {
                    Some(fm) => (fm.name.clone(), fm.date.as_deref().and_then(sidecar::date_to_ms), fm.description.clone(), fm.hidden),
                    None => (None, None, None, false),
                };
                let _ = db.set_folder_meta(folder_id, name, date_ms, description, hidden);
            }
            let _ = db.set_folder_sidecar_mtime(folder_id, disk_sidecar_mtime);
        }

        // Reconcile: delete DB rows for files no longer on disk.
        // OFFLINE SAFETY: we already verified the root is online above, so
        // per-folder deletions are safe.
        let had_deletions = reconcile_folder(&db, &emitter, folder_id, &disk_names);
        if had_deletions {
            folders_with_deletions.insert(folder_id);
        }

        // Update last_scanned timestamp.
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let _ = db.set_folder_last_scanned(folder_id, now_ms);

        changed_folders.push(folder_id);
        done_folders += 1;

        // Throttled progress + folder-changed events.
        if last_emit.elapsed() >= PROGRESS_THROTTLE {
            emitter.emit_progress(root_id, "stat", done_folders, total_folders);
            for fid in changed_folders.drain(..) {
                emitter.emit_folder_changed(fid);
            }
            last_emit = Instant::now();
        }
    }

    // Final stat-pass event.
    emitter.emit_progress(root_id, "stat", done_folders, total_folders);
    for fid in changed_folders {
        emitter.emit_folder_changed(fid);
    }

    // ── Prune folders deleted from disk while the app was closed ── The walk
    // above only visits folders that still exist, so a folder removed while the
    // app was shut down is never walked and its rows never reconciled by the
    // per-folder loop. Diff the DB folders under this root against the walked set
    // and drop the ones genuinely gone.
    //
    // Runs only here, after the walk above has run to completion, and only inside
    // the check_root_online gate above -- an offline root returns before reaching
    // this point, so nothing is ever pruned for one.
    match db.list_folders() {
        Ok(all_folders) => {
            for f in all_folders.iter().filter(|f| f.root_id == root_id) {
                let disk_path = PathBuf::from(&f.path);
                if walked_paths.contains(&disk_path) {
                    continue;
                }
                // Not visited by the walk -- stat it directly. Only a NotFound
                // error means "genuinely gone"; anything else (permissions,
                // a transient I/O error) leaves the row alone.
                match std::fs::metadata(&disk_path) {
                    Ok(_) => {
                        // Exists but wasn't walked (e.g. renamed to a hidden
                        // dir) -- not the case this fix targets, leave it.
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        eprintln!("[scanner] pruning gone folder {} ({})", f.id, disk_path.display());
                        prune_gone_folder(&db, &emitter, f.id);
                    }
                    Err(e) => {
                        eprintln!("[scanner] stat error for folder {}, leaving it alone: {e}", disk_path.display());
                    }
                }
            }
        }
        Err(e) => eprintln!("[scanner] list_folders error during prune sweep: {e}"),
    }

    // ── Quick pass ───────────────────────────────────────────────────────────
    run_quick_pass(&db, &emitter, root_id, &cache_dir);

    // ── Quality pass: none at scan time ──────────
    // A large library showed 33k genuinely thumb-less files (stock photos,
    // social-media downloads with stripped EXIF); auto-queueing them kept the
    // machine grinding for many minutes after the quick pass. All quality
    // thumbnails — including for files with no embedded thumb — are generated
    // on view via `ensure_thumbs`. After the quick pass, the machine is quiet.
    //
    // Exception: folders where this scan deleted rows may hold renamed files;
    // hashing their unhashed files now is what re-associates sidecar metadata.
    // That set is tiny (usually empty), so it does not break the quiet rule.
    if !folders_with_deletions.is_empty() {
        let mut rename_candidate_ids = Vec::new();
        for &fid in &folders_with_deletions {
            if let Ok(rows) = db.list_files(fid) {
                rename_candidate_ids.extend(rows.iter().filter(|r| r.hash.is_none()).map(|r| r.id));
            }
        }
        if !rename_candidate_ids.is_empty() {
            if let Ok(candidates) = db.get_ingest_candidates(&rename_candidate_ids) {
                if !candidates.is_empty() {
                    let q = IngestQueue::new(candidates);
                    q.close();
                    run_ingest_pass(
                        db,
                        emitter.clone(),
                        root_id,
                        cache_dir,
                        Some(q),
                        folders_with_deletions,
                    );
                }
            }
        }
    }
    let _ = queue_slot;
    emitter.emit_progress(root_id, "ingest", 0, 0);
}

/// Reconcile a single folder: delete DB rows whose filenames are no longer on disk.
/// Must only be called after verifying the root is online.
/// Returns `true` if any rows were deleted (used to track folders eligible for rename detection).
pub fn reconcile_folder<E: ScanEmitter>(db: &Db, emitter: &E, folder_id: i64, disk_names: &HashSet<String>) -> bool {
    let db_files = match db.list_files(folder_id) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[scanner] list_files error for folder {folder_id}: {e}");
            return false;
        }
    };

    let mut changed = false;
    for file_row in db_files {
        if !disk_names.contains(&file_row.name) {
            // File gone from disk — delete its DB row.
            if let Err(e) = db.delete_file(file_row.id) {
                eprintln!("[scanner] delete_file {} error: {e}", file_row.id);
            } else {
                changed = true;
            }
        }
    }

    if changed {
        emitter.emit_folder_changed(folder_id);
    }
    changed
}

/// Stamp and prune orphaned sidecar entries for one folder. Rewrites the sidecar
/// only if something changed; never creates one.
///
/// `disk_names` is the set this scan already built from its walk, but that
/// walk skips hidden files and anything `classify_extension` doesn't
/// recognise, so a sidecar entry absent from it isn't necessarily gone --
/// only orphan candidates pay for the extra `try_exists` stat, and an I/O
/// error there is treated as present so it never causes a wrongful prune.
fn reconcile_sidecar_orphans(folder_path: &Path, disk_names: &HashSet<String>) {
    let mut sf = match sidecar::load(folder_path) {
        Ok(Some(sf)) => sf,
        Ok(None) => return,
        Err(e) => {
            eprintln!("[scanner] reconcile_sidecar_orphans load error in {}: {e}", folder_path.display());
            return;
        }
    };

    let is_present = |name: &str| {
        disk_names.contains(name) || folder_path.join(name).try_exists().unwrap_or(true)
    };

    if sidecar::reconcile_orphans(&mut sf, is_present, time::OffsetDateTime::now_utc()) {
        if let Err(e) = sidecar::save(folder_path, &sf) {
            eprintln!("[scanner] reconcile_sidecar_orphans save error in {}: {e}", folder_path.display());
        }
    }
}

/// Delete a folder row and all its file rows. Only call this after confirming the
/// folder's path no longer exists on disk.
///
/// Deletes file rows individually via `db.delete_file` first -- same per-file
/// cache cleanup `reconcile_folder` does -- then the folder row itself. The
/// files FK also cascades, so this order is belt and suspenders, not load-bearing.
pub fn prune_gone_folder<E: ScanEmitter>(db: &Db, emitter: &E, folder_id: i64) {
    match db.list_files(folder_id) {
        Ok(files) => {
            for f in files {
                if let Err(e) = db.delete_file(f.id) {
                    eprintln!("[scanner] prune: delete_file {} error: {e}", f.id);
                }
            }
        }
        Err(e) => eprintln!("[scanner] prune: list_files error for folder {folder_id}: {e}"),
    }
    if let Err(e) = db.delete_folder(folder_id) {
        eprintln!("[scanner] prune: delete_folder {folder_id} error: {e}");
    }
    emitter.emit_folder_changed(folder_id);
}

// ── Quick pass ────────────────────────────────────────────────────────────────

/// Run the quick pass for a root: read a ≤128 KiB prefix of each untouched
/// supported image, extract EXIF metadata and the embedded thumbnail, bake
/// orientation, write to the quick cache, and update the DB.
///
/// Uses QUICK_PASS_THREADS workers (I/O-light; EXIF parse + tiny JPEG re-encode).
fn run_quick_pass<E: ScanEmitter>(db: &Db, emitter: &E, root_id: i64, cache_dir: &Path) {
    let candidates = match db.list_files_needing_quick(root_id) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[scanner] list_files_needing_quick error: {e}");
            return;
        }
    };
    if candidates.is_empty() {
        emitter.emit_progress(root_id, "quick", 0, 0);
        return;
    }

    let total = candidates.len();
    eprintln!("[scanner] quick pass: {total} files for root {root_id}");

    let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(candidates)));
    let done_counter = Arc::new(Mutex::new(0usize));
    let n_workers = QUICK_PASS_THREADS.min(total);

    let mut handles = Vec::new();
    for _ in 0..n_workers {
        let queue = Arc::clone(&queue);
        let db = db.clone();
        let emitter = emitter.clone();
        let cache_dir = cache_dir.to_owned();
        let done_counter = Arc::clone(&done_counter);

        let handle = thread::spawn(move || {
            quick_worker(queue, db, emitter, root_id, cache_dir, done_counter, total);
        });
        handles.push(handle);
    }

    for h in handles {
        let _ = h.join();
    }

    emitter.emit_progress(root_id, "quick", total, total);
}

fn quick_worker<E: ScanEmitter>(
    queue: Arc<Mutex<std::collections::VecDeque<IngestCandidate>>>,
    db: Db,
    emitter: E,
    root_id: i64,
    cache_dir: PathBuf,
    done_counter: Arc<Mutex<usize>>,
    total: usize,
) {
    let mut last_emit = Instant::now();
    let mut folder_last_emit: HashMap<i64, Instant> = HashMap::new();

    // Accumulate quick-pass results; flush to DB in batches to reduce writer
    // channel round-trips (QUICK_BATCH_SIZE items or QUICK_BATCH_INTERVAL ms).
    let mut batch: Vec<FileQuick> = Vec::with_capacity(QUICK_BATCH_SIZE);
    // Track which folder_ids are in the pending batch so we can emit
    // folder-changed events coarsely after each flush.
    let mut batch_folders: HashSet<i64> = HashSet::new();
    let mut last_flush = Instant::now();

    loop {
        let candidate = {
            let mut q = queue.lock().unwrap();
            q.pop_front()
        };

        // On queue empty, flush remaining batch and exit.
        let candidate = match candidate {
            Some(c) => c,
            None => {
                flush_quick_batch(&db, &emitter, &mut batch, &mut batch_folders, &mut folder_last_emit);
                break;
            }
        };

        let file_path = PathBuf::from(&candidate.folder_path).join(&candidate.name);

        // Read only the prefix — enough for EXIF APP1 (always near the start of a JPEG).
        let prefix = match read_file_prefix(&file_path, QUICK_PREFIX_BYTES) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[quick] cannot read {}: {e}", file_path.display());
                quick_bump_done(&done_counter, &emitter, root_id, total, &mut last_emit);
                continue;
            }
        };

        // Parse EXIF from prefix. A HEIC reads its container header instead: size
        // from `ispe` when it lies in the prefix, date/GPS only if the EXIF item
        // does.
        let ext = thumbnails::ext_of(&candidate.name);
        let meta = if crate::heic::is_heic_ext(ext) { heic_meta(&prefix) } else { parse_exif_prefix(&prefix) };
        // For a RAW these are the sensor's (or IFD0's) dimensions: the prefix
        // holds none of the preview. Right in aspect for layout; the full ingest
        // replaces them with the preview's.
        let (taken_at, orientation, width, height) = (meta.taken_at, meta.orientation, meta.width, meta.height);
        let (lat, lon) = meta.gps.map(|(a, b)| (Some(a), Some(b))).unwrap_or((None, None));
        let keywords = meta.keywords;

        // Extract and bake embedded thumbnail.
        let quick_cache = thumbnails::quick_cache_path(&cache_dir, candidate.id);
        let thumb_state = if let Some(raw_thumb) = thumbnails::extract_exif_thumbnail(&prefix) {
            let baked = thumbnails::bake_orientation_jpeg(&raw_thumb, orientation);
            match thumbnails::write_cache(&quick_cache, &baked) {
                Ok(_) => ThumbState::EmbeddedShown,
                Err(e) => {
                    eprintln!("[quick] write quick cache for id {}: {e}", candidate.id);
                    // Even if the write failed, mark NoEmbedded so the quick pass
                    // does not re-read this file on the next rescan.
                    ThumbState::NoEmbedded
                }
            }
        } else {
            // No embedded thumbnail found. Remove any pre-existing quick-cache
            // file for this id: it can be stale content from a prior DB where
            // this id mapped to a different photo, which the id-route would
            // otherwise serve (thumbnail-recycling bug). Deleting it makes the
            // id-route 404 to a placeholder until the quality pass generates the
            // correct hash-addressed thumbnail.
            let _ = std::fs::remove_file(&quick_cache);
            // Mark NoEmbedded so this file is excluded from future quick-pass
            // candidates (idempotence). The quality pass still picks it up via
            // thumb_state IN (0, 3).
            ThumbState::NoEmbedded
        };

        batch.push(FileQuick {
            id: candidate.id,
            taken_at,
            width,
            height,
            orientation,
            lat,
            lon,
            keywords,
            thumb_state,
        });
        batch_folders.insert(candidate.folder_id);

        // Flush if batch is full or the flush interval has elapsed.
        if batch.len() >= QUICK_BATCH_SIZE || last_flush.elapsed() >= QUICK_BATCH_INTERVAL {
            flush_quick_batch(&db, &emitter, &mut batch, &mut batch_folders, &mut folder_last_emit);
            last_flush = Instant::now();
        }

        quick_bump_done(&done_counter, &emitter, root_id, total, &mut last_emit);
    }
}

/// Flush the accumulated quick-pass batch to the DB in a single transaction,
/// then emit throttled folder-changed events for each affected folder.
fn flush_quick_batch<E: ScanEmitter>(
    db: &Db,
    emitter: &E,
    batch: &mut Vec<FileQuick>,
    batch_folders: &mut HashSet<i64>,
    folder_last_emit: &mut HashMap<i64, Instant>,
) {
    if batch.is_empty() {
        return;
    }
    if let Err(e) = db.update_file_quick_batch(std::mem::take(batch)) {
        eprintln!("[quick] update_file_quick_batch error: {e}");
    }
    for folder_id in batch_folders.drain() {
        emit_folder_throttled(emitter, folder_id, folder_last_emit);
    }
}

fn quick_bump_done<E: ScanEmitter>(
    counter: &Mutex<usize>,
    emitter: &E,
    root_id: i64,
    total: usize,
    last_emit: &mut Instant,
) {
    let done = {
        let mut c = counter.lock().unwrap();
        *c += 1;
        *c
    };
    // Always emit when done==total so the final event is never swallowed by the
    // 250 ms throttle window.
    if done == total || last_emit.elapsed() >= PROGRESS_THROTTLE {
        emitter.emit_progress(root_id, "quick", done, total);
        *last_emit = Instant::now();
    }
}

// ── Prefix read helper ────────────────────────────────────────────────────────

/// Read at most `max_bytes` from a file path, returning what was read.
///
/// `pub(crate)`: also used by `picasa::resolve_face_tags_for_file` to read a
/// file's own EXIF orientation without paying for the whole file.
pub(crate) fn read_file_prefix(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    f.by_ref().take(max_bytes).read_to_end(&mut buf)?;
    Ok(buf)
}

// ── Quality pass (formerly "ingest pass") ────────────────────────────────────

/// Run the quality pass (hash + EXIF + turbojpeg-scaled thumbnail) for all files
/// under `root_id` whose `hash` is NULL.
///
/// Optionally accepts a pre-existing `IngestQueue` (e.g. stored in `AppState` so
/// `prioritize_folder` can re-order work while it runs).  When `None` is passed a
/// fresh queue is created, used, and discarded — the public behaviour is identical.
///
/// `folders_with_deletions` — folders where the stat pass deleted rows this scan.
/// Rename detection runs only for candidates whose folder_id is in this set.
///
/// `emitter` receives progress events; pass [`NoopEmitter`] for headless use.
pub fn run_ingest_pass<E: ScanEmitter>(
    db: Db,
    emitter: E,
    root_id: i64,
    cache_dir: PathBuf,
    queue: Option<Arc<IngestQueue>>,
    folders_with_deletions: HashSet<i64>,
) {
    // If a pre-built queue was provided (e.g. from run_scan's slot logic), use
    // it directly and infer total from its current length.  Otherwise, fetch
    // candidates from the DB and build a fresh queue.
    let folders_with_deletions = Arc::new(folders_with_deletions);
    let (queue, total) = if let Some(q) = queue {
        let total = q.len();
        (q, total)
    } else {
        // Even without a pre-built queue (watcher/headless paths), seed only
        // files lacking a usable quick thumb — never the whole unhashed library.
        let candidates = match db.list_files_needing_quality(root_id) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[scanner] list_files_needing_quality error: {e}");
                return;
            }
        };
        if candidates.is_empty() {
            emitter.emit_progress(root_id, "ingest", 0, 0);
            return;
        }
        let total = candidates.len();
        (IngestQueue::new(candidates), total)
    };

    if total == 0 {
        emitter.emit_progress(root_id, "ingest", 0, 0);
        return;
    }

    eprintln!("[scanner] ingest pass: {total} files to process for root {root_id}");

    // Worker count: available_parallelism minus 1 (min 1) so the UI thread stays
    // responsive during a scan. Each worker also drops itself to the idle
    // scheduling class (see `sched.rs`), so it only takes cycles nothing else wants.
    let n_workers = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).max(1))
        .unwrap_or(1);

    // Progress counter shared across workers.
    let done_counter = Arc::new(Mutex::new(0usize));

    // Spawn workers.
    let mut handles = Vec::new();
    for _ in 0..n_workers {
        let queue = Arc::clone(&queue);
        let db = db.clone();
        let emitter = emitter.clone();
        let cache_dir = cache_dir.clone();
        let done_counter = Arc::clone(&done_counter);
        let folders_with_deletions = Arc::clone(&folders_with_deletions);

        let handle = thread::spawn(move || {
            ingest_worker(queue, db, emitter, root_id, cache_dir, done_counter, total, folders_with_deletions);
        });
        handles.push(handle);
    }

    // Signal that no more items will be added.
    queue.close();

    for h in handles {
        let _ = h.join();
    }

    emitter.emit_progress(root_id, "ingest", total, total);
}

#[allow(clippy::too_many_arguments)]
fn ingest_worker<E: ScanEmitter>(
    queue: Arc<IngestQueue>,
    db: Db,
    emitter: E,
    root_id: i64,
    cache_dir: PathBuf,
    done_counter: Arc<Mutex<usize>>,
    total: usize,
    folders_with_deletions: Arc<HashSet<i64>>,
) {
    // Idle class: the UI takes priority over this pool.
    crate::sched::set_idle_priority();
    let mut last_emit = Instant::now();
    // Per-folder throttle: track last emit time per folder_id so we don't fire
    // library:folder-changed on every single file in a large folder.
    let mut folder_last_emit: HashMap<i64, Instant> = HashMap::new();

    while let Some(candidate) = queue.pop() {
        let file_path = PathBuf::from(&candidate.folder_path).join(&candidate.name);

        // Read an image once, for its hash, EXIF and thumbnail. Any other
        // kind is hashed from the path and its bytes are never loaded: a
        // video can be several GB.
        let read = if candidate.kind == FileKind::SupportedImage {
            std::fs::read(&file_path).map(|bytes| {
                let hash = format!("{:x}", Sha1::digest(&bytes));
                (bytes, hash)
            })
        } else {
            crate::file_hash(&file_path).map(|hash| (Vec::new(), hash))
        };
        let (bytes, hash) = match read {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[ingest] cannot read {}: {e}", file_path.display());
                bump_done(&done_counter, &emitter, root_id, total, &mut last_emit);
                continue;
            }
        };

        // Rename detection: only run for candidates in folders that had rows deleted
        // this scan — the only situation where a rename can re-associate.
        if folders_with_deletions.contains(&candidate.folder_id) {
            if let Ok(Some(existing)) = db.find_file_by_hash(hash.clone()) {
                let existing_path = PathBuf::from(&existing.name); // relative name
                let existing_full = PathBuf::from(&candidate.folder_path).join(&existing_path);
                if existing.id != candidate.id && !existing_full.exists() {
                    // The existing row's file is gone; treat current file as rename.
                    let new_folder_id = candidate.folder_id;
                    let new_name = candidate.name.clone();

                    // Re-key sidecar if same folder.
                    if existing.id == candidate.folder_id {
                        if let Ok(Some(mut sf)) = sidecar::load(Path::new(&candidate.folder_path)) {
                            sidecar::re_key(&mut sf, &existing.name, &new_name);
                            let _ = sidecar::save(Path::new(&candidate.folder_path), &sf);
                        }
                    }
                    // cross-folder sidecar migration deferred.

                    // Move DB row to new location, delete the duplicate new row.
                    let _ = db.rename_file(existing.id, new_folder_id, new_name);
                    let _ = db.delete_file(candidate.id);

                    bump_done(&done_counter, &emitter, root_id, total, &mut last_emit);
                    emit_folder_throttled(&emitter, candidate.folder_id, &mut folder_last_emit);
                    continue;
                }
            }
        }

        // EXIF parsing (only for supported images); a video's date, size and
        // location come from ffprobe instead.
        let ext = thumbnails::ext_of(&candidate.name);
        let mut duration_ms = None;
        let meta = match candidate.kind {
            FileKind::SupportedImage => exif_meta_for(&bytes, ext),
            FileKind::Video => {
                let probe = probe_video(&file_path, &hash);
                duration_ms = probe.duration_ms;
                ExifMeta { taken_at: probe.taken_at, width: probe.width, height: probe.height, gps: probe.gps, ..ExifMeta::default() }
            }
            FileKind::Unsupported => ExifMeta::default(),
        };
        let (taken_at, orientation, width, height) = (meta.taken_at, meta.orientation, meta.width, meta.height);
        let (lat, lon) = meta.gps.map(|(a, b)| (Some(a), Some(b))).unwrap_or((None, None));
        let keywords = meta.keywords;

        let thumb_state = match candidate.kind {
            FileKind::SupportedImage => generate_thumbnail(&bytes, ext, &hash, orientation, &cache_dir, candidate.id),
            FileKind::Video => generate_video_thumbnail(&file_path, &hash, duration_ms, &cache_dir),
            FileKind::Unsupported => ThumbState::None,
        };

        // Write ingest result to DB.
        let ingest = FileIngest {
            duration_ms,
            id: candidate.id,
            hash: hash.clone(),
            taken_at,
            width,
            height,
            orientation,
            lat,
            lon,
            keywords,
            thumb_state,
        };
        if let Err(e) = db.update_file_ingest(ingest) {
            eprintln!("[ingest] update_file_ingest error for {}: {e}", file_path.display());
        }

        emit_folder_throttled(&emitter, candidate.folder_id, &mut folder_last_emit);
        bump_done(&done_counter, &emitter, root_id, total, &mut last_emit);
    }
}

/// Emit `library:folder-changed` for `folder_id` with ~250 ms per-folder throttle.
fn emit_folder_throttled<E: ScanEmitter>(
    emitter: &E,
    folder_id: i64,
    last_emit: &mut HashMap<i64, Instant>,
) {
    let now = Instant::now();
    let entry = last_emit.entry(folder_id).or_insert(Instant::now() - PROGRESS_THROTTLE - Duration::from_millis(1));
    if now.duration_since(*entry) >= PROGRESS_THROTTLE {
        emitter.emit_folder_changed(folder_id);
        *entry = now;
    }
}

fn bump_done<E: ScanEmitter>(
    counter: &Mutex<usize>,
    emitter: &E,
    root_id: i64,
    total: usize,
    last_emit: &mut Instant,
) {
    let done = {
        let mut c = counter.lock().unwrap();
        *c += 1;
        *c
    };
    // Always emit when done==total so the final event is never swallowed by the
    // 250 ms throttle window.
    if done == total || last_emit.elapsed() >= PROGRESS_THROTTLE {
        emitter.emit_progress(root_id, "ingest", done, total);
        *last_emit = Instant::now();
    }
}

// ── EXIF parsing ──────────────────────────────────────────────────────────────

/// Parse EXIF from a prefix (≤128 KiB) of a file.
/// Same logic as `parse_exif_meta` — kamadak-exif works fine on a prefix when
/// the APP1 segment is within it (always true for standard cameras).
/// Falls back to image::ImageReader for a header-only dimension probe on parse failure.
fn parse_exif_prefix(prefix: &[u8]) -> ExifMeta {
    parse_exif_meta(prefix)
}

/// What one EXIF parse yields for the `files` row (`gps`, decimal degrees, is
/// stored alongside the four the scan always stored).
#[derive(Debug, Clone, Default)]
pub(crate) struct ExifMeta {
    pub taken_at: Option<i64>,
    pub orientation: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub gps: Option<(f64, f64)>,
    /// IPTC Keywords and XMP dc:subject, merged.
    pub keywords: Vec<String>,
}

/// Returns `(taken_at_ms, orientation, width, height)` -- the pre-places
/// shape, kept for `edits::render_edited` and the view-orientation callers
/// that only want orientation.
pub(crate) fn parse_exif(bytes: &[u8]) -> (Option<i64>, Option<i64>, Option<i64>, Option<i64>) {
    let m = parse_exif_meta(bytes);
    (m.taken_at, m.orientation, m.width, m.height)
}

/// Full scan-time EXIF parse: dates, orientation, dimensions and GPS.
pub(crate) fn parse_exif_meta(bytes: &[u8]) -> ExifMeta {
    let mut cursor = std::io::Cursor::new(bytes);
    let exif_reader = exif::Reader::new();
    let exif = match exif_reader.read_from_container(&mut cursor) {
        Ok(e) => e,
        Err(_) => {
            // Fall back to image dimensions only (keywords may still be
            // there: IPTC/XMP do not need a parsable EXIF).
            let (w, h) = image_dims(bytes);
            return ExifMeta { width: w, height: h, keywords: embedded_keywords(bytes), ..Default::default() };
        }
    };

    let fields = exif_fields(&exif);
    let (width, height) = match (fields.width, fields.height) {
        (Some(w), Some(h)) => (Some(w), Some(h)),
        _ => image_dims(bytes),
    };
    ExifMeta { width, height, keywords: embedded_keywords(bytes), ..fields }
}

/// What a parsed EXIF carries for the `files` row: date, orientation, the
/// EXIF pixel dimensions (both or neither) and GPS. No keywords.
fn exif_fields(exif: &exif::Exif) -> ExifMeta {
    let taken_at = exif
        .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
        .and_then(|f| {
            if let exif::Value::Ascii(ref v) = f.value {
                v.first()
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .and_then(parse_exif_datetime)
            } else {
                None
            }
        });

    let orientation: Option<i64> = exif
        .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .map(|v| v as i64);

    // Pixel dimensions: try EXIF tags first; fall back to decoding.
    let exif_w = exif
        .get_field(exif::Tag::PixelXDimension, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .map(|v| v as i64);
    let exif_h = exif
        .get_field(exif::Tag::PixelYDimension, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .map(|v| v as i64);

    let (width, height) = match (exif_w, exif_h) {
        (Some(w), Some(h)) => (Some(w), Some(h)),
        _ => (None, None),
    };

    ExifMeta { taken_at, orientation, width, height, gps: parse_gps(exif), keywords: Vec::new() }
}

/// `exif_meta_for` for a HEIC/HEIF: size from the container's `ispe`
/// (post-transform, no pixel decode), date/GPS from the EXIF blob the `heic`
/// crate extracts, keywords from its XMP blob. Orientation is dropped: the
/// decoder already applied the container rotation (`heic` module doc). A
/// truncated prefix (the quick pass) yields whatever the container header and the
/// blobs inside it allow, else defaults.
fn heic_meta(bytes: &[u8]) -> ExifMeta {
    let Some(info) = crate::heic::heic_info(bytes) else {
        return ExifMeta::default();
    };
    let mut meta = info
        .exif
        .and_then(|b| exif::Reader::new().read_raw(b).ok())
        .map(|e| exif_fields(&e))
        .unwrap_or_default();
    meta.orientation = crate::heic::display_orientation(meta.orientation);
    meta.width = Some(info.width as i64);
    meta.height = Some(info.height as i64);
    if let Some(xmp) = info.xmp {
        meta.keywords = crate::faces::xmp::parse_subjects(&xmp);
    }
    meta
}

/// The orientation for fallbacks that only have a file prefix and a name
/// (sidecar face import): a HEIC has none (see `heic_meta`).
pub fn orientation_of(prefix: &[u8], ext: &str) -> Option<i64> {
    if crate::heic::is_heic_ext(ext) { None } else { parse_exif(prefix).1 }
}

/// `parse_exif_meta` for a file of extension `ext`. A Camera RAW is shown through
/// its embedded JPEG, so its width/height are the preview's (the EXIF
/// PixelXDimension of a RAW is the sensor's), while orientation, date and GPS
/// come from the RAW's own EXIF: TIFF-based RAWs (CR2, NEF, ARW, DNG, PEF, ...)
/// parse natively; for the rest (CR3, RAF, ...) the preview's own EXIF is the
/// fallback. Orientation is never taken from a preview that has none -- the RAW's
/// value wins when present.
///
/// A HEIC/HEIF reads through the `heic` crate's blobs (`heic_meta`). A Seattle
/// FilmWorks SFW (sniffed by content) has no EXIF: its width/height are the
/// converted JPEG's.
pub(crate) fn exif_meta_for(bytes: &[u8], ext: &str) -> ExifMeta {
    if crate::heic::is_heic_ext(ext) {
        return heic_meta(bytes);
    }
    if crate::sfw::is_sfw(bytes) {
        // No EXIF in an SFW; the size is the converted JPEG's.
        let (width, height) = crate::sfw::to_jpeg(bytes)
            .ok()
            .and_then(|j| crate::raw_preview::jpeg_dims(&j))
            .map_or((None, None), |(w, h)| (Some(w as i64), Some(h as i64)));
        return ExifMeta { width, height, ..Default::default() };
    }
    if !crate::raw_preview::is_raw_ext(ext) {
        return parse_exif_meta(bytes);
    }
    let mut meta = parse_exif_meta(bytes);
    let Some(preview) = crate::raw_preview::embedded_jpeg(bytes) else {
        return meta;
    };
    if meta.taken_at.is_none() || meta.orientation.is_none() || meta.gps.is_none() {
        let p = parse_exif_meta(preview);
        meta.taken_at = meta.taken_at.or(p.taken_at);
        meta.orientation = meta.orientation.or(p.orientation);
        meta.gps = meta.gps.or(p.gps);
    }
    if let Some((w, h)) = crate::raw_preview::jpeg_dims(preview) {
        meta.width = Some(w as i64);
        meta.height = Some(h as i64);
    }
    meta
}

/// Keywords the file carries: IPTC 2:25 first, then XMP dc:subject, merged
/// case-insensitively in that order.
fn embedded_keywords(bytes: &[u8]) -> Vec<String> {
    let mut all = crate::iptc::keywords_from_jpeg(bytes);
    for s in crate::faces::xmp::subjects_from_jpeg(bytes) {
        if !all.iter().any(|t| t.eq_ignore_ascii_case(&s)) {
            all.push(s);
        }
    }
    all
}

/// EXIF GPS as signed decimal degrees `(lat, lon)`: the three
/// degrees/minutes/seconds rationals folded, the sign from the Ref tag, `None`
/// unless both axes are present. `GPSVersionID` is deliberately not consulted
/// (Picasa's own files carry 0.0.2.2 and others 2.x; being strict here would drop
/// real coordinates).
pub fn parse_gps(exif: &exif::Exif) -> Option<(f64, f64)> {
    use exif::{In, Tag, Value};

    let dms_to_decimal = |field: &exif::Field| -> Option<f64> {
        if let Value::Rational(ref v) = field.value {
            if v.len() < 3 { return None; }
            let deg = if v[0].denom != 0 { v[0].num as f64 / v[0].denom as f64 } else { return None; };
            let min = if v[1].denom != 0 { v[1].num as f64 / v[1].denom as f64 } else { 0.0 };
            let sec = if v[2].denom != 0 { v[2].num as f64 / v[2].denom as f64 } else { 0.0 };
            Some(deg + min / 60.0 + sec / 3600.0)
        } else {
            None
        }
    };
    let first_ascii = |f: &exif::Field| -> Option<u8> {
        if let Value::Ascii(ref v) = f.value { v.first().and_then(|b| b.first().copied()) } else { None }
    };

    let lat = exif.get_field(Tag::GPSLatitude, In::PRIMARY).and_then(dms_to_decimal)?;
    let lat_ref = exif.get_field(Tag::GPSLatitudeRef, In::PRIMARY).and_then(first_ascii).unwrap_or(b'N');
    let lon = exif.get_field(Tag::GPSLongitude, In::PRIMARY).and_then(dms_to_decimal)?;
    let lon_ref = exif.get_field(Tag::GPSLongitudeRef, In::PRIMARY).and_then(first_ascii).unwrap_or(b'E');

    let lat = if lat_ref == b'S' { -lat } else { lat };
    let lon = if lon_ref == b'W' { -lon } else { lon };
    // A camera with no fix sometimes writes 0/0 with refs; that is the Gulf
    // of Guinea, not a location. Out-of-range values are garbage too.
    if (lat == 0.0 && lon == 0.0) || lat.abs() > 90.0 || lon.abs() > 180.0 {
        return None;
    }
    Some((lat, lon))
}

/// Parse EXIF datetime string "YYYY:MM:DD HH:MM:SS" into Unix ms.
fn parse_exif_datetime(s: &str) -> Option<i64> {
    // Format: "2026:07:17 14:30:00"
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u8 = s[5..7].parse().ok()?;
    let day: u8 = s[8..10].parse().ok()?;
    let hour: u8 = s[11..13].parse().ok()?;
    let min: u8 = s[14..16].parse().ok()?;
    let sec: u8 = s[17..19].parse().ok()?;

    // Simple UTC conversion (EXIF has no timezone; treat as local — common practice).
    // Use time crate for correctness.
    use time::{Date, Month, PrimitiveDateTime, Time};
    let month = Month::try_from(month).ok()?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    let time = Time::from_hms(hour, min, sec).ok()?;
    let dt = PrimitiveDateTime::new(date, time);
    // Assume UTC for EXIF (no offset info available).
    let unix_s = dt.assume_utc().unix_timestamp();
    Some(unix_s * 1000)
}

/// Decode just enough of an image to get its dimensions.
fn image_dims(bytes: &[u8]) -> (Option<i64>, Option<i64>) {
    let cursor = std::io::Cursor::new(bytes);
    match image::ImageReader::new(cursor).with_guessed_format().ok().and_then(|r| r.into_dimensions().ok()) {
        Some((w, h)) => (Some(w as i64), Some(h as i64)),
        None => (None, None),
    }
}

// ── Video ─────────────────────────────────────────────────────────────────────

/// Videos ffmpeg or ffprobe could not read this session, by hash. The grid
/// asks again for every cell near the screen that has no thumbnail, and each
/// attempt would start the programs again.
static VIDEO_FAILED: std::sync::LazyLock<Mutex<HashSet<String>>> = std::sync::LazyLock::new(Default::default);

/// ffprobe's facts about a video, or none when it cannot be probed (ffprobe
/// missing, or a file it cannot read). A missing ffprobe is reported once.
fn probe_video(path: &Path, hash: &str) -> crate::video::Probe {
    if VIDEO_FAILED.lock().unwrap().contains(hash) {
        return crate::video::Probe::default();
    }
    match crate::video::probe(path) {
        Ok(p) => p,
        Err(crate::video::ToolError::Missing(name)) => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| eprintln!("[video] {name} not found: videos get no date, size or length"));
            crate::video::Probe::default()
        }
        Err(e) => {
            eprintln!("[video] probe failed for {}: {e}", path.display());
            VIDEO_FAILED.lock().unwrap().insert(hash.to_owned());
            crate::video::Probe::default()
        }
    }
}

/// Write a video's poster frame as its grid thumbnail, at the same
/// content-addressed path a photo's goes to. A failure goes into
/// `VIDEO_FAILED` for the rest of the session.
fn generate_video_thumbnail(path: &Path, hash: &str, duration_ms: Option<i64>, cache_dir: &Path) -> ThumbState {
    let cache_path = thumbnails::cache_path(cache_dir, hash, THUMB_SIZE);
    if cache_path.exists() {
        return ThumbState::Generated;
    }
    if VIDEO_FAILED.lock().unwrap().contains(hash) {
        return ThumbState::None;
    }
    let frame = crate::video::poster(path, crate::video::poster_time_ms(duration_ms), QUALITY_MIN_EDGE);
    let written = frame.map_err(|e| e.to_string()).and_then(|img| {
        let jpeg = thumbnails::encode_thumbnail(&img, THUMB_SIZE).map_err(|e| e.to_string())?;
        thumbnails::write_cache(&cache_path, &jpeg).map_err(|e| e.to_string())
    });
    match written {
        Ok(()) => ThumbState::Generated,
        Err(e) => {
            eprintln!("[video] no poster frame for {}: {e}", path.display());
            VIDEO_FAILED.lock().unwrap().insert(hash.to_owned());
            ThumbState::None
        }
    }
}

/// The grid thumbnail of a trimmed video: a frame at its in-point, at the
/// edited-cache path for `digest`, which the grid prefers over the plain poster.
pub(crate) fn write_trimmed_poster(path: &Path, hash: &str, digest: &str, in_ms: i64, cache_dir: &Path) -> Result<(), String> {
    let img = crate::video::poster(path, in_ms, QUALITY_MIN_EDGE).map_err(|e| e.to_string())?;
    let jpeg = thumbnails::encode_thumbnail(&img, THUMB_SIZE).map_err(|e| e.to_string())?;
    thumbnails::write_cache(&thumbnails::edited_cache_path(cache_dir, hash, THUMB_SIZE, digest), &jpeg).map_err(|e| e.to_string())
}

// ── Thumbnail generation (quality pass) ──────────────────────────────────────

/// Generate a quality thumbnail for `bytes`.  Uses turbojpeg with DCT scaling
/// for JPEG input (much faster than full-resolution decode), falling back to the
/// image crate for non-JPEG formats.
///
/// After writing the content-addressed thumbnail, deletes the quick-cache file
/// for this `file_id` (the protocol now serves from the hash route).
fn generate_thumbnail(
    bytes: &[u8],
    ext: &str,
    hash: &str,
    orientation: Option<i64>,
    cache_dir: &Path,
    _file_id: i64,
) -> ThumbState {
    let cache_path = thumbnails::cache_path(cache_dir, hash, THUMB_SIZE);
    if cache_path.exists() {
        // Already generated — content-addressed cache hit. Do NOT delete the
        // quick-cache file here.  The UI may still be displaying a cell via the
        // id-route URL; deleting the quick file causes a 404 on the next no-cache
        // revalidation (e.g. on alt-tab), reverting the cell to the hourglass
        // placeholder. Quick-cache files are a few KB each; a future GC pass can
        // reap them.
        return ThumbState::Generated;
    }

    // thumbnails::decode_source: a RAW's embedded JPEG preview, turbojpeg
    // DCT-scaled decode first (JPEG only, ~8× faster for 20 MP), the image crate
    // for anything else, the HEIC decoder for HEIC/HEIF.
    let img = match thumbnails::decode_source(bytes, ext, Some(QUALITY_MIN_EDGE)) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("[ingest] image decode error for hash {hash}: {e}");
            return ThumbState::None;
        }
    };

    let img = thumbnails::apply_orientation(img, orientation);

    let thumb_bytes = match thumbnails::encode_thumbnail(&img, THUMB_SIZE) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[ingest] thumbnail encode error for hash {hash}: {e}");
            return ThumbState::None;
        }
    };

    if let Err(e) = thumbnails::write_cache(&cache_path, &thumb_bytes) {
        eprintln!("[ingest] write cache error for hash {hash}: {e}");
        return ThumbState::None;
    }

    // Intentionally do NOT delete the quick-cache file. The id-route URL for this
    // cell is no-cache; the browser will revalidate it. As long as the quick file
    // exists it serves instantly instead of 404-ing. A future maintenance sweep
    // can remove stale quick files once the UI has confirmed it has switched all
    // cells to the hash-addressed URL.

    ThumbState::Generated
}

/// Generate a 1280-px viewer thumbnail for `bytes`.  Uses the same quality
/// pipeline as `generate_thumbnail` (turbojpeg DCT scaling + Lanczos3 resize)
/// with a larger decode target (≥2× 1280 = 2560 px).  Non-JPEG input falls
/// back to the image crate.
///
/// Content-addressed under `thumbs/1280/<2 hash chars>/<hash>.jpg`, which is
/// the same layout as 256 but under a different size directory — `cache_path`
/// already parameterises the size.
fn generate_view_thumbnail(
    bytes: &[u8],
    ext: &str,
    hash: &str,
    orientation: Option<i64>,
    cache_dir: &Path,
) -> bool {
    let cache_path = thumbnails::cache_path(cache_dir, hash, VIEW_THUMB_SIZE);
    if cache_path.exists() {
        return true;
    }

    let img = match thumbnails::decode_source(bytes, ext, Some(VIEW_MIN_EDGE)) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("[viewer] image decode error for hash {hash}: {e}");
            return false;
        }
    };

    let img = thumbnails::apply_orientation(img, orientation);

    let thumb_bytes = match thumbnails::encode_thumbnail(&img, VIEW_THUMB_SIZE) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[viewer] encode error for hash {hash}: {e}");
            return false;
        }
    };

    if let Err(e) = thumbnails::write_cache(&cache_path, &thumb_bytes) {
        eprintln!("[viewer] write cache error for hash {hash}: {e}");
        return false;
    }

    true
}

/// Why `ensure_view_thumb` failed. `Missing` is split out from `Other` so the
/// viewer can tell "the photo is gone" apart from any other read/decode failure
/// and offer a reconcile instead of a plain error.
#[derive(Debug)]
pub enum ViewThumbError {
    /// The original is not on disk, or the row is already gone. The row
    /// case is the common one in practice: the watcher reconciles a removal
    /// within a second, but the viewer's own list is a snapshot taken when
    /// it opened, so stepping onto the vanished photo asks for a row that
    /// no longer exists. The disk check uses `try_exists` right after
    /// `file_path` is built; an I/O error from that check (permissions, a
    /// disconnected mount) is treated as "present" so the `std::fs::read`
    /// below is the one that reports it.
    Missing,
    Other(String),
}

/// Front-queue a 1280 viewer thumbnail for one file.
///
/// Steps:
///   1. Look up the file row (via read pool).  If not found, return early.
///   2. If `files.hash` is NULL, read the full file, compute SHA-1, and persist
///      it to `files.hash` before proceeding (opening a photo in the viewer
///      usually warms its hash before the user can rate it).
///   3. Generate the 1280 thumbnail if it does not already exist.
///
/// This is intentionally synchronous (runs on an async pool thread); the file
/// read is done once and the result is cached on disk.  Returns `Ok(())` on
/// success, `Err` if the file cannot be read or is unsupported.
pub fn ensure_view_thumb(db: &Db, file_id: i64, cache_dir: &Path) -> Result<(), ViewThumbError> {
    use sha1::{Digest, Sha1};

    // ── Step 1: resolve the file row ─────────────────────────────────────────
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| ViewThumbError::Other(format!("DB error: {e}")))?;

    let meta = match meta {
        Some(m) => m,
        None => return Err(ViewThumbError::Missing),
    };

    // Quick pass may not have set kind yet; check via the full row path.
    // We only need orientation for the thumbnail — fetch it cheaply.
    let file_path = std::path::PathBuf::from(&meta.folder_path).join(&meta.name);

    // The original may have been deleted, moved to trash, or the volume it lived
    // on unmounted. Check before touching it so that case is reported distinctly
    // from a read failure on a file that IS there.
    if let Ok(false) = file_path.try_exists() {
        return Err(ViewThumbError::Missing);
    }

    // A video has no view image yet. Its hash comes from its two ends, so
    // the whole file is never read here.
    if crate::video::is_video_name(&meta.name) {
        if meta.hash.is_none() {
            let hash = crate::file_hash(&file_path)
                .map_err(|e| ViewThumbError::Other(format!("cannot read {}: {e}", file_path.display())))?;
            db.set_file_hash(file_id, hash)
                .map_err(|e| ViewThumbError::Other(format!("DB error persisting hash: {e}")))?;
        }
        return Err(ViewThumbError::Other(format!("{} is a video", meta.name)));
    }

    // ── Step 2: ensure hash exists ────────────────────────────────────────────
    let hash = if let Some(h) = meta.hash {
        h
    } else {
        // Read the file once — we need the bytes for both hash and thumbnail.
        let bytes = std::fs::read(&file_path)
            .map_err(|e| ViewThumbError::Other(format!("cannot read {}: {e}", file_path.display())))?;
        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let hash = format!("{:x}", hasher.finalize());
        db.set_file_hash(file_id, hash.clone())
            .map_err(|e| ViewThumbError::Other(format!("DB error persisting hash: {e}")))?;
        // Generate the 1280 thumbnail using the bytes we already have.
        // Parse orientation from EXIF so the viewer thumbnail is upright.
        let orientation = exif_meta_for(&bytes, thumbnails::ext_of(&meta.name)).orientation;
        return view_thumb_result(generate_view_thumbnail(&bytes, thumbnails::ext_of(&meta.name), &hash, orientation, cache_dir), &meta.name);
    };

    // Hash already present — check whether the 1280 thumbnail already exists.
    let cache_path = thumbnails::cache_path(cache_dir, &hash, VIEW_THUMB_SIZE);
    if cache_path.exists() {
        return Ok(());
    }

    // Need to read the file to generate the thumbnail.
    let bytes = std::fs::read(&file_path)
        .map_err(|e| ViewThumbError::Other(format!("cannot read {}: {e}", file_path.display())))?;
    let orientation = exif_meta_for(&bytes, thumbnails::ext_of(&meta.name)).orientation;
    view_thumb_result(generate_view_thumbnail(&bytes, thumbnails::ext_of(&meta.name), &hash, orientation, cache_dir), &meta.name)
}

/// Returns a file's content hash, computing and persisting it first when
/// the row has none.
///
/// This is the viewer's on-the-spot rule applied to a known file id, used by
/// `face_files` once a `face_scans.last_path` hint has located the file.
/// `ensure_view_thumb` keeps its own copy of the hashing step because it reads
/// the bytes once for both the hash and the thumbnail.
pub fn ensure_hash(db: &Db, file_id: i64) -> Result<String, ViewThumbError> {
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| ViewThumbError::Other(format!("DB error: {e}")))?
        .ok_or(ViewThumbError::Missing)?;
    if let Some(h) = meta.hash {
        return Ok(h);
    }
    let file_path = std::path::PathBuf::from(&meta.folder_path).join(&meta.name);
    if let Ok(false) = file_path.try_exists() {
        return Err(ViewThumbError::Missing);
    }
    let hash = crate::file_hash(&file_path)
        .map_err(|e| ViewThumbError::Other(format!("cannot read {}: {e}", file_path.display())))?;
    db.set_file_hash(file_id, hash.clone())
        .map_err(|e| ViewThumbError::Other(format!("DB error persisting hash: {e}")))?;
    Ok(hash)
}

/// A failed viewer thumbnail is silent for ordinary files (the cell keeps its
/// placeholder), but a Camera RAW with no readable embedded preview gets a clear
/// error: there is nothing to show and nothing to retry. The same goes for a HEIC
/// the decoder refuses -- corrupt, an unsupported variant, or over its size
/// limit.
fn view_thumb_result(generated: bool, name: &str) -> Result<(), ViewThumbError> {
    let ext = thumbnails::ext_of(name);
    if !generated && crate::raw_preview::is_raw_ext(ext) {
        return Err(ViewThumbError::Other(format!("{name}: RAW file has no embedded JPEG preview")));
    }
    if !generated && crate::heic::is_heic_ext(ext) {
        return Err(ViewThumbError::Other(format!(
            "{name}: HEIC could not be decoded (corrupt, unsupported variant, or over the size limit)"
        )));
    }
    Ok(())
}

// ── Watcher-friendly single-folder scan ──────────────────────────────────────

/// Reconcile and quick-pass a single folder without doing a full root walk.
///
/// Used by the watcher when it detects changes in a specific folder.  Does NOT
/// hold the scan_lock (these are small, can run concurrently with full scans).
///
/// Steps:
///   1. Check the root is still online (cheap: just test root path existence and
///      the marker child, same logic as check_root_online).
///   2. Stat the folder's files (read_dir only — no walkdir full-tree walk).
///   3. Upsert/reconcile the folder rows.
///   4. Re-read sidecar if its mtime changed.
///   5. Run the quick pass for JUST that folder's candidates.
///   6. Emit `library:folder-changed`.
///
///   NO quality work.  NO scan:progress events.
pub fn scan_folder<E: ScanEmitter>(
    db: &Db,
    emitter: &E,
    root_id: i64,
    root_path: &Path,
    folder_path: &Path,
    cache_dir: &Path,
    ignored: &HashSet<PathBuf>,
) {
    // `filter_entry` in run_scan keeps an ignored subtree out of a full walk, but
    // the watcher can call scan_folder directly on a folder (an event landing
    // squarely on it, not on a walked ancestor), so the same rule needs its own
    // check here.
    if crate::scan_rules::is_ignored(folder_path, ignored) {
        eprintln!("[scanner] scan_folder skipped: {} is ignored", folder_path.display());
        return;
    }

    // ── Offline check (cheap) ────────────────────────────────────────────────
    // Only check root path existence and the marker — avoid a DB read of all
    // folder rows by checking the root path directly.
    if !root_path.exists() {
        let _ = db.set_root_online(root_id, false);
        eprintln!(
            "[scanner] scan_folder skipped: root {} offline (path gone)",
            root_path.display()
        );
        return;
    }

    // ── Upsert the folder row (and read back its sidecar_mtime) ──────────────
    let (folder_id, db_sidecar_mtime) = match db.upsert_folder_meta(root_id, folder_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[scanner] scan_folder upsert_folder error: {e}");
            return;
        }
    };

    // ── Stat the folder's files ──────────────────────────────────────────────
    let read_dir_iter = match std::fs::read_dir(folder_path) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The folder itself is gone -- this is how a whole-subtree delete
            // shows up here: the watcher attributes the deleted files' events to
            // this folder, upsert_folder_meta above just recreated/kept its row,
            // and now read_dir confirms the path itself no longer exists. Without
            // this, the row (and any file rows in it) would linger until the next
            // full run_scan.
            eprintln!(
                "[scanner] scan_folder: {} is gone, pruning folder {folder_id}",
                folder_path.display()
            );
            prune_gone_folder(db, emitter, folder_id);
            return;
        }
        Err(e) => {
            eprintln!(
                "[scanner] scan_folder read_dir {} error: {e}",
                folder_path.display()
            );
            return;
        }
    };

    let mut disk_names: HashSet<String> = HashSet::new();
    let mut stats: Vec<FileStat> = Vec::new();

    for entry in read_dir_iter.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Skip hidden files and non-media.
        if name.starts_with('.') {
            continue;
        }
        let kind = match classify_extension(&name) {
            Some(k) => k,
            None => continue,
        };
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        disk_names.insert(name.clone());
        stats.push(FileStat { folder_id, name, size, mtime, kind });
    }

    // ── Upsert stat rows ─────────────────────────────────────────────────────
    // Must run before applying sidecar meta below — the file rows have to exist
    // first, or the metadata UPDATE matches nothing (see the same fix in
    // run_scan; the disposable-cache invariant depends on this ordering).
    if !stats.is_empty() {
        if let Err(e) = db.upsert_files_stat(stats) {
            eprintln!("[scanner] scan_folder upsert_files_stat error: {e}");
        }
    }

    // Stamp/prune orphaned sidecar entries before reading the sidecar mtime
    // below, so a rewrite here is picked up by this same scan.
    reconcile_sidecar_orphans(folder_path, &disk_names);

    // ── Sidecar reload ───────────────────────────────────────────────────────
    let sidecar_path = folder_path.join(".qicasa.json");
    let disk_sidecar_mtime = sidecar_path
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);

    if disk_sidecar_mtime != db_sidecar_mtime {
        if let Ok(Some(sf)) = crate::sidecar::load(folder_path) {
            let metas: Vec<crate::types::SidecarMeta> = sf
                .files
                .iter()
                .map(|(n, entry)| crate::types::SidecarMeta {
                    name: n.clone(),
                    rating: entry.rating as i64,
                    caption: entry.caption.clone(),
                    hidden: entry.hidden,
                    date_override: entry.taken.as_deref().and_then(crate::sidecar::datetime_to_ms),
                    updated_at: entry.updated.as_deref().map(crate::rfc3339_to_ms),
                    tags: entry.tag_list(),
                    location: entry.location.as_ref().map(|l| (l.lat, l.lon, l.source.clone())),
                    has_edits: entry.has_edits(),
                    edit_digest: entry.edit_digest(),
                })
                .collect();
            if !metas.is_empty() {
                let _ = db.apply_sidecar_meta(folder_id, metas);
            }
            // Cache the folder override the same way run_scan's reconcile does.
            let (name, date_ms, description, hidden) = match &sf.folder {
                Some(fm) => (fm.name.clone(), fm.date.as_deref().and_then(crate::sidecar::date_to_ms), fm.description.clone(), fm.hidden),
                None => (None, None, None, false),
            };
            let _ = db.set_folder_meta(folder_id, name, date_ms, description, hidden);
        }
        let _ = db.set_folder_sidecar_mtime(folder_id, disk_sidecar_mtime);
    }

    // ── Reconcile (delete gone files) ────────────────────────────────────────
    reconcile_folder(db, emitter, folder_id, &disk_names);

    // Update last_scanned.
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let _ = db.set_folder_last_scanned(folder_id, now_ms);

    // ── Quick pass for this folder only ──────────────────────────────────────
    let candidates = match db.list_files_needing_quick_in_folder(folder_id) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[scanner] scan_folder list_files_needing_quick_in_folder error: {e}");
            vec![]
        }
    };

    if !candidates.is_empty() {
        let total = candidates.len();
        eprintln!("[scanner] scan_folder quick pass: {total} files in {}", folder_path.display());
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(candidates)));
        let done_counter = Arc::new(Mutex::new(0usize));
        let n_workers = QUICK_PASS_THREADS.min(total);
        let mut handles = Vec::new();
        for _ in 0..n_workers {
            let queue = Arc::clone(&queue);
            let db = db.clone();
            let emitter = emitter.clone();
            let cache_dir = cache_dir.to_owned();
            let done_counter = Arc::clone(&done_counter);
            handles.push(thread::spawn(move || {
                quick_worker(queue, db, emitter, root_id, cache_dir, done_counter, total);
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    }

    // ── Emit folder-changed ──────────────────────────────────────────────────
    emitter.emit_folder_changed(folder_id);
}

// ── On-demand quality pool (ensure_thumbs) ──────────────────────────────

/// Number of worker threads for the on-demand quality pool.
/// 2 workers — this is interactive trickle, not bulk throughput.
const ENSURE_QUALITY_WORKERS: usize = 2;

// ── No-progress emitter wrapper ──────────────────────────────────────────────

/// Wraps any `ScanEmitter` and forwards `emit_folder_changed` calls, but
/// silently drops all `emit_progress` calls.
///
/// Used by `ensure_quality` so that on-demand quality work does not pollute the
/// status bar with "ingest" scan:progress events that carry a bogus root_id=0.
#[derive(Clone)]
struct FolderOnlyEmitter<E: ScanEmitter>(E);

impl<E: ScanEmitter> ScanEmitter for FolderOnlyEmitter<E> {
    fn emit_progress(&self, _root_id: i64, _phase: &'static str, _done: usize, _total: usize) {
        // Intentionally drop progress events from on-demand quality work.
    }
    fn emit_folder_changed(&self, folder_id: i64) {
        self.0.emit_folder_changed(folder_id);
    }
}

/// Front-queue `candidates` for quality processing, starting or reusing an
/// on-demand worker pool stored in `queue_slot`.
///
/// Behaviour:
///   (a) If the slot already holds a live queue, call `push_front` to move the
///       candidates to the front of the existing work — workers are already
///       running and will pick them up without any new threads.
///   (b) If the slot is empty, create a new queue with the candidates, store it
///       in the slot, and spawn `ENSURE_QUALITY_WORKERS` workers that run the
///       same quality worker loop used by `run_ingest_pass`.  When the queue
///       drains, workers close the queue and clear the slot (guarded with
///       `Arc::ptr_eq` so a concurrent scan's queue is not clobbered).
///
/// On-demand ensure_quality emits NO scan:progress events — only
/// `library:folder-changed` is forwarded.  This prevents bogus "ingest 1/5"
/// events from polluting the status bar with a root_id=0 sentinel.
///
/// `folders_with_deletions` is empty for on-demand calls — rename detection
/// is only triggered during a full scan.
pub fn ensure_quality<E: ScanEmitter>(
    db: Db,
    emitter: E,
    cache_dir: PathBuf,
    queue_slot: &Arc<Mutex<Option<Arc<IngestQueue>>>>,
    candidates: Vec<IngestCandidate>,
) {
    if candidates.is_empty() {
        return;
    }

    // Wrap the emitter to suppress scan:progress events.
    let emitter = FolderOnlyEmitter(emitter);

    let mut slot_guard = queue_slot.lock().unwrap();

    if let Some(existing_queue) = slot_guard.as_ref().cloned() {
        // Case (a): a queue exists — push to its front and let running workers pick up.
        drop(slot_guard); // release lock before the (possibly slow) push_front
        existing_queue.push_front(candidates);
        return;
    }

    // Case (b): no live queue — create one, store in slot, spawn workers.
    let q = IngestQueue::new(candidates);
    *slot_guard = Some(Arc::clone(&q));
    drop(slot_guard);

    let folders_with_deletions: HashSet<i64> = HashSet::new();
    let folders_with_deletions = Arc::new(folders_with_deletions);
    let total = q.len();
    let done_counter = Arc::new(Mutex::new(0usize));
    // root_id sentinel: 0 — on-demand workers are not tied to a single root.
    // Progress events are suppressed by FolderOnlyEmitter anyway.
    let root_id: i64 = 0;

    let mut handles = Vec::new();
    for _ in 0..ENSURE_QUALITY_WORKERS.min(total) {
        let queue = Arc::clone(&q);
        let db = db.clone();
        let emitter = emitter.clone();
        let cache_dir = cache_dir.clone();
        let done_counter = Arc::clone(&done_counter);
        let folders_with_deletions = Arc::clone(&folders_with_deletions);

        let handle = thread::spawn(move || {
            ingest_worker(
                queue,
                db,
                emitter,
                root_id,
                cache_dir,
                done_counter,
                total,
                folders_with_deletions,
            );
        });
        handles.push(handle);
    }

    // Signal no more items will be added to this queue, then wait for workers
    // in a detached thread so we don't block the caller.
    let slot_ref = Arc::clone(queue_slot);
    thread::spawn(move || {
        q.close();
        for h in handles {
            let _ = h.join();
        }
        // Clear the slot only if it still holds OUR queue.
        let mut guard = slot_ref.lock().unwrap();
        if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &q)) {
            *guard = None;
        }
    });
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// GPS round trip through little_exif (the write path the export uses) into
    /// `parse_exif_meta`: DMS folds to signed decimal degrees, and a no-fix 0/0
    /// is not a location.
    #[test]
    fn parse_exif_meta_reads_gps_and_rejects_null_island() {
        use little_exif::{exif_tag::ExifTag, filetype::FileExtension, metadata::Metadata, rational::uR64};
        let r = |n: u32, d: u32| uR64 { nominator: n, denominator: d };
        let jpeg = || {
            let img = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
            let mut bytes = Vec::new();
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
                .unwrap();
            bytes
        };

        // 33°52'7.55" S, 151°12'33.48" E -- Sydney.
        let mut bytes = jpeg();
        let mut m = Metadata::new();
        m.set_tag(ExifTag::GPSLatitudeRef("S".to_owned()));
        m.set_tag(ExifTag::GPSLatitude(vec![r(33, 1), r(52, 1), r(755, 100)]));
        m.set_tag(ExifTag::GPSLongitudeRef("E".to_owned()));
        m.set_tag(ExifTag::GPSLongitude(vec![r(151, 1), r(12, 1), r(3348, 100)]));
        m.write_to_vec(&mut bytes, FileExtension::JPEG).unwrap();
        let (lat, lon) = parse_exif_meta(&bytes).gps.expect("gps parsed");
        assert!((lat + 33.868764).abs() < 1e-5, "lat {lat}");
        assert!((lon - 151.209300).abs() < 1e-5, "lon {lon}");

        let mut bytes = jpeg();
        let mut m = Metadata::new();
        m.set_tag(ExifTag::GPSLatitudeRef("N".to_owned()));
        m.set_tag(ExifTag::GPSLatitude(vec![r(0, 1), r(0, 1), r(0, 1)]));
        m.set_tag(ExifTag::GPSLongitudeRef("E".to_owned()));
        m.set_tag(ExifTag::GPSLongitude(vec![r(0, 1), r(0, 1), r(0, 1)]));
        m.write_to_vec(&mut bytes, FileExtension::JPEG).unwrap();
        assert_eq!(parse_exif_meta(&bytes).gps, None);

        assert_eq!(parse_exif_meta(&jpeg()).gps, None, "no EXIF at all");
    }

    #[test]
    fn classify_extension_supported() {
        assert_eq!(classify_extension("photo.JPG"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("photo.jpeg"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("img.PNG"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("anim.gif"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("img.webp"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("scan.tif"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("scan.tiff"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("old.bmp"), Some(FileKind::SupportedImage));
    }

    #[test]
    fn classify_extension_raw_is_supported_via_preview() {
        assert_eq!(classify_extension("raw.CR2"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("a.cr3"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension("a.RAF"), Some(FileKind::SupportedImage));
    }

    #[test]
    fn classify_extension_unsupported() {
        assert_eq!(classify_extension("iphone.heic"), Some(FileKind::SupportedImage));
        assert_eq!(classify_extension_with("video.mp4", true), Some(FileKind::Video));
        assert_eq!(classify_extension_with("video.MOV", true), Some(FileKind::Video));
    }

    #[test]
    fn classify_extension_skips_videos_unless_included() {
        assert_eq!(classify_extension_with("video.mp4", false), None);
        assert_eq!(classify_extension_with("video.MKV", false), None);
        assert_eq!(classify_extension_with("photo.jpg", false), Some(FileKind::SupportedImage));
    }

    #[test]
    fn classify_extension_non_media_is_none() {
        assert_eq!(classify_extension("readme.txt"), None);
        assert_eq!(classify_extension("archive.zip"), None);
        assert_eq!(classify_extension("script.sh"), None);
        assert_eq!(classify_extension(".qicasa.json"), None);
    }

    #[test]
    fn parse_exif_datetime_valid() {
        let ms = parse_exif_datetime("2026:07:17 14:30:00").unwrap();
        // Should be a positive number in a reasonable range.
        assert!(ms > 1_000_000_000_000); // After 2001
        assert!(ms < 2_000_000_000_000); // Before 2033
    }

    #[test]
    fn parse_exif_datetime_invalid_returns_none() {
        assert!(parse_exif_datetime("not a date").is_none());
        assert!(parse_exif_datetime("").is_none());
    }

    // ── IngestQueue tests ─────────────────────────────────────────────────────

    fn make_candidate(folder_id: i64, name: &str) -> IngestCandidate {
        IngestCandidate {
            id: 0,
            folder_id,
            name: name.to_string(),
            folder_path: format!("/test/{folder_id}"),
            kind: crate::types::FileKind::SupportedImage,
        }
    }

    #[test]
    fn ingest_queue_prioritize_moves_folder_to_front() {
        // Queue: [folder=1 "a", folder=2 "b", folder=1 "c", folder=3 "d"]
        // After prioritize(2): [folder=2 "b", folder=1 "a", folder=1 "c", folder=3 "d"]
        let candidates = vec![
            make_candidate(1, "a"),
            make_candidate(2, "b"),
            make_candidate(1, "c"),
            make_candidate(3, "d"),
        ];
        let queue = IngestQueue::new(candidates);
        queue.prioritize_folder(2);
        queue.close();

        let order: Vec<(i64, String)> = std::iter::from_fn(|| queue.pop())
            .map(|c| (c.folder_id, c.name))
            .collect();

        // folder=2 must come first.
        assert_eq!(order[0], (2, "b".to_string()));
        // The remaining order preserves the original relative order.
        assert_eq!(order[1], (1, "a".to_string()));
        assert_eq!(order[2], (1, "c".to_string()));
        assert_eq!(order[3], (3, "d".to_string()));
    }

    #[test]
    fn ingest_queue_prioritize_unknown_folder_is_noop() {
        let candidates = vec![
            make_candidate(1, "x"),
            make_candidate(2, "y"),
        ];
        let queue = IngestQueue::new(candidates);
        // Prioritize a folder_id that doesn't exist — should not panic or reorder.
        queue.prioritize_folder(99);
        queue.close();

        let names: Vec<String> = std::iter::from_fn(|| queue.pop())
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["x", "y"]);
    }

    #[test]
    fn ingest_queue_prioritize_no_scan_running_is_noop() {
        // Queue is already closed (simulates no scan running).
        let queue = IngestQueue::new(vec![]);
        queue.close();
        // Should not panic.
        queue.prioritize_folder(42);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn ingest_queue_drain_order_without_prioritize() {
        let candidates = vec![
            make_candidate(1, "first"),
            make_candidate(2, "second"),
            make_candidate(3, "third"),
        ];
        let queue = IngestQueue::new(candidates);
        queue.close();

        let names: Vec<String> = std::iter::from_fn(|| queue.pop())
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["first", "second", "third"]);
    }

    // ── push_front tests ────────────────────────────────────────────────

    /// push_front: items appear at the front in the given order; existing items
    /// are pushed back.
    #[test]
    fn push_front_prepends_in_order() {
        // Start with [existing1, existing2].
        let mut c1 = make_candidate(1, "existing1"); c1.id = 10;
        let mut c2 = make_candidate(1, "existing2"); c2.id = 11;
        let queue = IngestQueue::new(vec![c1, c2]);

        // push_front [new1 (id=1), new2 (id=2)] → front should be [new1, new2, existing1, existing2].
        let mut n1 = make_candidate(2, "new1"); n1.id = 1;
        let mut n2 = make_candidate(2, "new2"); n2.id = 2;
        queue.push_front(vec![n1, n2]);

        queue.close();

        let names: Vec<String> = std::iter::from_fn(|| queue.pop())
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["new1", "new2", "existing1", "existing2"]);
    }

    /// push_front: items whose id is already in the queue are silently skipped
    /// (no duplicates).
    #[test]
    fn push_front_deduplicates_by_id() {
        // Start with [a (id=10), b (id=11), c (id=12)].
        let mut a = make_candidate(1, "a"); a.id = 10;
        let mut b = make_candidate(1, "b"); b.id = 11;
        let mut c = make_candidate(1, "c"); c.id = 12;
        let queue = IngestQueue::new(vec![a, b, c]);

        // push_front with id=11 (already queued) and id=99 (new).
        let mut dup = make_candidate(1, "b_dup"); dup.id = 11; // duplicate id
        let mut new = make_candidate(1, "new");  new.id = 99;
        queue.push_front(vec![dup, new]);

        queue.close();

        let names: Vec<String> = std::iter::from_fn(|| queue.pop())
            .map(|c| c.name)
            .collect();
        // "b_dup" (id=11) should NOT appear; "new" (id=99) should appear at front.
        assert_eq!(names.len(), 4, "expected 4 items (new + a + b + c)");
        assert_eq!(names[0], "new");
        assert!(!names.contains(&"b_dup".to_string()), "duplicate id must be skipped");
        assert!(names.contains(&"b".to_string()), "original 'b' must still be present");
    }

    /// push_front on an empty queue wakes workers and delivers work in order.
    #[test]
    fn push_front_on_empty_queue_wakes_workers() {
        let queue = IngestQueue::new_empty();

        // Spawn a worker that drains the queue.
        let q = Arc::clone(&queue);
        let handle = thread::spawn(move || {
            let mut names = Vec::new();
            while let Some(c) = q.pop() {
                names.push(c.name.clone());
            }
            names
        });

        // Give the worker thread time to start and block.
        thread::sleep(Duration::from_millis(10));

        // Push items — the worker should wake and process them.
        let mut i1 = make_candidate(1, "alpha"); i1.id = 1;
        let mut i2 = make_candidate(1, "beta");  i2.id = 2;
        queue.push_front(vec![i1, i2]);

        // Close the queue so the worker exits after draining.
        queue.close();

        let names = handle.join().unwrap();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    // ── Quick-pass idempotence ────────────────────────────────────────

    /// Running the quick pass twice on a directory where no file has an embedded
    /// thumbnail must produce ZERO candidates on the second run.
    ///
    /// Simulated by: (a) upsert a file with thumb_state=0, (b) run the quick
    /// worker logic (manually: mark as NoEmbedded), (c) assert that
    /// list_files_needing_quick returns nothing.
    #[test]
    fn quick_pass_idempotent_for_no_embedded_files() {
        use tempfile::TempDir;
        use crate::db::Db;
        use crate::types::{FileKind, FileStat, FileQuick, ThumbState};

        let work_dir = TempDir::new().unwrap();
        let db_path = work_dir.path().join("test.db");
        let db = Db::open(&db_path).unwrap();

        let root_id = db.add_root(std::path::Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, std::path::Path::new("/r/pics")).unwrap();

        // Insert two files with thumb_state=0 (just stat-passed).
        let ids = db.upsert_files_stat(vec![
            FileStat { folder_id, name: "stock1.jpg".into(), size: 1, mtime: 1, kind: FileKind::SupportedImage },
            FileStat { folder_id, name: "stock2.jpg".into(), size: 2, mtime: 2, kind: FileKind::SupportedImage },
        ]).unwrap();

        // First quick pass: verify both are candidates.
        let first_run = db.list_files_needing_quick(root_id).unwrap();
        assert_eq!(first_run.len(), 2, "both files should need quick pass on first run");

        // Simulate quick worker finding no embedded thumbnail → sets NoEmbedded.
        db.update_file_quick_batch(vec![
            FileQuick { keywords: Vec::new(), id: ids[0], taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None, thumb_state: ThumbState::NoEmbedded },
            FileQuick { keywords: Vec::new(), id: ids[1], taken_at: None, width: None, height: None, orientation: None, lat: None, lon: None, thumb_state: ThumbState::NoEmbedded },
        ]).unwrap();

        // Second quick pass: ZERO candidates (idempotent).
        let second_run = db.list_files_needing_quick(root_id).unwrap();
        assert_eq!(second_run.len(), 0, "no files should need quick pass on second run (idempotent)");
    }

    /// The quick pass must delete a STALE quick-cache file (thumbs/q/<id>.jpg)
    /// for a thumb-less file, so the id-route can't serve another photo's
    /// thumbnail left over from a prior DB that mapped this id differently.
    #[test]
    fn quick_pass_removes_stale_quick_cache_for_thumbless_file() {
        use tempfile::TempDir;
        use crate::db::Db;
        use crate::types::{FileKind, FileStat};
        use image::{DynamicImage, ImageFormat};

        let work = TempDir::new().unwrap();
        let pics = work.path().join("pics");
        std::fs::create_dir(&pics).unwrap();

        // A solid-colour JPEG carries no embedded EXIF thumbnail → NoEmbedded.
        let jpeg = {
            let img = image::RgbImage::from_pixel(8, 6, image::Rgb([9u8, 9, 9]));
            let mut buf = Vec::new();
            DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)
                .unwrap();
            buf
        };
        let fname = "thumbless.jpg";
        std::fs::write(pics.join(fname), &jpeg).unwrap();

        let db = Db::open(&work.path().join("test.db")).unwrap();
        let root_id = db.add_root(&pics, None).unwrap();
        let folder_id = db.upsert_folder(root_id, &pics).unwrap();
        let ids = db
            .upsert_files_stat(vec![FileStat {
                folder_id,
                name: fname.into(),
                size: jpeg.len() as i64,
                mtime: 1,
                kind: FileKind::SupportedImage,
            }])
            .unwrap();
        let file_id = ids[0];

        // Pre-place a stale quick-cache file for this id (as if from a prior DB).
        let cache_dir = work.path().join("cache");
        let stale = thumbnails::quick_cache_path(&cache_dir, file_id);
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"STALE-OTHER-PHOTO").unwrap();
        assert!(stale.exists());

        run_quick_pass(&db, &NoopEmitter, root_id, &cache_dir);

        assert!(
            !stale.exists(),
            "stale quick-cache file must be deleted for a thumb-less file"
        );
    }

    // ── Final progress emission ───────────────────────────────────────

    /// bump_done always emits on the final item regardless of the 250 ms throttle.
    ///
    /// Uses a CollectingEmitter that records every progress event.
    #[test]
    fn bump_done_always_emits_when_done_equals_total() {
        use std::sync::{Arc, Mutex};

        // Collecting emitter that records (done, total) pairs.
        #[derive(Clone)]
        struct CollectingEmitter(Arc<Mutex<Vec<(usize, usize)>>>);
        impl ScanEmitter for CollectingEmitter {
            fn emit_progress(&self, _root_id: i64, _phase: &'static str, done: usize, total: usize) {
                self.0.lock().unwrap().push((done, total));
            }
            fn emit_folder_changed(&self, _folder_id: i64) {}
        }

        let events: Arc<Mutex<Vec<(usize, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        let emitter = CollectingEmitter(Arc::clone(&events));

        let counter = Mutex::new(0usize);
        let total = 5usize;
        // Set last_emit very recently so the throttle would normally suppress events.
        let mut last_emit = Instant::now();

        // Call bump_done for each of 5 items.  The throttle should suppress most,
        // but the final call (done==5==total) MUST emit.
        for _ in 0..total {
            bump_done(&counter, &emitter, 0, total, &mut last_emit);
        }

        let recorded = events.lock().unwrap();
        // At minimum the final event (done=5, total=5) must be present.
        assert!(
            recorded.iter().any(|&(d, t)| d == total && t == total),
            "final done==total event must always be emitted; got: {recorded:?}"
        );
    }

    // ── ensure_quality test ─────────────────────────────────────────────

    /// ensure_quality creates a worker pool and generates thumbnails for a temp
    /// JPEG.  After joining (via waiting for the slot to clear), the quality
    /// thumbnail must exist on disk.
    #[test]
    fn ensure_quality_generates_thumb_for_temp_jpeg() {
        use std::path::Path;
        use image::{DynamicImage, ImageFormat};
        use tempfile::TempDir;
        use crate::db::Db;
        use crate::types::{FileKind, FileStat, ThumbState};

        // ── Setup: temp dirs, DB, a real JPEG on disk ─────────────────────────
        let work_dir = TempDir::new().unwrap();
        let cache_dir = work_dir.path().join("cache");
        let db_path = work_dir.path().join("test.db");
        std::fs::create_dir_all(&cache_dir).unwrap();

        // Tiny JPEG written to disk so the ingest worker can read it.
        let jpeg_dir = work_dir.path().join("photos");
        std::fs::create_dir_all(&jpeg_dir).unwrap();
        let jpeg_path = jpeg_dir.join("test.jpg");
        {
            let img = image::RgbImage::from_pixel(8, 6, image::Rgb([200u8, 100, 50]));
            let dyn_img = DynamicImage::ImageRgb8(img);
            let mut buf = Vec::new();
            dyn_img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();
            std::fs::write(&jpeg_path, &buf).unwrap();
        }

        // Open DB and insert a file row for the JPEG.
        let db = Db::open(&db_path).unwrap();
        let root_id = db.add_root(Path::new("/r"), None).unwrap();
        let folder_id = db.upsert_folder(root_id, &jpeg_dir).unwrap();
        let ids = db.upsert_files_stat(vec![FileStat {
            folder_id,
            name: "test.jpg".into(),
            size: 100,
            mtime: 1,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        let file_id = ids[0];

        // Build a candidate for ensure_quality.
        let candidate = crate::db::IngestCandidate {
            id: file_id,
            folder_id,
            name: "test.jpg".into(),
            folder_path: jpeg_dir.to_string_lossy().into_owned(),
            kind: FileKind::SupportedImage,
        };

        // Run ensure_quality.
        let queue_slot: Arc<Mutex<Option<Arc<IngestQueue>>>> = Arc::new(Mutex::new(None));
        ensure_quality(
            db.clone(),
            NoopEmitter,
            cache_dir.clone(),
            &queue_slot,
            vec![candidate],
        );

        // Wait for the slot to clear (workers done) — poll with a timeout.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if queue_slot.lock().unwrap().is_none() {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("ensure_quality did not finish within 30s");
            }
            thread::sleep(Duration::from_millis(50));
        }

        // Verify the file row now has thumb_state=Generated and a hash.
        let files = db.list_files(folder_id).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.thumb_state, ThumbState::Generated, "thumb_state must be Generated");
        assert!(f.hash.is_some(), "hash must be set after quality pass");

        // Verify the quality thumbnail exists on disk.
        let hash = f.hash.as_deref().unwrap();
        let thumb_path = crate::thumbnails::cache_path(&cache_dir, hash, 256);
        assert!(thumb_path.exists(), "quality thumbnail must exist at {}", thumb_path.display());
    }

    // ── scan_folder isolates reconcile to one folder ──────────────────

    /// scan_folder reconciles only the targeted folder.  File rows in a sibling
    /// folder must be left completely untouched.
    #[test]
    fn scan_folder_does_not_touch_sibling_folder() {
        use image::{DynamicImage, ImageFormat};
        use tempfile::TempDir;
        use crate::db::Db;
        use crate::types::{FileKind, FileStat, ThumbState};

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        let folder_a = root_path.join("a");
        let folder_b = root_path.join("b");
        std::fs::create_dir_all(&folder_a).unwrap();
        std::fs::create_dir_all(&folder_b).unwrap();

        // Create a JPEG file in folder_a only.
        let jpeg_bytes = {
            let img = image::RgbImage::from_pixel(4, 3, image::Rgb([200u8, 100, 50]));
            let dyn_img = DynamicImage::ImageRgb8(img);
            let mut buf = Vec::new();
            dyn_img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();
            buf
        };
        std::fs::write(folder_a.join("photo.jpg"), &jpeg_bytes).unwrap();

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db_path = work_dir.path().join("test.db");
        let db = Db::open(&db_path).unwrap();

        let root_id = db.add_root(&root_path, None).unwrap();
        // Pre-populate folder_b with a row (simulates a prior full scan).
        let folder_b_id = db.upsert_folder(root_id, &folder_b).unwrap();
        let ids_b = db.upsert_files_stat(vec![FileStat {
            folder_id: folder_b_id,
            name: "existing.jpg".into(),
            size: 1000,
            mtime: 9999,
            kind: FileKind::SupportedImage,
        }]).unwrap();
        // Mark as Generated so it is clearly "already processed".
        db.update_file_ingest(crate::types::FileIngest {
            duration_ms: None,
            keywords: Vec::new(),
            id: ids_b[0],
            hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            taken_at: None, width: None, height: None, orientation: None,
            lat: None, lon: None,
            thumb_state: ThumbState::Generated,
        }).unwrap();

        // Run scan_folder on folder_a only.
        scan_folder(
            &db,
            &NoopEmitter,
            root_id,
            &root_path,
            &folder_a,
            &cache_dir,
            &HashSet::new(),
        );

        // folder_a should have 1 file now.
        let folder_a_id = db.list_folders().unwrap()
            .into_iter().find(|f| f.path == crate::pathkey::to_key(&folder_a)).unwrap().id;
        let files_a = db.list_files(folder_a_id).unwrap();
        assert_eq!(files_a.len(), 1, "folder_a should have 1 file after scan_folder");
        assert_eq!(files_a[0].name, "photo.jpg");

        // folder_b's row must be completely unchanged.
        let files_b = db.list_files(folder_b_id).unwrap();
        assert_eq!(files_b.len(), 1, "folder_b should still have its 1 file (untouched)");
        assert_eq!(files_b[0].name, "existing.jpg");
        assert_eq!(files_b[0].thumb_state, ThumbState::Generated, "folder_b row must not be reset");
    }

    // ── Ignored folders are skipped by both scan entry points ─────

    /// scan_folder must not even create the folder row for an ignored
    /// folder -- an ignored folder that was never scanned before must stay
    /// that way, not get a row with zero files.
    #[test]
    fn scan_folder_is_a_no_op_for_an_ignored_folder() {
        use tempfile::TempDir;
        use crate::db::Db;

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        let ignored_folder = root_path.join("private");
        std::fs::create_dir_all(&ignored_folder).unwrap();
        write_jpeg(&ignored_folder.join("photo.jpg"));

        let cache_dir = work_dir.path().join("cache");
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        let mut ignored = HashSet::new();
        ignored.insert(ignored_folder.clone());

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &ignored_folder, &cache_dir, &ignored);

        assert!(
            db.list_folders().unwrap().is_empty(),
            "an ignored folder must not get a row at all"
        );
    }

    /// run_scan's walk must not descend into an ignored subfolder: a photo
    /// placed inside it never gets a row, while a sibling folder scans
    /// normally.
    #[test]
    fn run_scan_walk_skips_an_ignored_subfolder() {
        use tempfile::TempDir;
        use crate::db::Db;

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        let ignored_folder = root_path.join("private");
        let kept_folder = root_path.join("kept");
        std::fs::create_dir_all(&ignored_folder).unwrap();
        std::fs::create_dir_all(&kept_folder).unwrap();
        write_jpeg(&ignored_folder.join("secret.jpg"));
        write_jpeg(&kept_folder.join("public.jpg"));

        let cache_dir = work_dir.path().join("cache");
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        let mut ignored = HashSet::new();
        ignored.insert(ignored_folder.clone());

        run_scan(db.clone(), NoopEmitter, root_id, root_path.clone(), cache_dir, None, None, ignored);

        let folders = db.list_folders().unwrap();
        assert!(
            folders.iter().all(|f| f.path != crate::pathkey::to_key(&ignored_folder)),
            "the ignored folder must not appear in the DB at all"
        );
        assert!(
            folders.iter().any(|f| f.path == crate::pathkey::to_key(&kept_folder)),
            "a sibling folder must still be scanned normally"
        );
    }

    // ── scan_folder stamps and prunes orphaned sidecar entries ────

    fn write_jpeg(path: &Path) {
        use image::{DynamicImage, ImageFormat};
        let img = image::RgbImage::from_pixel(4, 3, image::Rgb([200u8, 100, 50]));
        let dyn_img = DynamicImage::ImageRgb8(img);
        let mut buf = Vec::new();
        dyn_img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();
        std::fs::write(path, &buf).unwrap();
    }

    #[test]
    fn scan_folder_stamps_then_prunes_orphaned_sidecar_entry() {
        use tempfile::TempDir;
        use crate::db::Db;

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        let photo_path = root_path.join("photo.jpg");
        write_jpeg(&photo_path);

        // A rated sidecar entry for the photo, written by hand.
        let mut sf = crate::sidecar::SidecarFile::new();
        sf.files.insert(
            "photo.jpg".to_owned(),
            crate::sidecar::SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 4,
                ..Default::default()
            },
        );
        crate::sidecar::save(&root_path, &sf).unwrap();

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        // First scan: file is present, entry gets no stamp.
        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        assert!(sf.files["photo.jpg"].missing_since.is_none(), "present file must not be stamped");

        // Remove the file, rescan: the entry is stamped missing.
        std::fs::remove_file(&photo_path).unwrap();
        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        assert!(sf.files["photo.jpg"].missing_since.is_some(), "absent file must be stamped");

        // Backdate the stamp past the hold and rescan: the entry is pruned,
        // and since it was the only entry the sidecar file itself goes too.
        let mut sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        let old_stamp = (time::OffsetDateTime::now_utc() - crate::sidecar::ORPHAN_HOLD - time::Duration::days(1))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        sf.files.get_mut("photo.jpg").unwrap().missing_since = Some(old_stamp);
        crate::sidecar::save(&root_path, &sf).unwrap();

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        assert!(
            crate::sidecar::load(&root_path).unwrap().is_none(),
            "sidecar should be gone once its only entry is pruned"
        );
    }

    #[test]
    fn scan_folder_clears_stamp_when_file_comes_back() {
        use tempfile::TempDir;
        use crate::db::Db;

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        let photo_path = root_path.join("photo.jpg");
        write_jpeg(&photo_path);

        let mut sf = crate::sidecar::SidecarFile::new();
        sf.files.insert(
            "photo.jpg".to_owned(),
            crate::sidecar::SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 5,
                ..Default::default()
            },
        );
        crate::sidecar::save(&root_path, &sf).unwrap();

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        // Stamp it by scanning with the file gone.
        std::fs::remove_file(&photo_path).unwrap();
        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        assert!(sf.files["photo.jpg"].missing_since.is_some());

        // Put the file back and rescan: stamp clears, rating survives.
        write_jpeg(&photo_path);
        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        assert!(sf.files["photo.jpg"].missing_since.is_none(), "stamp must clear once the file is back");
        assert_eq!(sf.files["photo.jpg"].rating, 5, "rating must survive the round trip");
    }

    // ── Folder metadata reconcile ─────────────────────────────────

    /// A sidecar `folder` object's name/date land in the folders row cache
    /// on `scan_folder`, and removing the object clears both on the next
    /// scan once the sidecar mtime moves.
    #[test]
    fn scan_folder_caches_and_clears_folder_meta() {
        use tempfile::TempDir;
        use crate::db::Db;
        use filetime::{set_file_mtime, FileTime};

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        write_jpeg(&root_path.join("photo.jpg"));

        let mut sf = crate::sidecar::SidecarFile::new();
        sf.folder = Some(crate::sidecar::FolderMeta {
            name: Some("Trip to the lake".to_owned()),
            date: Some("2020-01-01".to_owned()),
            ..Default::default()
        });
        // A rated file entry too, so the sidecar survives once `folder` is
        // cleared below -- an all-empty sidecar gets deleted, which would
        // leave nothing to bump the mtime of.
        sf.files.insert(
            "photo.jpg".to_owned(),
            crate::sidecar::SidecarEntry { hash: "aabbcc".to_owned(), rating: 3, ..Default::default() },
        );
        crate::sidecar::save(&root_path, &sf).unwrap();

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let folder_id = db
            .list_folders()
            .unwrap()
            .into_iter()
            .find(|f| f.path == crate::pathkey::to_key(&root_path))
            .unwrap()
            .id;
        let section = db.get_library_section(folder_id).unwrap().unwrap();
        assert_eq!(section.display_name.as_deref(), Some("Trip to the lake"));
        assert_eq!(section.date, Some(1_577_836_800_000));

        // Remove the folder object and force the mtime forward so the next
        // scan's mtime check actually sees a change.
        let mut sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        sf.folder = None;
        crate::sidecar::save(&root_path, &sf).unwrap();
        let sidecar_path = root_path.join(".qicasa.json");
        let bumped = FileTime::from_unix_time(
            FileTime::from_last_modification_time(&sidecar_path.metadata().unwrap()).unix_seconds() + 5,
            0,
        );
        set_file_mtime(&sidecar_path, bumped).unwrap();

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let section = db.get_library_section(folder_id).unwrap().unwrap();
        assert_eq!(section.display_name, None, "removed override must clear the cached name");
        assert_ne!(section.date, Some(1_577_836_800_000), "removed override must stop winning the date");
    }

    /// A sidecar `folder.hidden` is mirrored into `folders.hidden` by the scan,
    /// drops the folder's section, and clearing it brings the folder back on the
    /// next scan.
    #[test]
    fn scan_folder_mirrors_hidden_flag_and_survives_rescan() {
        use tempfile::TempDir;
        use crate::db::Db;
        use filetime::{set_file_mtime, FileTime};

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        write_jpeg(&root_path.join("photo.jpg"));

        let mut sf = crate::sidecar::SidecarFile::new();
        sf.folder = Some(crate::sidecar::FolderMeta { hidden: true, ..Default::default() });
        sf.files.insert(
            "photo.jpg".to_owned(),
            crate::sidecar::SidecarEntry { hash: "aabbcc".to_owned(), rating: 3, ..Default::default() },
        );
        crate::sidecar::save(&root_path, &sf).unwrap();

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let folder = db
            .list_folders()
            .unwrap()
            .into_iter()
            .find(|f| f.path == crate::pathkey::to_key(&root_path))
            .unwrap();
        assert!(folder.hidden, "sidecar folder.hidden must be mirrored");
        assert!(db.get_library_section(folder.id).unwrap().is_none(), "hidden folder has no section");

        let mut sf = crate::sidecar::load(&root_path).unwrap().unwrap();
        sf.folder = None;
        crate::sidecar::save(&root_path, &sf).unwrap();
        let sidecar_path = root_path.join(".qicasa.json");
        let bumped = FileTime::from_unix_time(
            FileTime::from_last_modification_time(&sidecar_path.metadata().unwrap()).unix_seconds() + 5,
            0,
        );
        set_file_mtime(&sidecar_path, bumped).unwrap();

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let folder = db.list_folders().unwrap().into_iter().find(|f| f.id == folder.id).unwrap();
        assert!(!folder.hidden, "cleared flag must clear the cached one");
        assert!(db.get_library_section(folder.id).unwrap().is_some(), "folder is back after the flag clears");
    }

    // ── ensure_view_thumb reports a missing original distinctly ───

    #[test]
    fn ensure_view_thumb_reports_missing_original() {
        use tempfile::TempDir;
        use crate::db::Db;

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        let photo_path = root_path.join("photo.jpg");
        write_jpeg(&photo_path);

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();

        scan_folder(&db, &NoopEmitter, root_id, &root_path, &root_path, &cache_dir, &HashSet::new());
        let folder_id = db
            .list_folders()
            .unwrap()
            .into_iter()
            .find(|f| f.path == crate::pathkey::to_key(&root_path))
            .unwrap()
            .id;
        let file_id = db.list_files(folder_id).unwrap()[0].id;

        // File present: succeeds, same as before this file existed.
        assert!(ensure_view_thumb(&db, file_id, &cache_dir).is_ok());

        // Removed from disk: reports Missing rather than a read error.
        std::fs::remove_file(&photo_path).unwrap();
        match ensure_view_thumb(&db, file_id, &cache_dir) {
            Err(ViewThumbError::Missing) => {}
            other => panic!("expected ViewThumbError::Missing, got {other:?}"),
        }

        // Row already reconciled away (the watcher usually gets there before
        // the viewer does): still Missing, not a "not found" error.
        db.delete_file(file_id).unwrap();
        match ensure_view_thumb(&db, file_id, &cache_dir) {
            Err(ViewThumbError::Missing) => {}
            other => panic!("expected ViewThumbError::Missing for a deleted row, got {other:?}"),
        }
    }

    // ── Camera RAW through the embedded preview ───────────────────

    /// A synthetic `.cr2` (little-endian TIFF, one JPEG strip, orientation 6)
    /// ingests as a SupportedImage with the PREVIEW's dimensions and a
    /// generated, orientation-baked thumbnail; a `.nef` whose TIFF holds no
    /// JPEG stays a SupportedImage row without a thumbnail (placeholder).
    #[test]
    fn raw_with_embedded_preview_ingests_with_thumbnail() {
        use crate::db::Db;
        use crate::raw_preview::tests::{jpeg, tiff_with_strip};
        use tempfile::TempDir;

        let work_dir = TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        std::fs::write(root_path.join("shot.cr2"), tiff_with_strip(&jpeg(40, 30), &[42, 0])).unwrap();
        std::fs::write(root_path.join("empty.nef"), tiff_with_strip(b"not a jpeg", &[42, 0])).unwrap();

        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();
        run_scan(db.clone(), NoopEmitter, root_id, root_path.clone(), cache_dir.clone(), None, None, HashSet::new());
        // The quality pass is on demand after a scan; run it for both files.
        run_ingest_pass(db.clone(), NoopEmitter, root_id, cache_dir.clone(), None, HashSet::new());

        let folder_id = db.list_folders().unwrap()[0].id;
        let files = db.list_files(folder_id).unwrap();
        let shot = files.iter().find(|f| f.name == "shot.cr2").expect("cr2 indexed");
        assert_eq!(shot.kind, FileKind::SupportedImage);
        assert_eq!((shot.width, shot.height), (Some(40), Some(30)), "dimensions come from the preview");
        assert_eq!(shot.orientation, Some(6), "orientation comes from the RAW's EXIF");
        let thumb = thumbnails::cache_path(&cache_dir, shot.hash.as_ref().unwrap(), THUMB_SIZE);
        let img = image::load_from_memory(&std::fs::read(&thumb).expect("thumbnail written")).unwrap();
        assert_eq!((img.width(), img.height()), (30, 40), "orientation 6 is baked into the thumbnail");

        let empty = files.iter().find(|f| f.name == "empty.nef").expect("nef indexed");
        assert_eq!(empty.kind, FileKind::SupportedImage);
        assert_ne!(empty.thumb_state, ThumbState::Generated);
        let view = ensure_view_thumb(&db, empty.id, &cache_dir);
        assert!(matches!(view, Err(ViewThumbError::Other(m)) if m.contains("no embedded JPEG preview")));
    }

    // ── Seattle FilmWorks SFW98A ──────────────────────────────────

    /// An SFW is recognised by content (named `.jpg`) or by its `.sfw`
    /// extension, gets the converted JPEG's size and a thumbnail.
    #[test]
    fn sfw_files_ingest_with_size_and_thumbnail() {
        let (_db, cache_dir, files, _keep) = scan_heic_folder(&[
            ("scan.jpg", crate::sfw::tests::tiny_sfw(32, 16)),
            ("scan2.sfw", crate::sfw::tests::tiny_sfw(16, 32)),
        ]);
        for (name, dims) in [("scan.jpg", (32, 16)), ("scan2.sfw", (16, 32))] {
            let f = files.iter().find(|f| f.name == name).expect(name);
            assert_eq!(f.kind, FileKind::SupportedImage, "{name}");
            assert_eq!((f.width, f.height), (Some(dims.0), Some(dims.1)), "{name}");
            assert_eq!(f.thumb_state, ThumbState::Generated, "{name}");
            let thumb = thumbnails::cache_path(&cache_dir, f.hash.as_ref().unwrap(), THUMB_SIZE);
            let img = image::load_from_memory(&std::fs::read(&thumb).expect("thumbnail written")).unwrap();
            assert_eq!((img.width(), img.height()), (dims.0 as u32, dims.1 as u32), "{name}");
        }
    }

    // ── HEIC/HEIF ─────────────────────────────────────────────────

    /// Index a folder holding `files` (name, bytes), run both passes, return the
    /// db, cache dir and rows.
    fn scan_heic_folder(files: &[(&str, Vec<u8>)]) -> (crate::db::Db, std::path::PathBuf, Vec<crate::types::FileRow>, tempfile::TempDir) {
        let work_dir = tempfile::TempDir::new().unwrap();
        let root_path = work_dir.path().join("photos");
        std::fs::create_dir_all(&root_path).unwrap();
        for (name, bytes) in files {
            std::fs::write(root_path.join(name), bytes).unwrap();
        }
        let cache_dir = work_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let db = crate::db::Db::open(&work_dir.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root_path, None).unwrap();
        run_scan(db.clone(), NoopEmitter, root_id, root_path.clone(), cache_dir.clone(), None, None, HashSet::new());
        run_ingest_pass(db.clone(), NoopEmitter, root_id, cache_dir.clone(), None, HashSet::new());
        let folder_id = db.list_folders().unwrap()[0].id;
        let rows = db.list_files(folder_id).unwrap();
        (db, cache_dir, rows, work_dir)
    }

    /// A `.heic` the decoder cannot read is still a SupportedImage row; it keeps
    /// the placeholder and the viewer gets a clear error.
    #[test]
    fn undecodable_heic_keeps_placeholder_with_clear_error() {
        let (db, cache_dir, files, _keep) = scan_heic_folder(&[("bad.heic", b"not really a heic".to_vec())]);
        let bad = &files[0];
        assert_eq!(bad.kind, FileKind::SupportedImage);
        assert_ne!(bad.thumb_state, ThumbState::Generated);
        let view = ensure_view_thumb(&db, bad.id, &cache_dir);
        assert!(matches!(view, Err(ViewThumbError::Other(m)) if m.contains("HEIC could not be decoded")));
    }

    /// Real HEIC files through the whole scan: container size, EXIF date, no
    /// orientation, and an upright thumbnail at the right aspect. Set
    /// `QICASA_TEST_HEIC_DIR` to a folder holding at least one landscape `.heic`.
    #[test]
    #[ignore = "reads real HEIC samples from QICASA_TEST_HEIC_DIR"]
    fn real_heic_ingests_with_dimensions_date_and_thumbnail() {
        let Some(dir) = std::env::var_os("QICASA_TEST_HEIC_DIR") else {
            eprintln!("skipping: set QICASA_TEST_HEIC_DIR to run");
            return;
        };
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("heic")))
            .collect();
        paths.sort();
        paths.truncate(2);
        assert!(!paths.is_empty(), "no .heic files in QICASA_TEST_HEIC_DIR");
        let names: Vec<String> = (0..paths.len()).map(|i| format!("sample{i}.heic")).collect();
        let inputs: Vec<(&str, Vec<u8>)> = names
            .iter()
            .zip(&paths)
            .map(|(n, p)| (n.as_str(), std::fs::read(p).unwrap()))
            .collect();
        let (db, cache_dir, files, _keep) = scan_heic_folder(&inputs);
        for name in &names {
            let f = files.iter().find(|f| &f.name == name).unwrap();
            assert_eq!(f.kind, FileKind::SupportedImage);
            assert!(f.width.is_some() && f.height.is_some(), "{name} has dimensions");
            assert_eq!(f.orientation, None, "{name}");
            assert!(f.taken_at.is_some(), "{name} carries an EXIF date");
            let thumb = thumbnails::cache_path(&cache_dir, f.hash.as_ref().unwrap(), THUMB_SIZE);
            let img = image::load_from_memory(&std::fs::read(&thumb).expect("thumbnail written")).unwrap();
            assert!(img.width() > img.height(), "{name} stays landscape");
            assert!(ensure_view_thumb(&db, f.id, &cache_dir).is_ok());
        }
    }
}
