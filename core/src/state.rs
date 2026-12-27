//! Application state: what `open` loads at startup and what `resume` starts.
//!
//! `open` only reads: the library DB, album JSON, ignore rules, faces,
//! places and video settings. `resume` starts the background work for every known root
//! (rescan, watcher, face pass). The split lets a UI hold the state before
//! any event fires.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::db::{self, Db};
use crate::faces::{self, pass::FacesState};
use crate::scanner::{self, IngestQueue, ScanEmitter};
use crate::watcher::{self, RootWatcher};
use crate::{albums, places, rfc3339_to_ms, scan_rules, video};

/// Global app state. The egui app manages one; any other UI builds its own
/// the same way, with `open` then `resume`.
pub struct AppState {
    pub db: Db,
    pub cache_dir: PathBuf,
    /// `<app_data_dir>/albums/` -- one JSON per album.
    pub albums_dir: PathBuf,
    /// `<app_data_dir>/immich.json` -- Immich server URL + last-seen server
    /// version. The API key itself lives in the OS keyring, never here.
    pub immich_config_path: PathBuf,
    /// `<app_data_dir>/scan_rules.json` -- the persisted ignore list. Not in
    /// SQLite: a schema bump wipes and rebuilds the DB, and which folders the
    /// user chose to ignore must survive that.
    pub scan_rules_path: PathBuf,
    /// Live set of ignored folder paths, shared with the scanner and the
    /// watcher so a `set_folder_ignored` call takes effect on the next scan
    /// or the next watcher event without restarting anything. Read-mostly:
    /// a scan snapshots it once at the start of a run; the watcher
    /// re-reads it per debounced event batch.
    pub ignored: Arc<RwLock<HashSet<PathBuf>>>,
    /// One watcher handle per root, keyed by root_id.
    pub watchers: Mutex<Vec<(i64, RootWatcher)>>,
    /// The active ingest queue, if a scan is running.  `prioritize_folder`
    /// grabs this to reorder work.  `None` when no scan is in progress.
    /// Stored as `Arc` so it can be cheaply cloned into scan threads.
    pub ingest_queue: Arc<Mutex<Option<Arc<IngestQueue>>>>,
    /// Global scan coordinator: at most one full-root scan runs at a time.
    /// Each call to run_scan acquires this lock before doing stat+quick+quality
    /// work.  Watcher-triggered single-folder reconciles pass `None` as the lock
    /// so they bypass it (they are small and can run concurrently).
    pub scan_lock: Arc<Mutex<()>>,
    /// Face detection/embedding/clustering state: the shared `faces.db`
    /// handle plus the face pass's single-run guard and stop flag. `Arc` so
    /// it can be cloned into the pass's background thread and into every
    /// command handler.
    pub faces: Arc<FacesState>,
    /// `<app_data_dir>/faces.json` -- the detection toggle and cluster
    /// threshold, same pattern as `immich_config_path`.
    pub faces_config_path: PathBuf,
    /// Digests `preview_tune` has written into the real 1280 render cache,
    /// keyed by file hash. `preview_tune` reuses the ordinary
    /// `edited_cache_path` addressing (so a value the user ends up applying
    /// needs no further render), which means its temporary files are not
    /// otherwise distinguishable from a committed edit's cache entry; this is
    /// how `discard_tune_previews` knows which ones it is allowed to delete.
    pub tune_previews: Mutex<HashMap<String, HashSet<String>>>,
    /// Places settings, `<app_data_dir>/places.json`.
    pub places: Mutex<places::PlacesConfig>,
    pub places_config_path: PathBuf,
    /// Video settings, `<app_data_dir>/videos.json`. `include_videos` is
    /// mirrored into `video::set_included`, which is what the scanner reads.
    pub videos: Mutex<video::VideoConfig>,
    pub videos_config_path: PathBuf,
    /// Exclusive lock on `<data_dir>/qicasa.lock`, held for the life of the
    /// state so a second process (another window, or another UI) cannot open
    /// and write the same library. Released when dropped.
    _lock: std::fs::File,
}

impl AppState {
    /// Load everything the app needs from `data_dir` and `cache_dir`,
    /// creating both if missing. Starts no background work except the faces
    /// persister thread; call `resume` for the rest.
    pub fn open(data_dir: &Path, cache_dir: &Path) -> Result<AppState, String> {
        let data_dir = data_dir.to_path_buf();
        let cache_dir = cache_dir.to_path_buf();

        // Ensure directories exist.
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("cannot create app_data_dir: {e}"))?;
        std::fs::create_dir_all(&cache_dir).map_err(|e| format!("cannot create app_cache_dir: {e}"))?;

