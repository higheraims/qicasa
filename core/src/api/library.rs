//! Library-area operations: roots, folders, files, search, folder metadata,
//! rename/move/delete. Each function takes the shared `AppState` (and an
//! emitter where it announces a change) so any UI can call it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;

use crate::api::edits::load_current_edits;
use crate::db::{self, Db, FolderRow, RootRow, SearchFilter, SectionRow};
use crate::scanner::ScanEmitter;
use crate::state::AppState;
use crate::types::FileRow;
use crate::{edits, faces, picasa, picasa_db3, rfc3339_to_ms, scan_rules, scanner, sidecar, thumbnails, watcher};


/// Full EXIF data read on-demand for the viewer info panel.
///
/// Known fields are typed; anything not recognised appears in `other`.
/// All fields are optional so a partial or missing EXIF block never errors.
#[derive(Debug, Serialize)]
pub struct ExifInfo {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    /// Exposure time as a human-readable string, e.g. "1/250".
    pub exposure: Option<String>,
    /// Aperture as f-number string, e.g. "f/2.8".
    pub aperture: Option<String>,
    pub iso: Option<u32>,
    /// Focal length in mm, e.g. "50 mm".
    pub focal_length: Option<String>,
    /// Full datetime string from EXIF, e.g. "2024:07:17 14:30:00".
    pub datetime: Option<String>,
    /// GPS decimal degrees: (latitude, longitude).
    pub gps: Option<(f64, f64)>,
    /// Other EXIF fields not captured above: (human label, display value).
    pub other: Vec<(String, String)>,
}

/// What `picasa_data_probe` found under a candidate Picasa data folder, for
/// the settings UI's status line. `person_names`/`contacts_names` are
/// `db3`/`contacts.xml` name counts, not booleans, because "found the file but
/// it named nobody" is worth telling apart from "found nothing".
#[derive(Debug, Serialize)]
pub struct PicasaDataProbe {
    pub db3_found: bool,
    pub contacts_xml_found: bool,
    pub person_names: u32,
    pub contacts_names: u32,
    pub albums_dir_found: bool,
}

/// What `move_files` did.
#[derive(Debug, Clone, Serialize)]
pub struct MoveReport {
    pub dest_folder_id: i64,
    pub moved: Vec<i64>,
    /// `(file name, reason)` for every file left where it was.
    pub skipped: Vec<(String, String)>,
}

/// Why `ensure_view` failed, as seen by the UI. `Missing` gets its own
/// variant, carrying the filename, so the viewer can show a "no longer on
/// disk" state instead of a generic error; everything else collapses to
/// `Other` the way the plain `String` error used to.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewError {
    Missing { name: String },
    Other { message: String },
}

impl ExifInfo {
    fn default_empty() -> Self {
        ExifInfo {
            make: None, model: None, lens: None,
            exposure: None, aperture: None, iso: None,
            focal_length: None, datetime: None, gps: None,
            other: Vec::new(),
        }
    }
}

/// Add a root directory to the library and start scanning it.
///
/// Records the first child entry name as the offline-volume marker. Returns
/// the new root's id.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn add_root<E: ScanEmitter>(state: &AppState, emitter: &E, path: String) -> Result<i64, String> {
    let path = crate::pathkey::normalize(&path);
    if !Path::new(&path).exists() {
        return Err(format!("Path does not exist: {path}"));
    }
    // On-disk letter case, so a root typed in another case cannot become a
    // second root or miss the case-sensitive checks against stored keys.
    let path = crate::pathkey::exact_key(Path::new(&path));
    let root_path = PathBuf::from(&path);

    // Pick the first child entry as the offline marker.
    // (Filesystem read is fine on the async pool thread.)
    let marker = std::fs::read_dir(&root_path)
        .ok()
        .and_then(|mut rd| rd.next())
        .and_then(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned());

    let root_id = state.db.add_root(&root_path, marker)
        .map_err(|e| format!("DB error: {e}"))?;

    // Start scan in a background thread.
    let db = state.db.clone();
    let cache_dir = state.cache_dir.clone();
    let emitter2 = emitter.clone();
    let root_path2 = root_path.clone();
    let queue_slot = Arc::clone(&state.ingest_queue);
    let scan_lock = Arc::clone(&state.scan_lock);
    let ignored_snapshot = state.ignored.read().unwrap().clone();
    // Cloned separately from the pair above: run_scan consumes its own
    // db/cache_dir by value, and the face pass starts at its tail inside the
    // same thread.
    let faces_state = Arc::clone(&state.faces);
    let faces_db = state.db.clone();
    let faces_cache_dir = state.cache_dir.clone();
    let faces_emitter = emitter.clone();
    std::thread::spawn(move || {
        scanner::run_scan(
            db,
            emitter2,
            root_id,
            root_path2,
            cache_dir,
            Some(queue_slot),
            Some(scan_lock),
            ignored_snapshot,
        );
        // A disabled toggle means no new pass starts, for a newly-added root
        // same as everywhere else.
        if faces_state.is_enabled() {
            faces::pass::start_pass(&faces_state, faces_db, faces_cache_dir, faces_emitter, vec![root_id]);
        }
    });

    // Start watcher.
    let db = state.db.clone();
    let cache_dir = state.cache_dir.clone();
    let watcher_lock = Arc::clone(&state.scan_lock);
    let ignored = Arc::clone(&state.ignored);
    if let Some(rw) = watcher::watch_root(root_id, root_path, cache_dir, db, emitter.clone(), watcher_lock, ignored) {
        let mut watchers = state.watchers.lock().unwrap();
        watchers.push((root_id, rw));
    }

    Ok(root_id)
}

/// List all roots.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn list_roots(state: &AppState) -> Result<Vec<RootRow>, String> {
    state.db.list_roots().map_err(|e| e.to_string())
}

/// List all folders across all roots.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn list_folders(state: &AppState) -> Result<Vec<FolderRow>, String> {
    state.db.list_folders().map_err(|e| e.to_string())
}

/// List all files within a folder.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn list_files(state: &AppState, folder_id: i64) -> Result<Vec<FileRow>, String> {
    state.db.list_files(folder_id).map_err(|e| e.to_string())
}

/// Return all non-empty folders as library sections, ordered by path.
///
/// Used by the library grid to build the full scroll structure in one cheap
/// query — a few hundred `SectionRow`s covers a 100k-photo library.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn list_library_sections(state: &AppState) -> Result<Vec<SectionRow>, String> {
    state.db.list_library_sections().map_err(|e| e.to_string())
}

/// List files within a folder, ordered by `taken_at ASC NULLS LAST, name ASC`.
///
/// This stable timeline order is independent of thumbnail progress so cells
/// never reorder as thumbnails arrive.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn list_files_ordered(state: &AppState, folder_id: i64) -> Result<Vec<FileRow>, String> {
    state.db.list_files_ordered(folder_id).map_err(|e| e.to_string())
}

/// Search files by caption text, rating, date range, and/or folder subtree.
///
/// An all-empty filter returns an empty vec — use the browse path for that.
/// Text is tokenised on whitespace and matched as a prefix-AND FTS5 query:
/// `lake dusk` → `"lake"* "dusk"*`.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn search_files(state: &AppState, filter: SearchFilter) -> Result<Vec<FileRow>, String> {
    state.db.search_files(filter).map_err(|e| e.to_string())
}

/// Trigger a full rescan of a root.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn rescan_root<E: ScanEmitter>(state: &AppState, emitter: &E, root_id: i64) -> Result<(), String> {
    let root_path = {
        let roots = state.db.list_roots().map_err(|e| e.to_string())?;
        roots
            .into_iter()
            .find(|r| r.id == root_id)
            .map(|r| PathBuf::from(r.path))
            .ok_or_else(|| format!("Root {root_id} not found"))?
    };

    let db = state.db.clone();
    let cache_dir = state.cache_dir.clone();
    let queue_slot = Arc::clone(&state.ingest_queue);
    let scan_lock = Arc::clone(&state.scan_lock);
    let ignored_snapshot = state.ignored.read().unwrap().clone();
    let faces_state = Arc::clone(&state.faces);
    let faces_db = state.db.clone();
    let faces_cache_dir = state.cache_dir.clone();
    let faces_emitter = emitter.clone();
    let emitter = emitter.clone();
    std::thread::spawn(move || {
        scanner::run_scan(
            db,
            emitter,
            root_id,
            root_path,
            cache_dir,
            Some(queue_slot),
            Some(scan_lock),
            ignored_snapshot,
        );
        if faces_state.is_enabled() {
            faces::pass::start_pass(&faces_state, faces_db, faces_cache_dir, faces_emitter, vec![root_id]);
        }
    });
    Ok(())
}

/// Remove a root and everything cached under it.
///
/// `folders` and `files` rows cascade off `roots` (`Db::delete_root`); this
/// also stops and drops that root's watcher, sweeps cached thumbnails for
/// hashes that have no file row left anywhere in the library (a hash shared
/// with a file under a different root keeps its cache -- thumbnails are
/// content-addressed, thumbnails.rs:21), and drops any ignore entries that
/// sat under the removed root.
///
/// Sidecars and the original photos on disk are never touched: removing a
/// root is not deleting photos.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn remove_root(state: &AppState, root_id: i64) -> Result<(), String> {
    let root_path = {
        let roots = state.db.list_roots().map_err(|e| e.to_string())?;
        roots
            .into_iter()
            .find(|r| r.id == root_id)
            .map(|r| PathBuf::from(r.path))
            .ok_or_else(|| format!("Root {root_id} not found"))?
    };

    remove_root_and_sweep_thumbs(&state.db, &state.cache_dir, root_id)?;

    // Stop and drop the watcher: dropping RootWatcher drops its debouncer,
    // which ends the dispatch thread (watcher.rs).
    {
        let mut watchers = state.watchers.lock().unwrap();
        watchers.retain(|(id, _)| *id != root_id);
    }

    // Drop any ignore or no-faces entries that sat under the removed root
    // and persist, so a stale entry never confuses a folder path that gets
    // reused later.
    let changed = {
        let mut ignored = state.ignored.write().unwrap();
        let before = ignored.len();
        ignored.retain(|p| !p.starts_with(&root_path));
        ignored.len() != before
    };
    let mut no_faces = state.faces.no_faces();
    let before = no_faces.len();
    no_faces.retain(|p| !p.starts_with(&root_path));
    let changed = changed || no_faces.len() != before;
    state.faces.set_no_faces(no_faces);
    if changed {
        if let Err(e) = save_scan_rules(state) {
            eprintln!("[scan_rules] save error after removing root {root_id}: {e}");
        }
    }

    Ok(())
}

/// List every ignored folder's absolute path, sorted.
///
/// Reads the live in-memory set, not the rules file, so it always reflects
/// the most recent `set_folder_ignored` call even if the write to disk is
/// still in flight.
pub fn list_ignored_folders(state: &AppState) -> Vec<String> {
    let set = state.ignored.read().unwrap();
    let mut paths: Vec<String> = set.iter().map(|p| crate::pathkey::to_key(p)).collect();
    paths.sort();
    paths
}

/// Ignore or un-ignore a folder.
///
/// Ignoring adds `path` to the persisted rules and the live set, then prunes
/// the DB rows for that folder and everything under it through
/// `scanner::prune_gone_folder`. The scanner and watcher would refuse to touch
/// that subtree from now on anyway, so its rows would otherwise linger looking
/// scanned.
///
/// Un-ignoring removes the entry, then runs a full rescan of the owning
/// root: a single `scan_folder` call only reconciles one folder's own
/// files, but ignoring pruned every folder in the subtree, so bringing all
/// of them back needs the same walk `run_scan` already does.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_folder_ignored<E: ScanEmitter>(state: &AppState, emitter: &E, path: String, ignored: bool) -> Result<(), String> {
    let path = crate::pathkey::exact_key(Path::new(&path));
    let folder_path = PathBuf::from(&path);

    // A root's own path is removed, never ignored: an ignored root would be
    // skipped by every scan with nothing in the Folder Manager offering to
    // undo it. The dialog sends roots to `remove_root`, so this only catches
    // a caller that got the two mixed up.
    if ignored {
        let roots = state.db.list_roots().map_err(|e| e.to_string())?;
        if roots.iter().any(|r| Path::new(&r.path) == folder_path.as_path()) {
            return Err(format!("{path} is a watched root; remove it instead of ignoring it"));
        }
    }

    {
        let mut set = state.ignored.write().unwrap();
        if ignored {
            set.insert(folder_path.clone());
        } else {
            set.remove(&folder_path);
        }
        let rules = scan_rules::ScanRules::from_sets(&set, &state.faces.no_faces());
        scan_rules::save(&state.scan_rules_path, &rules).map_err(|e| e.to_string())?;
    }

    if ignored {
        let folders = state.db.list_folders().map_err(|e| e.to_string())?;
        let emitter = emitter.clone();
        for f in folders.iter().filter(|f| PathBuf::from(&f.path).starts_with(&folder_path)) {
            scanner::prune_gone_folder(&state.db, &emitter, f.id);
        }
    } else {
        let roots = state.db.list_roots().map_err(|e| e.to_string())?;
        if let Some(root) = roots.into_iter().find(|r| folder_path.starts_with(&r.path)) {
            let db = state.db.clone();
            let cache_dir = state.cache_dir.clone();
            let queue_slot = Arc::clone(&state.ingest_queue);
            let scan_lock = Arc::clone(&state.scan_lock);
            let ignored_snapshot = state.ignored.read().unwrap().clone();
            let root_path = PathBuf::from(root.path);
            let faces_state = Arc::clone(&state.faces);
            let faces_db = state.db.clone();
            let faces_cache_dir = state.cache_dir.clone();
            let faces_emitter = emitter.clone();
            let scan_emitter = emitter.clone();
            let root_id = root.id;
            std::thread::spawn(move || {
                scanner::run_scan(
                    db,
                    scan_emitter,
                    root.id,
                    root_path,
                    cache_dir,
                    Some(queue_slot),
                    Some(scan_lock),
                    ignored_snapshot,
                );
                if faces_state.is_enabled() {
                    faces::pass::start_pass(&faces_state, faces_db, faces_cache_dir, faces_emitter, vec![root_id]);
                }
            });
        }
    }

    Ok(())
}

/// Every folder with face detection turned off, sorted. Its subfolders are off
/// too but are not listed.
pub fn list_no_face_folders(state: &AppState) -> Vec<String> {
    state.faces.no_faces_paths()
}

/// Turns face detection on or off for a folder and everything under it. The
/// folder is still scanned and shown as usual; only the face pass skips it.
///
/// Off: saves the rule, takes the folder out of a running pass, and deletes
/// the face data of every photo that has no copy outside a skipped folder.
/// On: saves the rule and starts a pass for the owning root, which picks
/// the folder's photos up like any unscanned ones.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_folder_faces<E: ScanEmitter>(state: &AppState, emitter: &E, path: String, enabled: bool) -> Result<(), String> {
    let folder_path = PathBuf::from(crate::pathkey::exact_key(Path::new(&path)));
    state.faces.set_folder_faces(&folder_path, enabled);
    save_scan_rules(state).map_err(|e| e.to_string())?;

    if enabled {
        if state.faces.is_enabled() {
            let roots = state.db.list_roots().map_err(|e| e.to_string())?;
            let root_ids: Vec<i64> = roots
                .into_iter()
                .filter(|r| r.online && folder_path.starts_with(&r.path))
                .map(|r| r.id)
                .collect();
            faces::pass::start_pass(&state.faces, state.db.clone(), state.cache_dir.clone(), emitter.clone(), root_ids);
        }
    } else if state.faces.forget_skipped(&state.db).map_err(|e| e.to_string())? > 0 {
        emitter.clone().emit_people_changed();
    }
    Ok(())
}