        // One process per library: SQLite and the sidecar writers assume a
        // single writer. The OS drops the lock if the process dies.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(data_dir.join("qicasa.lock"))
            .map_err(|e| format!("cannot create lock file: {e}"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("another qicasa window already has this library open".to_owned());
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(format!("cannot lock the library: {e}")),
        }

        let db_path = data_dir.join("cache").join("library.db");
        // The quick-thumb cache (thumbs/q/<file_id>.jpg) is keyed by the
        // ephemeral file id. If the DB is about to be recreated (version bump
        // or corruption), ids get reassigned and those files would serve a
        // different photo's thumbnail (the "thumbnails from other folders"
        // bug). Clear it so the id-route 404s to a placeholder until the
        // quick pass regenerates correct entries.
        let quick_cache_stale = db::will_recreate(&db_path);
        let db = Db::open(&db_path).map_err(|e| format!("cannot open database: {e}"))?;
        if quick_cache_stale {
            let quick_dir = cache_dir.join("thumbs").join("q");
            if quick_dir.exists() {
                if let Err(e) = std::fs::remove_dir_all(&quick_dir) {
                    eprintln!("[cache] could not clear stale quick cache: {e}");
                } else {
                    eprintln!("[cache] cleared stale quick-thumb cache (DB recreated)");
                }
            }
        }

        // Album store + DB mirror: read every album JSON once and rebuild the
        // `albums`/`album_files` mirror tables from it, same "cache is
        // disposable, JSON is canonical" contract as the rest of the DB. A
        // corrupt album file is skipped (with a warning) by
        // `albums::load_all`, never here.
        let albums_dir = data_dir.join("albums");
        std::fs::create_dir_all(&albums_dir).map_err(|e| format!("cannot create albums dir: {e}"))?;
        let loaded_albums = albums::load_all(&albums_dir);
        let mirror_input: Vec<(String, String, i64, Vec<String>)> = loaded_albums
            .iter()
            .map(|a| {
                (
                    a.id.clone(),
                    a.name.clone(),
                    rfc3339_to_ms(&a.updated),
                    a.photos.iter().map(|p| p.hash.clone()).collect(),
                )
            })
            .collect();
        if let Err(e) = db.rebuild_albums_mirror(mirror_input) {
            eprintln!("[albums] mirror rebuild failed: {e}");
        }

        let roots = db.list_roots().unwrap_or_default();
        let root_paths: Vec<PathBuf> = roots.iter().map(|r| PathBuf::from(&r.path)).collect();

        // Ignore rules: loaded once here and shared live with every scan and
        // the watcher via AppState.ignored, so a set_folder_ignored call
        // later never needs a watcher restart. A missing file means nothing
        // is ignored yet, not an error (scan_rules::load's contract); a
        // corrupt one degrades to the same rather than blocking startup.
        let scan_rules_path = data_dir.join("scan_rules.json");
        let rules = match scan_rules::load(&scan_rules_path) {
            Ok(r) => r.unwrap_or_default(),
            Err(e) => {
                eprintln!("[scan_rules] load error, starting with no ignored folders: {e}");
                scan_rules::ScanRules::default()
            }
        };
        // A rules file is external input (it can be hand-edited): take on-disk case, once, at load.
        let exact = |s: String| PathBuf::from(crate::pathkey::exact_key(Path::new(&s)));
        let ignored: HashSet<PathBuf> = rules.ignored.into_iter().map(exact).collect();
        let no_faces: HashSet<PathBuf> = rules.no_faces.into_iter().map(exact).collect();
        // Known gap closed: a hand-edited scan_rules.json naming a watched
        // root's own path is dropped here rather than left to leave that root
        // scanned by nothing.
        let (ignored, dropped) = scan_rules::validated(ignored, &root_paths);
        for path in &dropped {
            eprintln!("[scan_rules] dropped {path:?}: it is a watched root's own path");
        }
        if !dropped.is_empty() {
            let rules = scan_rules::ScanRules::from_sets(&ignored, &no_faces);
            if let Err(e) = scan_rules::save(&scan_rules_path, &rules) {
                eprintln!("[scan_rules] could not save cleaned rules: {e}");
            }
        }
        let ignored = Arc::new(RwLock::new(ignored));

        // Face detection/embedding/clustering state.
        let faces_db_path = data_dir.join("faces.db");
        let faces_db = faces::db::FacesDb::open(&faces_db_path).map_err(|e| format!("cannot open faces.db: {e}"))?;
        let faces_state = Arc::new(FacesState::new(faces_db));
        faces_state.set_no_faces(no_faces);
        faces_state.start_persister(db.clone());

        // Face options: a missing/corrupt faces.json degrades to the
        // documented defaults (enabled, 0.55) rather than blocking startup,
        // same tolerance `scan_rules::load` gets above. The join threshold
        // takes effect immediately since `cluster::assign` reads it live;
        // `enabled` gates the startup pass in `resume` and every later
        // add_root/rescan_root/ set_folder_ignored call site.
        let faces_config_path = data_dir.join("faces.json");
        let places_config_path = data_dir.join("places.json");
        let places_config = match places::load_config(&places_config_path) {
            Ok(c) => c.unwrap_or_default(),
            Err(e) => {
                eprintln!("[places] config load error, using defaults: {e}");
                places::PlacesConfig::default()
            }
        };
        let faces_config = match faces::load_config(&faces_config_path) {
            Ok(c) => c.unwrap_or_default(),
            Err(e) => {
                eprintln!("[faces] config load error, using defaults: {e}");
                faces::FacesConfig::default()
            }
        };
        faces::cluster::set_join_threshold(faces_config.join_threshold);
        faces::suggest::set_suggest_threshold(faces_config.suggest_threshold);
        faces_state.set_enabled(faces_config.enabled);

        // Video settings: missing or corrupt means the defaults, videos off.
        let videos_config_path = data_dir.join("videos.json");
        let videos_config = match video::load_config(&videos_config_path) {
            Ok(c) => c.unwrap_or_default(),
            Err(e) => {
                eprintln!("[videos] config load error, using defaults: {e}");
                video::VideoConfig::default()
            }
        };
        video::set_included(videos_config.include_videos);

        let immich_config_path = data_dir.join("immich.json");

        Ok(AppState {
            db,
            cache_dir,
            albums_dir,
            immich_config_path,
            scan_rules_path,
            ignored,
            watchers: Mutex::new(Vec::new()),
            ingest_queue: Arc::new(Mutex::new(None)),
            scan_lock: Arc::new(Mutex::new(())),
            faces: faces_state,
            faces_config_path,
            tune_previews: Mutex::new(HashMap::new()),
            places: Mutex::new(places_config),
            places_config_path,
            videos: Mutex::new(videos_config),
            videos_config_path,
            _lock: lock,
        })
    }