/// Import stars, captions, and edits from `Picasa.ini` / `.picasa.ini` files
/// into the qicasa sidecar for every already-indexed folder under `root_id`.
/// Also imports `rotate`/`crop`/`crop64`/tone-toggle data into the edit log;
/// named filter effects and `tilt` chains are deliberately out (see
/// `picasa::build_edit_ops`).
///
/// Read-only with respect to the ini files themselves; only fills blanks in
/// the qicasa sidecar, so existing ratings/captions/edits always win and a
/// second run reports zero changes.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn import_picasa<E: ScanEmitter>(state: &AppState, emitter: &E, root_id: i64) -> Result<picasa::ImportReport, String> {
    let roots = state.db.list_roots().map_err(|e| e.to_string())?;
    if !roots.iter().any(|r| r.id == root_id) {
        return Err(format!("Root {root_id} not found"));
    }

    // An optional newer-than-ini name source, Picasa's own data folder (db3 +
    // contacts.xml). A missing/corrupt faces.json degrades to "no data folder"
    // the same way faces_get_config degrades to defaults -- nothing about
    // import_picasa should hard-fail over a face-options file.
    let (picasa_data_dir, picasa_path_prefix) = match faces::load_config(&state.faces_config_path) {
        Ok(Some(c)) => (c.picasa_data_dir, c.picasa_path_prefix),
        Ok(None) | Err(_) => (None, None),
    };
    let picasa_data_dir = picasa_data_dir.as_deref().filter(|p| !p.is_empty()).map(Path::new);

    // With a prefix too, db3's own per-image face rects are read as well (the
    // prefix says where Picasa saw this root).
    let report = picasa::import_root_with_db3_faces(
        &state.db,
        &emitter.clone(),
        &state.albums_dir,
        root_id,
        picasa_data_dir,
        picasa_path_prefix.as_deref(),
    )?;

    // Seed faces.db from whatever FaceTags the import just wrote (plus any
    // already on disk from an earlier run), so named people show up without
    // waiting for the face pass to reach these files.
    let seeded = faces::seed::seed_root(&state.db, &state.faces.faces_db, &state.cache_dir, root_id, &state.faces.no_faces())?;
    if seeded.named + seeded.manual > 0 {
        state.faces.invalidate_suggestions();
        emitter.clone().emit_people_changed();
    }

    Ok(report)
}

/// Probes a candidate Picasa data folder for the settings UI, without
/// importing anything: reports whether `db3`, `contacts.xml`, and a
/// `Picasa2Albums`/`Picasa3Albums` sibling are present, and how many names the
/// two name sources carry. Read-only; tolerant of a folder with only some of
/// the expected pieces, since that is the normal case for a partial copy.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn picasa_data_probe(dir: String) -> Result<PicasaDataProbe, String> {
    let dir = PathBuf::from(dir);
    let (base_dir, db3_dir) = picasa_db3::resolve_dirs(&dir);

    let names = picasa_db3::picasa_names(&dir);
    let albums_dir_found =
        base_dir.join("Picasa2Albums").is_dir() || base_dir.join("Picasa3Albums").is_dir();

    Ok(PicasaDataProbe {
        db3_found: db3_dir.join("catdata_name.pmp").is_file(),
        contacts_xml_found: base_dir.join("contacts").join("contacts.xml").is_file(),
        person_names: names.from_db3,
        contacts_names: names.from_contacts_xml,
        albums_dir_found,
    })
}

/// Return up to `limit` preview `FileRow`s for each supplied folder-path prefix,
/// covering each folder's entire subtree.
///
/// Takes a list of folder-path prefixes and a per-prefix `limit`.
///
/// The response is a JSON object keyed by the original prefix string; each value
/// is an array of `FileRow` objects.  Files are ordered by thumbnail availability
/// (Generated first, then EmbeddedShown, then unthumbed) and by taken_at
/// ascending NULLS LAST within each tier.
///
/// `async` so this runs on the async pool, not the main/UI thread. DB call
/// goes to the read pool — never blocks on the writer queue.
pub fn subtree_previews(state: &AppState, prefixes: Vec<String>, limit: u32) -> Result<HashMap<String, Vec<FileRow>>, String> {
    state.db.subtree_previews(&prefixes, limit).map_err(|e| e.to_string())
}

/// Move all pending ingest candidates for `folder_id` to the front of the
/// shared ingest queue.  This is a no-op if no scan is running or if the
/// folder_id is not in the queue.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn prioritize_folder(state: &AppState, folder_id: i64) -> Result<(), String> {
    if let Some(queue) = state.ingest_queue.lock().unwrap().as_ref().cloned() {
        queue.prioritize_folder(folder_id);
    }
    Ok(())
}

/// Request quality thumbnails for a set of files.
///
/// Intended for visible/near-viewport files: the UI debounces scroll events
/// and calls this with the ids of cells it wants high-quality thumbs for
/// (on-demand quality path).
///
/// Filters `file_ids` to only those lacking a generated thumbnail
/// (`thumb_state != 2`), then front-queues them for the quality worker pool.
/// If a quality pool is already running (from a previous call or the initial
/// scan seeding), new items are pushed to its front; otherwise a small pool
/// (2 workers) is spun up.
///
/// Takes the ids of the files whose thumbnails are wanted.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn ensure_thumbs<E: ScanEmitter>(state: &AppState, emitter: &E, file_ids: Vec<i64>) -> Result<(), String> {
    if file_ids.is_empty() {
        return Ok(());
    }

    let candidates = state
        .db
        .get_ingest_candidates(&file_ids)
        .map_err(|e| format!("DB error: {e}"))?;

    if candidates.is_empty() {
        return Ok(());
    }

    let db = state.db.clone();
    let cache_dir = state.cache_dir.clone();
    let queue_slot = Arc::clone(&state.ingest_queue);
    scanner::ensure_quality(db, emitter.clone(), cache_dir, &queue_slot, candidates);

    Ok(())
}

/// Front-queue a 1280-px viewer thumbnail for one file.
///
/// If `files.hash` is NULL for this file, reads it fully, computes SHA-1, and
/// persists the hash before generating the thumbnail.  This warms the hash so
/// that a subsequent `set_rating` or `set_caption` call can skip the file
/// read.
///
/// Returns immediately if the 1280 thumbnail already exists on disk.
///
/// If the file has edits, also warms the edit-digest-addressed render: the
/// viewer always requests the digest-addressed URL when `edit_digest` is set,
/// and that render is normally only produced by `rotate_file`. A file edited
/// in an earlier session whose cache entry is missing (cache dir cleared,
/// etc.) would otherwise 404 on first open with nothing to retry it.
///
/// `async` so this runs on the async pool; the file read and image decode are
/// blocking but off the UI thread.
pub fn ensure_view<E: ScanEmitter>(state: &AppState, emitter: &E, file_id: i64) -> Result<FileRow, ViewError> {
    let db = state.db.clone();
    let cache_dir = state.cache_dir.clone();
    // Run blocking I/O on the async pool thread (this command is already async).
    // This computes the SHA-1 (if missing) and writes the 1280 viewer thumbnail.
    match scanner::ensure_view_thumb(&db, file_id, &cache_dir) {
        Ok(()) => {}
        Err(scanner::ViewThumbError::Other(message)) => return Err(ViewError::Other { message }),
        Err(scanner::ViewThumbError::Missing) => {
            let meta = db.get_file_meta_for_write(file_id).ok().flatten();
            let name = meta.as_ref().map(|m| m.name.clone()).unwrap_or_default();

            // Reconcile the folder now rather than waiting for the next
            // watcher event: the watcher may never see this removal (the file
            // vanished while the app was closed, or the root has no watcher
            // running at all), and this is the moment the user is looking at
            // the consequence. Same per-folder call the watcher itself makes
            // (watcher.rs), with no scan_lock.
            if let Some(meta) = meta {
                if let Ok(Some((root_id, root_path))) = db.folder_root(meta.folder_id) {
                    let db = db.clone();
                    let cache_dir = cache_dir.clone();
                    let emitter = emitter.clone();
                    let folder_path = PathBuf::from(meta.folder_path);
                    let ignored_snapshot = state.ignored.read().unwrap().clone();
                    std::thread::spawn(move || {
                        scanner::scan_folder(
                            &db, &emitter, root_id, &root_path, &folder_path, &cache_dir,
                            &ignored_snapshot,
                        );
                    });
                }
            }

            return Err(ViewError::Missing { name });
        }
    }

    // Return the (possibly newly-hashed) row so the viewer can build the correct
    // hash-addressed 1280 URL immediately, rather than waiting for a folder
    // refetch. On first open the row's hash is often NULL until now.
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| ViewError::Other { message: format!("DB error: {e}") })?
        .ok_or_else(|| ViewError::Other { message: format!("file {file_id} not found") })?;
    let files = db
        .list_files(meta.folder_id)
        .map_err(|e| ViewError::Other { message: format!("DB error: {e}") })?;
    let row = files
        .into_iter()
        .find(|f| f.id == file_id)
        .ok_or_else(|| ViewError::Other { message: format!("file {file_id} missing after ensure_view") })?;

    if let (Some(digest), Some(hash)) = (&row.edit_digest, &row.hash) {
        ensure_edited_view_cache(&meta.folder_path, &meta.name, hash, digest, &cache_dir)
            .map_err(|message| ViewError::Other { message })?;
    }

    Ok(row)
}

/// File rows for `file_ids`, in the order given (used to open a photo by id).
/// Ids that no longer exist are absent.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn files_by_id(state: &AppState, file_ids: Vec<i64>) -> Result<Vec<FileRow>, String> {
    if file_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = state.db.files_by_ids(&file_ids).map_err(|e| e.to_string())?;
    Ok(file_ids.iter().filter_map(|id| rows.remove(id)).collect())
}

/// View > Hidden Pictures: flips the process-wide switch every listing query
/// consults. The UI refetches its views afterwards.
pub fn set_show_hidden(show: bool) -> Result<(), String> {
    db::set_show_hidden(show);
    Ok(())
}

/// Return a folder's sidecar `folder` object: name, date, description.
/// `FolderMeta::default()` (all `None`) if the folder has no override, or no
/// sidecar at all.
pub fn get_folder_meta(state: &AppState, folder_id: i64) -> Result<sidecar::FolderMeta, String> {
    let db = state.db.clone();
    let folder_path = db
        .get_folder_path(folder_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("folder {folder_id} not found"))?;

    let sf = sidecar::load(Path::new(&folder_path)).map_err(|e| format!("sidecar load error: {e}"))?;
    Ok(sf.and_then(|sf| sf.folder).unwrap_or_default())
}

/// Read-modify-write a folder's sidecar `folder` object.
///
/// An empty string in any field clears it, same rule as `set_caption`.
/// `date`, when present, must be `YYYY-MM-DD`. Updates the
/// `folders.display_name`/`date_override` cache the way `write_sidecar_field`
/// updates the files table, and returns the folder's fresh `SectionRow` so
/// the caller can re-render without a second round trip. The Folder
/// Properties dialog that will call this is a follow-up; this command lands
/// now so that UI has something to call.
pub fn set_folder_meta<E: ScanEmitter>(state: &AppState, emitter: &E, folder_id: i64, meta: sidecar::FolderMeta) -> Result<SectionRow, String> {
    use std::time::UNIX_EPOCH;

    let name = meta.name.filter(|s| !s.is_empty());
    let date = meta.date.filter(|s| !s.is_empty());
    let description = meta.description.filter(|s| !s.is_empty());
    // Carried through from the loaded meta so a Properties save never unhides
    // a folder.
    let hidden = meta.hidden;
    let date_ms = date
        .as_deref()
        .map(|d| sidecar::date_to_ms(d).ok_or_else(|| format!("date '{d}' must be YYYY-MM-DD")))
        .transpose()?;

    let db = state.db.clone();
    let folder_path = db
        .get_folder_path(folder_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("folder {folder_id} not found"))?;
    let folder_dir = PathBuf::from(&folder_path);

    let mut sf = sidecar::load(&folder_dir)
        .map_err(|e| format!("sidecar load error: {e}"))?
        .unwrap_or_else(sidecar::SidecarFile::new);

    let mut folder_meta = sf.folder.take().unwrap_or_default();
    folder_meta.name = name.clone();
    folder_meta.date = date;
    folder_meta.description = description.clone();
    folder_meta.hidden = hidden;
    sf.folder = Some(folder_meta);

    sidecar::save(&folder_dir, &sf).map_err(|e| format!("sidecar write error: {e}"))?;

    let new_mtime = folder_dir
        .join(".qicasa.json")
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);

    db.set_folder_meta(folder_id, name, date_ms, description, hidden).map_err(|e| format!("DB error: {e}"))?;
    // Same reasoning as write_sidecar_field's step 4: stamp the DB's idea of
    // the sidecar mtime with the one we just wrote, so the scanner's next
    // reconcile sees no change and doesn't redo this same work.
    db.set_folder_sidecar_mtime(folder_id, new_mtime).map_err(|e| format!("DB error: {e}"))?;

    emitter.clone().emit_folder_changed(folder_id);

    db.get_library_section(folder_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("folder {folder_id} has no files"))
}

/// Picasa's Folder > Hide / Unhide: read-modify-write only the `hidden` key of
/// the sidecar `folder` object, mirror it into `folders.hidden`, and announce
/// the change. Returns the folder's fresh `SectionRow`, or `None` when it is
/// now gated out of the library (hidden with Hidden Pictures off), which is
/// the normal outcome of hiding.
pub fn set_folder_hidden<E: ScanEmitter>(state: &AppState, emitter: &E, folder_id: i64, hidden: bool) -> Result<Option<SectionRow>, String> {
    use std::time::UNIX_EPOCH;

    let db = state.db.clone();
    let folder_path = db
        .get_folder_path(folder_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("folder {folder_id} not found"))?;
    let folder_dir = PathBuf::from(&folder_path);

    let mut sf = sidecar::load(&folder_dir)
        .map_err(|e| format!("sidecar load error: {e}"))?
        .unwrap_or_else(sidecar::SidecarFile::new);

    let mut folder_meta = sf.folder.take().unwrap_or_default();
    folder_meta.hidden = hidden;
    let (name, date_ms, description) = (
        folder_meta.name.clone(),
        folder_meta.date.as_deref().and_then(sidecar::date_to_ms),
        folder_meta.description.clone(),
    );
    sf.folder = Some(folder_meta);

    sidecar::save(&folder_dir, &sf).map_err(|e| format!("sidecar write error: {e}"))?;

    let new_mtime = folder_dir
        .join(".qicasa.json")
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);

    db.set_folder_meta(folder_id, name, date_ms, description, hidden).map_err(|e| format!("DB error: {e}"))?;
    // Stamp the sidecar mtime we just wrote, as set_folder_meta does.
    db.set_folder_sidecar_mtime(folder_id, new_mtime).map_err(|e| format!("DB error: {e}"))?;

    emitter.clone().emit_folder_changed(folder_id);

    db.get_library_section(folder_id).map_err(|e| format!("DB error: {e}"))
}