    /// Resume existing roots: rescan each (reconciles changes made while
    /// the app was closed, re-runs the offline check), re-attach its
    /// watcher, and start the face pass. New roots get the same treatment
    /// in `add_root`.
    ///
    /// Call once, after `open` and before the UI can add or remove roots, so
    /// this sees the same roots `open` validated the ignore list against.
    ///
    /// The queue slot is shared -- multiple simultaneous root scans will
    /// contend on it, which is fine: the slot holds whichever scan is
    /// currently in its ingest phase.
    ///
    /// The scan_lock serializes full-root scans so they don't oversubscribe
    /// CPU and disk.  Queued scans run in order.
    pub fn resume<E: ScanEmitter>(&self, emitter: E) {
        let roots = self.db.list_roots().unwrap_or_default();
        let online_root_ids: Vec<i64> = roots.iter().filter(|r| r.online).map(|r| r.id).collect();
        let mut watchers = self.watchers.lock().unwrap();
        for root in roots {
            let root_path = PathBuf::from(&root.path);
            let db2 = self.db.clone();
            let cache2 = self.cache_dir.clone();
            let scan_emitter = emitter.clone();
            let scan_path = root_path.clone();
            let queue_slot = Arc::clone(&self.ingest_queue);
            let scan_lock2 = Arc::clone(&self.scan_lock);
            let ignored_snapshot = self.ignored.read().unwrap().clone();
            let faces_state2 = Arc::clone(&self.faces);
            let faces_db2 = self.db.clone();
            let faces_cache2 = self.cache_dir.clone();
            let faces_emitter2 = emitter.clone();
            std::thread::spawn(move || {
                scanner::run_scan(
                    db2,
                    scan_emitter,
                    root.id,
                    scan_path,
                    cache2,
                    Some(queue_slot),
                    Some(scan_lock2),
                    ignored_snapshot,
                );
                // Same tail add_root and rescan_root have. The startup
                // pass below starts before this scan has refilled the
                // files table, which after a schema wipe is empty, so
                // that pass finds nothing; this one sees the rows.
                // start_pass queues the root if a pass is still live.
                if faces_state2.is_enabled() {
                    faces::pass::start_pass(&faces_state2, faces_db2, faces_cache2, faces_emitter2, vec![root.id]);
                }
            });
            if let Some(rw) = watcher::watch_root(
                root.id,
                root_path,
                self.cache_dir.clone(),
                self.db.clone(),
                emitter.clone(),
                Arc::clone(&self.scan_lock),
                Arc::clone(&self.ignored),
            ) {
                watchers.push((root.id, rw));
            }
        }

        // Start the face pass once on startup for every online root. This
        // reads the files table directly rather than waiting on the per-root
        // resume scans above, so it starts immediately instead of only after
        // the first root's stat/quick pass finishes. Each resume scan starts
        // one again when it finishes, for the rows this one could not see
        // yet.
        if self.faces.is_enabled() && !online_root_ids.is_empty() {
            faces::pass::start_pass(&self.faces, self.db.clone(), self.cache_dir.clone(), emitter, online_root_ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_open_of_the_same_library_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (data, cache) = (dir.path().join("data"), dir.path().join("cache"));
        let first = AppState::open(&data, &cache).unwrap();
        let err = AppState::open(&data, &cache).err().expect("second open must fail");
        assert!(err.contains("another qicasa window"), "{err}");
        drop(first);
        // Other tests in this process spawn children. A child forked before
        // it execs shares the lock file's description and holds the lock
        // until the exec, so allow a few retries before calling it a failure.
        let mut reopened = AppState::open(&data, &cache).map(|_| ());
        for _ in 0..50 {
            if reopened.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            reopened = AppState::open(&data, &cache).map(|_| ());
        }
        reopened.unwrap();
    }
}