/// Picasa's File > Rename (F2) for one photo: rename the file in its own
/// folder, carrying its sidecar entry to the new name so stars, captions and
/// edits stay with the photo. The bytes are never rewritten (a rename is not a
/// rewrite). The row keeps its id; thumbnails are keyed by content hash and
/// faces/albums by file id, so nothing else moves.
///
/// A `.picasa.ini` section is deliberately left alone: the importer's contract
/// is never to write Picasa's files, and Picasa data is imported into the
/// sidecar, which is the layer qicasa owns. Refuses an empty name, one with a
/// path separator, or one that already exists; an unchanged name is a no-op.
///
/// `async` so this runs on the async pool; the rename is blocking I/O.
pub fn rename_file<E: ScanEmitter>(state: &AppState, emitter: &E, file_id: i64, new_name: String) -> Result<FileRow, String> {
    let (row, folder_id) = rename_file_inner(&state.db, file_id, &new_name)?;
    emitter.clone().emit_folder_changed(folder_id);
    Ok(row)
}

/// Picasa's "Move to New Folder..." and "Split Folder Here...": move photos on
/// disk into `dest_dir`, which must lie inside the same library root (created
/// if absent), carrying each one's sidecar entry along so ratings, captions,
/// edits, faces and location go with it. Rows keep their ids (hash-keyed
/// thumbnails, albums and faces are untouched); the source and destination
/// folders are both announced so the grid and the folder list refetch. A file
/// whose destination already exists, or which cannot be renamed, is skipped
/// with a reason rather than failing the batch, like
/// `write_sidecar_field_many`.
///
/// `async` so this runs on the async pool; renames are blocking I/O.
pub fn move_files<E: ScanEmitter>(state: &AppState, emitter: &E, file_ids: Vec<i64>, dest_dir: String) -> Result<MoveReport, String> {
    use std::collections::BTreeMap;
    use std::time::UNIX_EPOCH;

    let db = state.db.clone();
    let dest = PathBuf::from(&dest_dir);
    if !dest.is_absolute() {
        return Err(format!("destination '{dest_dir}' must be an absolute path"));
    }
    let roots = db.list_roots().map_err(|e| format!("DB error: {e}"))?;
    let root = roots
        .iter()
        .filter(|r| dest.starts_with(&r.path))
        .max_by_key(|r| r.path.len())
        .ok_or_else(|| format!("destination '{dest_dir}' is outside every library root"))?;
    std::fs::create_dir_all(&dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    // Now that it exists, take its on-disk case so the folder row matches what a scan stores.
    let dest = PathBuf::from(crate::pathkey::exact_key(&dest));
    let dest_folder_id = db.upsert_folder(root.id, &dest).map_err(|e| format!("DB error: {e}"))?;

    // Group by source folder: one sidecar read-modify-write per folder.
    let mut by_folder: BTreeMap<i64, Vec<(i64, db::FileMeta)>> = BTreeMap::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for id in file_ids {
        match db.get_file_meta_for_write(id) {
            Ok(Some(meta)) => by_folder.entry(meta.folder_id).or_default().push((id, meta)),
            Ok(None) => skipped.push((format!("#{id}"), "no longer in the library".to_string())),
            Err(e) => skipped.push((format!("#{id}"), format!("DB error: {e}"))),
        }
    }

    let sidecar_mtime = |dir: &Path| {
        dir.join(sidecar::SIDECAR_FILENAME)
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
    };

    let mut moved: Vec<i64> = Vec::new();
    let mut carried: Vec<(String, sidecar::SidecarEntry)> = Vec::new();
    let mut touched_folders: Vec<i64> = Vec::new();
    for (folder_id, files) in by_folder {
        if folder_id == dest_folder_id {
            for (_, meta) in files {
                skipped.push((meta.name, "already in that folder".to_string()));
            }
            continue;
        }
        let src_dir = PathBuf::from(&files[0].1.folder_path);
        let lock = sidecar::write_lock();
        let mut sf = match sidecar::load(&src_dir) {
            Ok(sf) => sf.unwrap_or_else(sidecar::SidecarFile::new),
            Err(e) => {
                for (_, meta) in files {
                    skipped.push((meta.name, format!("sidecar load error: {e}")));
                }
                continue;
            }
        };
        let mut folder_moved = false;
        for (id, meta) in files {
            let from = src_dir.join(&meta.name);
            let to = dest.join(&meta.name);
            if to.exists() {
                skipped.push((meta.name, "a file with that name is already there".to_string()));
                continue;
            }
            if let Err(e) = std::fs::rename(&from, &to) {
                skipped.push((meta.name, format!("cannot move: {e}")));
                continue;
            }
            if let Some(entry) = sf.files.remove(&meta.name) {
                carried.push((meta.name.clone(), entry));
            }
            if let Err(e) = db.set_file_folder(id, dest_folder_id) {
                // The file is moved; the next scan of both folders repairs
                // the row. Report it rather than pretend.
                skipped.push((meta.name, format!("moved, but DB update failed: {e}")));
                continue;
            }
            moved.push(id);
            folder_moved = true;
        }
        if folder_moved {
            if let Err(e) = sidecar::save(&src_dir, &sf) {
                eprintln!("[move] sidecar save error for {}: {e}", src_dir.display());
            }
            let _ = db.set_folder_sidecar_mtime(folder_id, sidecar_mtime(&src_dir));
            touched_folders.push(folder_id);
        }
        drop(lock);
    }

    if !carried.is_empty() {
        let lock = sidecar::write_lock();
        let mut sf = sidecar::load(&dest)
            .map_err(|e| format!("sidecar load error for {}: {e}", dest.display()))?
            .unwrap_or_else(sidecar::SidecarFile::new);
        for (name, entry) in carried {
            sf.files.insert(name, entry);
        }
        sidecar::save(&dest, &sf).map_err(|e| format!("sidecar write error for {}: {e}", dest.display()))?;
        drop(lock);
    }
    if !moved.is_empty() {
        let _ = db.set_folder_sidecar_mtime(dest_folder_id, sidecar_mtime(&dest));
        // Reconcile the destination row from the sidecar that now holds the
        // carried entries, so rating/caption/hidden/date show without
        // waiting for the watcher.
        if let Ok(Some(sf)) = sidecar::load(&dest) {
            let metas: Vec<crate::types::SidecarMeta> = sf
                .files
                .iter()
                .map(|(name, e)| crate::types::SidecarMeta {
                    location: None,
                    name: name.clone(),
                    rating: e.rating as i64,
                    caption: e.caption.clone(),
                    hidden: e.hidden,
                    date_override: e.taken.as_deref().and_then(sidecar::datetime_to_ms),
                    updated_at: e.updated.as_deref().map(rfc3339_to_ms),
                    tags: e.tag_list(),
                    has_edits: e.has_edits(),
                    edit_digest: e.edit_digest(),
                })
                .collect();
            let _ = db.apply_sidecar_meta(dest_folder_id, metas);
        }
        let emitter = emitter.clone();
        for folder_id in touched_folders {
            emitter.emit_folder_changed(folder_id);
        }
        emitter.emit_folder_changed(dest_folder_id);
    }

    Ok(MoveReport { dest_folder_id, moved, skipped })
}

/// Move a file to the OS trash and remove its DB row (trash contract).
///
/// The only entry point is the fullscreen viewer; the grid has no selection
/// model yet so it gets no delete. Trash only; there is deliberately no
/// permanent-delete path.
///
/// If `trash::delete` fails (offline root, platform trash unavailable, etc.)
/// the DB is left alone and the error is returned for the UI to show.
///
/// The watcher will separately notice the file disappear from disk and run its
/// own folder reconcile (`scanner::reconcile_folder`), which deletes the same
/// row again. `Db::delete_file` on an already-missing id is a plain `DELETE ...
/// WHERE id=?` with nothing to match, so the two paths never conflict.
///
/// `async` so this runs on the async pool; `trash::delete` is blocking I/O.
pub fn delete_file<E: ScanEmitter>(state: &AppState, emitter: &E, file_id: i64) -> Result<(), String> {
    let db = state.db.clone();

    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;

    let path = PathBuf::from(&meta.folder_path).join(&meta.name);

    // The sidecar entry is deliberately left in place: restoring the file from
    // the trash should get its rating, caption and edits back. The trash move
    // reaches the watcher, whose scan_folder stamps the entry `missing_since`,
    // and the scanner prunes it after `sidecar::ORPHAN_HOLD`.
    trash::delete(&path).map_err(|e| format!("cannot move {} to trash: {e}", path.display()))?;

    db.delete_file(file_id).map_err(|e| format!("DB error removing row: {e}"))?;

    // Same event the scanner emits after a reconcile — the library grid
    // already listens for it and re-fetches the folder's rows.
    emitter.clone().emit_folder_changed(meta.folder_id);

    Ok(())
}

/// Return the absolute path for a file row, for the context menu's "Show in
/// file manager" item. FileRow carries no folder path of its own --
/// `db.get_file_path` already joins `files` and `folders` for `read_exif`
/// above, so this reuses it rather than widening FileRow for one caller.
///
/// `async` so this runs on the async pool, matching the other
/// file-path-touching commands here.
pub fn file_abs_path(state: &AppState, file_id: i64) -> Result<String, String> {
    let db = state.db.clone();

    let path = db
        .get_file_path(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;

    Ok(path.to_string_lossy().into_owned())
}

/// Returns an `ExifInfo` struct with known fields typed and an `other` list
/// for the rest.  Missing or unreadable EXIF degrades to an empty struct —
/// never returns an error.
///
/// `async` so this runs on the async pool; the file read is blocking.
pub fn read_exif(state: &AppState, file_id: i64) -> Result<ExifInfo, String> {
    let db = state.db.clone();

    let path = db
        .get_file_path(file_id)
        .map_err(|e| format!("DB error: {e}"))?;

    let path = match path {
        Some(p) => p,
        None => return Ok(ExifInfo::default_empty()),
    };

    // Read the file; on any error return empty (never error dialog).
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Ok(ExifInfo::default_empty()),
    };

    Ok(parse_full_exif(&bytes))
}

/// Every tag in the library with its file count.
pub fn list_tags(state: &AppState) -> Result<Vec<db::TagCount>, String> {
    state.db.list_tags().map_err(|e| e.to_string())
}

/// The DB + cache-sweep half of `remove_root`, kept as a plain function so it
/// is testable without a running app (same split as `ensure_edited_view_cache`
/// and friends further down this file).
fn remove_root_and_sweep_thumbs(db: &Db, cache_dir: &Path, root_id: i64) -> Result<(), String> {
    // Read every file's (id, hash) under this root before delete_root wipes
    // the rows -- it is the only record of which hash they had.
    let files = db.list_file_hashes_for_root(root_id).map_err(|e| e.to_string())?;

    db.delete_root(root_id).map_err(|e| e.to_string())?;

    // Quick thumbs are keyed by file id, never shared across files, so each
    // one is safe to delete unconditionally now that its row is gone.
    for (id, _hash) in &files {
        let _ = std::fs::remove_file(thumbnails::quick_cache_path(cache_dir, *id));
    }

    // Content-addressed thumbs (thumbnails.rs:21) may still be referenced by
    // a file under a different root -- sweep only a hash with no row left.
    let candidate_hashes: HashSet<String> = files.into_iter().filter_map(|(_, h)| h).collect();
    if !candidate_hashes.is_empty() {
        let candidates: Vec<String> = candidate_hashes.into_iter().collect();
        let still_referenced =
            db.hashes_still_referenced(&candidates).map_err(|e| e.to_string())?;
        for hash in candidates {
            if !still_referenced.contains(&hash) {
                thumbnails::sweep_hash(cache_dir, &hash, &[scanner::THUMB_SIZE, scanner::VIEW_THUMB_SIZE]);
            }
        }
    }

    Ok(())
}

/// Writes both lists in `scan_rules.json` from the live sets.
fn save_scan_rules(state: &AppState) -> std::io::Result<()> {
    let rules = {
        let ignored = state.ignored.read().unwrap();
        scan_rules::ScanRules::from_sets(&ignored, &state.faces.no_faces())
    };
    scan_rules::save(&state.scan_rules_path, &rules)
}

/// Reject a new file name that is empty, `.`/`..`, or would leave the folder.
/// Pure so the rules are testable without a database.
fn validate_new_file_name(new_name: &str) -> Result<(), String> {
    if new_name.trim().is_empty() {
        return Err("The name cannot be empty.".to_string());
    }
    if new_name == "." || new_name == ".." {
        return Err("That is not a valid file name.".to_string());
    }
    if new_name.contains('/') || new_name.contains('\\') || new_name.contains('\0') {
        return Err("A file name cannot contain / or \\.".to_string());
    }
    Ok(())
}

/// The blocking half of `rename_file`: validate, rename on disk, carry the
/// sidecar entry, repoint the DB row. Returns the fresh row and its folder id.
fn rename_file_inner(db: &Db, file_id: i64, new_name: &str) -> Result<(FileRow, i64), String> {
    use std::time::UNIX_EPOCH;

    validate_new_file_name(new_name)?;
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;
    let row_of = |db: &Db| -> Result<FileRow, String> {
        db.list_files(meta.folder_id)
            .map_err(|e| format!("DB read error: {e}"))?
            .into_iter()
            .find(|f| f.id == file_id)
            .ok_or_else(|| format!("file {file_id} missing after rename"))
    };
    if new_name == meta.name {
        return Ok((row_of(db)?, meta.folder_id));
    }

    let dir = PathBuf::from(&meta.folder_path);
    let from = dir.join(&meta.name);
    let to = dir.join(new_name);
    // `exists` follows symlinks; a dangling one is caught by symlink_metadata.
    if to.exists() || to.symlink_metadata().is_ok() {
        return Err(format!("A file named \"{new_name}\" already exists in this folder."));
    }

    let lock = sidecar::write_lock();
    let mut sf = sidecar::load(&dir)
        .map_err(|e| format!("sidecar load error: {e}"))?
        .unwrap_or_else(sidecar::SidecarFile::new);
    std::fs::rename(&from, &to).map_err(|e| format!("cannot rename: {e}"))?;
    if let Some(entry) = sf.files.remove(&meta.name) {
        sf.files.insert(new_name.to_string(), entry);
        if let Err(e) = sidecar::save(&dir, &sf) {
            eprintln!("[rename] sidecar save error for {}: {e}", dir.display());
        }
        let mtime = dir
            .join(sidecar::SIDECAR_FILENAME)
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        let _ = db.set_folder_sidecar_mtime(meta.folder_id, mtime);
    }
    drop(lock);

    db.rename_file(file_id, meta.folder_id, new_name.to_string())
        .map_err(|e| format!("renamed on disk, but the DB update failed: {e}"))?;
    Ok((row_of(db)?, meta.folder_id))
}

/// Ensure the edit-digest-addressed 1280/256 renders exist for a file that
/// has edits, generating both (via `render_and_cache_both`) on a cache miss.
///
/// A no-op if the 1280 class is already on disk. Only `ensure_view` calls
/// this today, but it mirrors `rotate_file`'s own render step (same sidecar
/// re-read, same `render_and_cache_both` call) so the two never drift.
fn ensure_edited_view_cache(
    folder_path: &str,
    name: &str,
    hash: &str,
    edit_digest: &str,
    cache_dir: &Path,
) -> Result<(), String> {
    let cache_path = thumbnails::edited_cache_path(cache_dir, hash, scanner::VIEW_THUMB_SIZE, edit_digest);
    if cache_path.exists() {
        return Ok(());
    }

    let file_path = PathBuf::from(folder_path).join(name);
    let ops = load_current_edits(folder_path, name)?;
    let bytes = std::fs::read(&file_path)
        .map_err(|e| format!("cannot read {}: {e}", file_path.display()))?;

    // Digest computed inside render_and_cache_both is edit_digest(&ops), same
    // as the `edit_digest` param by construction (both derive from the same
    // freshly-read sidecar entry), so there is nothing to reconcile after.
    edits::render_and_cache_both(&bytes, thumbnails::ext_of(name), hash, &ops, cache_dir)?;
    Ok(())
}

/// Parse full EXIF from raw bytes into an `ExifInfo`.
fn parse_full_exif(bytes: &[u8]) -> ExifInfo {
    use exif::{In, Reader, Tag, Value};

    let mut cursor = std::io::Cursor::new(bytes);
    let exif = match Reader::new().read_from_container(&mut cursor) {
        Ok(e) => e,
        Err(_) => return ExifInfo::default_empty(),
    };

    let str_field = |tag: Tag| -> Option<String> {
        exif.get_field(tag, In::PRIMARY).and_then(|f| {
            if let Value::Ascii(ref v) = f.value {
                v.first().and_then(|b| std::str::from_utf8(b).ok()).map(|s| s.trim().to_owned())
            } else {
                None
            }
        })
    };

    let make = str_field(Tag::Make);
    let model = str_field(Tag::Model);
    let lens = str_field(Tag::LensModel)
        .or_else(|| str_field(Tag::LensSpecification)); // fallback
    let datetime = str_field(Tag::DateTimeOriginal)
        .or_else(|| str_field(Tag::DateTime));

    // Exposure time — render as fraction e.g. "1/250".
    let exposure = exif.get_field(Tag::ExposureTime, In::PRIMARY).and_then(|f| {
        match &f.value {
            Value::Rational(v) => v.first().map(|r| {
                if r.num == 0 { return "0".to_owned(); }
                if r.denom == 1 { return format!("{}", r.num); }
                if r.num == 1 { return format!("1/{}", r.denom); }
                // Simplify: compute GCD to reduce the fraction.
                let g = gcd(r.num, r.denom);
                format!("{}/{}", r.num / g, r.denom / g)
            }),
            _ => None,
        }
    });

    // F-number — "f/2.8".
    let aperture = exif.get_field(Tag::FNumber, In::PRIMARY).and_then(|f| {
        match &f.value {
            Value::Rational(v) => v.first().map(|r| {
                if r.denom == 0 { return "f/?".to_owned(); }
                let val = r.num as f64 / r.denom as f64;
                format!("f/{val:.1}")
            }),
            _ => None,
        }
    });

    // ISO.
    let iso = exif.get_field(Tag::PhotographicSensitivity, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0));

    // Focal length — "50 mm".
    let focal_length = exif.get_field(Tag::FocalLength, In::PRIMARY).and_then(|f| {
        match &f.value {
            Value::Rational(v) => v.first().map(|r| {
                if r.denom == 0 { return "? mm".to_owned(); }
                let mm = r.num as f64 / r.denom as f64;
                if mm.fract() == 0.0 {
                    format!("{} mm", mm as u64)
                } else {
                    format!("{mm:.1} mm")
                }
            }),
            _ => None,
        }
    });

    // GPS: latitude and longitude.
    let gps = scanner::parse_gps(&exif);

    // Collect remaining fields into `other`, skipping the ones we already decoded.
    let known_tags: &[Tag] = &[
        Tag::Make, Tag::Model, Tag::LensModel, Tag::LensSpecification,
        Tag::DateTimeOriginal, Tag::DateTime,
        Tag::ExposureTime, Tag::FNumber, Tag::PhotographicSensitivity, Tag::FocalLength,
        Tag::GPSLatitude, Tag::GPSLatitudeRef, Tag::GPSLongitude, Tag::GPSLongitudeRef,
        Tag::Orientation, Tag::PixelXDimension, Tag::PixelYDimension,
        Tag::JPEGInterchangeFormat, Tag::JPEGInterchangeFormatLength,
    ];

    let mut other: Vec<(String, String)> = exif
        .fields()
        .filter(|f| f.ifd_num == In::PRIMARY && !known_tags.contains(&f.tag))
        .map(|f| (format!("{}", f.tag), f.display_value().to_string()))
        .collect();
    other.sort_by(|a, b| a.0.cmp(&b.0));
    other.truncate(50); // cap to avoid sending huge payloads

    ExifInfo { make, model, lens, exposure, aperture, iso, focal_length, datetime, gps, other }
}

/// Parse GPS coordinates from EXIF into decimal degrees.
fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::make_test_jpeg;

    // ── ensure_edited_view_cache (edit-digest render warm-up for ensure_view) ─
    //
    // ensure_view_thumb only ever generates the plain (unedited) 1280 cache
    // entry, but the viewer requests the edit-digest-addressed URL whenever
    // the file has edits. ensure_edited_view_cache closes that gap; these
    // tests cover its two paths: cache hit (no-op) and cache miss (render from
    // the sidecar's edit log).

    #[test]
    fn ensure_edited_view_cache_skips_when_already_present() {
        let cache_dir = tempfile::TempDir::new().unwrap();
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let digest = "deadbeefcafe";
        let path = thumbnails::edited_cache_path(cache_dir.path(), hash, scanner::VIEW_THUMB_SIZE, digest);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"already cached").unwrap();

        // folder_path/name point at nothing real; if the cache-hit check did
        // not short-circuit, the sidecar load or file read below it would
        // error and this would fail.
        let result = ensure_edited_view_cache(
            "/nonexistent/folder", "missing.jpg", hash, digest, cache_dir.path(),
        );
        assert!(result.is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"already cached");
    }

    #[test]
    fn ensure_edited_view_cache_renders_rotated_edit_from_sidecar() {
        let folder = tempfile::TempDir::new().unwrap();
        let cache_dir = tempfile::TempDir::new().unwrap();

        let bytes = make_test_jpeg(4, 2);
        std::fs::write(folder.path().join("photo.jpg"), &bytes).unwrap();

        use sha1::{Digest, Sha1};
        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let hash = format!("{:x}", hasher.finalize());

        let ops = vec![edits::EditOp::Rotate { turns: 1 }];
        let digest = edits::edit_digest(&ops);

        let mut sf = sidecar::SidecarFile::new();
        let entry = sidecar::SidecarEntry { hash: hash.clone(), edits: Some(ops), ..Default::default() };
        sf.files.insert("photo.jpg".to_string(), entry);
        sidecar::save(folder.path(), &sf).unwrap();

        let result = ensure_edited_view_cache(
            folder.path().to_str().unwrap(), "photo.jpg", &hash, &digest, cache_dir.path(),
        );
        assert!(result.is_ok());

        // 1280 class: a clockwise quarter turn swaps a 4x2 source to 2x4.
        let view_path = thumbnails::edited_cache_path(cache_dir.path(), &hash, scanner::VIEW_THUMB_SIZE, &digest);
        assert!(view_path.exists());
        let view_img = image::load_from_memory(&std::fs::read(&view_path).unwrap()).unwrap();
        assert_eq!((view_img.width(), view_img.height()), (2, 4));

        // render_and_cache_both also writes the 256 class the grid uses.
        let thumb_path = thumbnails::edited_cache_path(cache_dir.path(), &hash, scanner::THUMB_SIZE, &digest);
        assert!(thumb_path.exists());
    }

    #[test]
    fn remove_root_sweeps_dead_hash_but_keeps_one_shared_with_another_root() {
        let work = tempfile::TempDir::new().unwrap();
        let cache_dir = work.path().join("cache");
        let db = Db::open(&work.path().join("test.db")).unwrap();

        let root_a = db.add_root(Path::new("/a"), None).unwrap();
        let folder_a = db.upsert_folder(root_a, Path::new("/a/pics")).unwrap();
        let ids_a = db
            .upsert_files_stat(vec![
                crate::types::FileStat {
                    folder_id: folder_a,
                    name: "only_in_a.jpg".into(),
                    size: 1,
                    mtime: 1,
                    kind: crate::types::FileKind::SupportedImage,
                },
                crate::types::FileStat {
                    folder_id: folder_a,
                    name: "shared.jpg".into(),
                    size: 1,
                    mtime: 1,
                    kind: crate::types::FileKind::SupportedImage,
                },
            ])
            .unwrap();
        db.set_file_hash(ids_a[0], "onlyinaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()).unwrap();
        db.set_file_hash(ids_a[1], "sharedhashhhhhhhhhhhhhhhhhhhhhhhhhhhhhh".into()).unwrap();

        // A second root has its own file under the same hash as "shared.jpg"
        // -- that hash must survive removing root_a.
        let root_b = db.add_root(Path::new("/b"), None).unwrap();
        let folder_b = db.upsert_folder(root_b, Path::new("/b/pics")).unwrap();
        let ids_b = db
            .upsert_files_stat(vec![crate::types::FileStat {
                folder_id: folder_b,
                name: "dup.jpg".into(),
                size: 1,
                mtime: 1,
                kind: crate::types::FileKind::SupportedImage,
            }])
            .unwrap();
        db.set_file_hash(ids_b[0], "sharedhashhhhhhhhhhhhhhhhhhhhhhhhhhhhhh".into()).unwrap();

        // Seed the caches a real ingest would have produced for root_a's files.
        for hash in ["onlyinaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "sharedhashhhhhhhhhhhhhhhhhhhhhhhhhhhhhh"] {
            thumbnails::write_cache(&thumbnails::cache_path(&cache_dir, hash, scanner::THUMB_SIZE), b"x").unwrap();
            thumbnails::write_cache(&thumbnails::cache_path(&cache_dir, hash, scanner::VIEW_THUMB_SIZE), b"x").unwrap();
        }
        for &id in &ids_a {
            thumbnails::write_cache(&thumbnails::quick_cache_path(&cache_dir, id), b"q").unwrap();
        }

        remove_root_and_sweep_thumbs(&db, &cache_dir, root_a).unwrap();

        // root_a is gone; root_b is untouched.
        assert_eq!(db.list_roots().unwrap().iter().map(|r| r.id).collect::<Vec<_>>(), vec![root_b]);

        // The hash unique to root_a is fully swept.
        assert!(!thumbnails::cache_path(&cache_dir, "onlyinaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", scanner::THUMB_SIZE).exists());
        assert!(!thumbnails::cache_path(&cache_dir, "onlyinaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", scanner::VIEW_THUMB_SIZE).exists());

        // The hash root_b still references keeps its cache at both sizes.
        assert!(
            thumbnails::cache_path(&cache_dir, "sharedhashhhhhhhhhhhhhhhhhhhhhhhhhhhhhh", scanner::THUMB_SIZE).exists(),
            "a hash still referenced by another root must keep its cached thumb"
        );
        assert!(thumbnails::cache_path(&cache_dir, "sharedhashhhhhhhhhhhhhhhhhhhhhhhhhhhhhh", scanner::VIEW_THUMB_SIZE).exists());

        // Quick thumbs are per-file-id and never shared: both of root_a's are gone.
        for &id in &ids_a {
            assert!(!thumbnails::quick_cache_path(&cache_dir, id).exists());
        }
    }

    #[test]
    fn remove_root_on_an_offline_root_still_removes_it() {
        // Removing a root is path/DB work only, never a disk read of the root
        // itself, so an offline (unmounted) root removes exactly like an
        // online one.
        let work = tempfile::TempDir::new().unwrap();
        let cache_dir = work.path().join("cache");
        let db = Db::open(&work.path().join("test.db")).unwrap();

        let root_id = db.add_root(Path::new("/mnt/unplugged"), Some("marker.jpg".into())).unwrap();
        db.set_root_online(root_id, false).unwrap();

        remove_root_and_sweep_thumbs(&db, &cache_dir, root_id).unwrap();

        assert!(db.list_roots().unwrap().is_empty());
    }

    /// A folder on disk with `a.jpg` (rated, captioned in the sidecar) and
    /// `b.jpg`, both registered in a fresh DB.
    fn rename_fixture() -> (tempfile::TempDir, Db, i64, Vec<i64>) {
        let work = tempfile::TempDir::new().unwrap();
        let pics = work.path().join("pics");
        std::fs::create_dir_all(&pics).unwrap();
        std::fs::write(pics.join("a.jpg"), b"aaa").unwrap();
        std::fs::write(pics.join("b.jpg"), b"bbb").unwrap();
        let mut sf = sidecar::SidecarFile::new();
        let entry = sf.files.entry("a.jpg".to_string()).or_default();
        entry.rating = 4;
        entry.caption = Some("keep me".to_string());
        sidecar::save(&pics, &sf).unwrap();

        let db = Db::open(&work.path().join("test.db")).unwrap();
        let root = db.add_root(work.path(), None).unwrap();
        let folder = db.upsert_folder(root, &pics).unwrap();
        let ids = db
            .upsert_files_stat(
                ["a.jpg", "b.jpg"]
                    .iter()
                    .map(|n| crate::types::FileStat {
                        folder_id: folder,
                        name: n.to_string(),
                        size: 3,
                        mtime: 1,
                        kind: crate::types::FileKind::SupportedImage,
                    })
                    .collect(),
            )
            .unwrap();
        (work, db, folder, ids)
    }

    #[test]
    fn rename_carries_sidecar_entry_and_keeps_the_row_id() {
        let (work, db, folder, ids) = rename_fixture();
        let (row, folder_id) = rename_file_inner(&db, ids[0], "renamed.jpg").unwrap();
        assert_eq!((row.id, row.name.as_str(), folder_id), (ids[0], "renamed.jpg", folder));

        let pics = work.path().join("pics");
        assert!(!pics.join("a.jpg").exists());
        assert_eq!(std::fs::read(pics.join("renamed.jpg")).unwrap(), b"aaa");
        let sf = sidecar::load(&pics).unwrap().unwrap();
        assert!(!sf.files.contains_key("a.jpg"));
        let entry = &sf.files["renamed.jpg"];
        assert_eq!((entry.rating, entry.caption.as_deref()), (4, Some("keep me")));

        // A rescan that sees the new name leaves exactly one row for it.
        let disk: std::collections::HashSet<String> =
            ["renamed.jpg", "b.jpg"].iter().map(|s| s.to_string()).collect();
        assert!(!scanner::reconcile_folder(&db, &scanner::NoopEmitter, folder, &disk));
        let rows = db.list_files(folder).unwrap();
        assert_eq!(rows.iter().filter(|f| f.name == "renamed.jpg").count(), 1);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn rename_onto_an_existing_name_is_refused() {
        let (work, db, _, ids) = rename_fixture();
        let err = rename_file_inner(&db, ids[0], "b.jpg").unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        let pics = work.path().join("pics");
        assert_eq!(std::fs::read(pics.join("a.jpg")).unwrap(), b"aaa");
        assert_eq!(std::fs::read(pics.join("b.jpg")).unwrap(), b"bbb");
        assert!(sidecar::load(&pics).unwrap().unwrap().files.contains_key("a.jpg"));
    }

    #[test]
    fn rename_refuses_separators_and_empty_names_and_ignores_unchanged() {
        let (work, db, _, ids) = rename_fixture();
        for bad in ["x/y.jpg", "x\\y.jpg", "../evil.jpg", "", "  ", ".", ".."] {
            assert!(rename_file_inner(&db, ids[0], bad).is_err(), "{bad:?} should be refused");
        }
        assert!(work.path().join("pics").join("a.jpg").exists());
        let (row, _) = rename_file_inner(&db, ids[0], "a.jpg").unwrap();
        assert_eq!(row.name, "a.jpg");
    }
}
