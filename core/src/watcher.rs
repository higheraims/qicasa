//! Filesystem watcher for photo roots.
//!
//! Uses `notify-debouncer-mini` with a ~500 ms debounce window.  When debounced
//! events arrive for a folder inside a known root, the watcher calls
//! `scanner::scan_folder` for each affected folder — a cheap per-folder
//! stat+reconcile+quick-pass that avoids re-walking the entire root tree.
//!
//! If an event targets the root path itself, a full `scanner::run_scan` is
//! triggered instead (same as before).
//!
//! No scan_lock is held for single-folder scans (they are small and concurrent
//! with each other and with full scans).  Full-root rescans still take the lock.
//!
//! The sidecar files this app writes are filtered out before any of that: they
//! are our own writes, already reflected in the DB, and one landing in the root
//! folder used to escalate to a full-tree rescan.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::sync::mpsc;
use std::time::Duration;

use notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebouncedEvent, DebounceEventResult};

use crate::db::Db;
use crate::scan_rules;
use crate::scanner::{self, ScanEmitter};

// ── Watcher handle ────────────────────────────────────────────────────────────

/// Owned handle that keeps the watcher thread alive.
/// Dropping this stops the watcher.
pub struct RootWatcher {
    // Keeping the debouncer alive keeps the background thread alive.
    // The field is intentionally unused beyond Drop.
    _debouncer: notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>,
}

/// Start watching `root_path` for changes.  On debounced events the watcher will
/// call `scanner::scan_folder` for each affected folder rather than `run_scan`,
/// which would walk the entire root for one changed folder.
///
/// `scan_lock` is kept for correctness: if a change is detected at the root
/// path itself, a full `run_scan` is triggered and it takes the lock so it
/// serialises behind any already-running scan.
///
/// Returns `None` if the watcher could not be started (logged to stderr).
pub fn watch_root<E: ScanEmitter>(
    root_id: i64,
    root_path: PathBuf,
    cache_dir: PathBuf,
    db: Db,
    emitter: E,
    scan_lock: Arc<Mutex<()>>,
    ignored: Arc<RwLock<HashSet<PathBuf>>>,
) -> Option<RootWatcher> {
    // Channel for events from the debouncer.
    let (event_tx, event_rx) = mpsc::channel::<DebounceEventResult>();

    let debounce_duration = Duration::from_millis(500);
    let mut debouncer = match new_debouncer(debounce_duration, event_tx) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[watcher] failed to create debouncer for {}: {e}", root_path.display());
            return None;
        }
    };

    if let Err(e) = debouncer.watcher().watch(&root_path, RecursiveMode::Recursive) {
        eprintln!("[watcher] failed to watch {}: {e}", root_path.display());
        return None;
    }

    eprintln!("[watcher] watching {}", root_path.display());

    // Spawn dispatch thread.
    std::thread::spawn(move || {
        dispatch_loop(event_rx, root_id, root_path, cache_dir, db, emitter, scan_lock, ignored);
    });

    Some(RootWatcher { _debouncer: debouncer })
}

/// True for the sidecar files this app writes, in either their final or
/// their mid-write temporary name.
fn is_our_sidecar(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(crate::sidecar::SIDECAR_FILENAME) | Some(crate::sidecar::SIDECAR_TMP)
    )
}

/// Map debounced event paths to the set of folders they affect, dropping
/// anything outside `root_path`.
///
/// A path that is a directory on disk is itself the affected folder; anything
/// else is treated as a file and maps to its parent. `is_dir` is the test
/// rather than the path's shape because during a delete the path is already
/// gone.
///
/// Our own sidecar writes are dropped first. Every one of them comes from a
/// command that has already updated the DB to match, so a scan triggered by one
/// can only re-derive what we just wrote. Leaving them in was not merely
/// wasteful: a sidecar in the root folder has the root as its parent, which
/// `is_root_level` reads as "the root directory itself changed" and escalates to
/// a full tree walk, so rating one photo that sits directly in the root
/// rescanned the entire library. Both names are filtered because `sidecar::save`
/// writes the `.tmp` and renames it, which the watcher sees as two events.
///
/// A path under an ignored folder is dropped too: the scanner would no-op on it
/// anyway (`scan_folder`, `filter_entry` in run_scan), so there is no reason to
/// route it through a scan at all.
fn affected_folders(
    paths: impl Iterator<Item = PathBuf>,
    root_path: &Path,
    ignored: &HashSet<PathBuf>,
) -> HashSet<PathBuf> {
    paths
        .filter(|path| !is_our_sidecar(path))
        .filter_map(|path| {
            if path.is_dir() {
                Some(path)
            } else {
                path.parent().map(|p| p.to_path_buf())
            }
        })
        .filter(|p| p.starts_with(root_path))
        .filter(|p| !scan_rules::is_ignored(p, ignored))
        .collect()
}

/// True when the only affected folder is the root directory itself, which
/// escalates to a full `run_scan` rather than per-folder reconciles.
fn is_root_level(folders: &HashSet<PathBuf>, root_path: &Path) -> bool {
    folders.len() == 1 && folders.iter().next().is_some_and(|p| p == root_path)
}

#[allow(clippy::too_many_arguments)]
fn dispatch_loop<E: ScanEmitter>(
    event_rx: mpsc::Receiver<DebounceEventResult>,
    root_id: i64,
    root_path: PathBuf,
    cache_dir: PathBuf,
    db: Db,
    emitter: E,
    scan_lock: Arc<Mutex<()>>,
    ignored: Arc<RwLock<HashSet<PathBuf>>>,
) {
    for result in event_rx {
        let events: Vec<DebouncedEvent> = match result {
            Ok(evs) => evs,
            Err(e) => {
                eprintln!("[watcher] notify error: {e}");
                continue;
            }
        };

        // Snapshot once per event batch so `set_folder_ignored` takes effect on
        // the very next batch without restarting the watcher -- this thread
        // never re-reads `ignored` mid-batch.
        let ignored_snapshot = ignored.read().unwrap().clone();

        let affected_folders =
            affected_folders(events.into_iter().map(|e| e.path), &root_path, &ignored_snapshot);

        if affected_folders.is_empty() {
            continue;
        }

        eprintln!(
            "[watcher] {} folder(s) changed under root {root_id}",
            affected_folders.len()
        );

        // Reconcile only the affected folders, not the whole root.
        //
        // If ALL of the affected paths resolve to exactly the root itself, fall
        // back to a full run_scan (e.g. the root directory was directly modified).
        // For any sub-folder, call scan_folder which stats/reconciles/quick-passes
        // only that one folder — no full tree walk.
        let only_root = is_root_level(&affected_folders, &root_path);

        if only_root {
            // Root-level event → full rescan (takes the scan_lock).
            eprintln!("[watcher] root-level event for root {root_id}, running full rescan");
            scanner::run_scan(
                db.clone(),
                emitter.clone(),
                root_id,
                root_path.clone(),
                cache_dir.clone(),
                None,
                Some(Arc::clone(&scan_lock)),
                ignored_snapshot.clone(),
            );
        } else {
            // Per-folder fast reconcile — no scan_lock needed (small, concurrent-safe).
            for folder_path in &affected_folders {
                scanner::scan_folder(
                    &db,
                    &emitter.clone(),
                    root_id,
                    &root_path,
                    folder_path,
                    &cache_dir,
                    &ignored_snapshot,
                );
            }
        }
    }

    eprintln!("[watcher] event channel closed for root {root_id}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use crate::sidecar::{SIDECAR_FILENAME, SIDECAR_TMP};
    use std::time::Instant;

    /// The regression this guards: a sidecar write in the root folder used to
    /// collapse to {root}, which `is_root_level` reads as the root directory
    /// itself changing, escalating one rating to a full walk of the tree.
    /// Libraries whose root holds photos directly, the common Picasa layout, hit
    /// it on every star.
    #[test]
    fn root_sidecar_write_triggers_no_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let sidecar = root.join(SIDECAR_FILENAME);
        fs::write(&sidecar, "{}").unwrap();

        let folders = affected_folders(std::iter::once(sidecar), &root, &HashSet::new());

        assert!(folders.is_empty(), "our own sidecar write must not trigger a scan");
        assert!(!is_root_level(&folders, &root));
    }

    /// `sidecar::save` writes the temp name and renames it, so the watcher
    /// sees both. Filtering only the final name would leave the escalation
    /// reachable through the `.tmp` event.
    #[test]
    fn sidecar_temp_file_triggers_no_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();

        let folders = affected_folders(std::iter::once(root.join(SIDECAR_TMP)), &root, &HashSet::new());

        assert!(folders.is_empty(), "the mid-write temp name must be filtered too");
    }

    /// The filter is on our sidecars specifically, not on dotfiles or on the
    /// root folder: a real change still reconciles the folder it landed in.
    #[test]
    fn a_real_file_change_still_maps_to_its_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let sub = root.join("Airshow");
        fs::create_dir(&sub).unwrap();
        let photo = sub.join("IMG_0001.JPG");
        fs::write(&photo, "x").unwrap();

        let folders = affected_folders(std::iter::once(photo), &root, &HashSet::new());

        assert_eq!(folders.len(), 1);
        assert!(folders.contains(&sub));
        assert!(!is_root_level(&folders, &root));
    }

    /// A photo dropped directly into the root is still a root-level change.
    /// The fix must not buy its savings by breaking that escalation.
    #[test]
    fn a_real_file_change_in_the_root_is_still_root_level() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let photo = root.join("SisterBetty.jpg");
        fs::write(&photo, "x").unwrap();

        let folders = affected_folders(std::iter::once(photo), &root, &HashSet::new());

        assert!(is_root_level(&folders, &root));
    }

    /// End to end against the real debouncer `watch_root` builds: a sidecar
    /// write reaches the watcher (nothing upstream filters it) and comes out
    /// of `affected_folders` as nothing to scan.
    #[test]
    fn debouncer_sees_our_sidecar_write_but_it_maps_to_no_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();

        let (tx, rx) = mpsc::channel::<DebounceEventResult>();
        let mut debouncer = new_debouncer(Duration::from_millis(500), tx).unwrap();
        debouncer.watcher().watch(&root, RecursiveMode::Recursive).unwrap();

        fs::write(root.join(SIDECAR_FILENAME), "{}").unwrap();

        // Collect raw event paths over a few debounce windows, so the two
        // halves can be asserted separately: that the write reached us at
        // all, and what it maps to.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut paths: Vec<PathBuf> = Vec::new();
        while Instant::now() < deadline && paths.is_empty() {
            if let Ok(Ok(events)) = rx.recv_timeout(Duration::from_millis(500)) {
                paths.extend(events.into_iter().map(|e| e.path));
            }
        }

        assert!(
            paths.iter().any(|p| is_our_sidecar(p)),
            "the watcher should still see the write; the filtering is ours, not notify's. got {paths:?}"
        );
        assert!(
            affected_folders(paths.into_iter(), &root, &HashSet::new()).is_empty(),
            "but it must map to no folder, so no scan runs"
        );
    }

    /// A change under an ignored folder must map to no folder at all, the same
    /// shape as the sidecar filter above -- the scanner would no-op on it
    /// anyway, so there is nothing worth reconciling.
    #[test]
    fn a_change_under_an_ignored_folder_maps_to_no_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let ignored_dir = root.join("private");
        fs::create_dir(&ignored_dir).unwrap();
        let photo = ignored_dir.join("secret.jpg");
        fs::write(&photo, "x").unwrap();

        let mut ignored = HashSet::new();
        ignored.insert(ignored_dir);

        let folders = affected_folders(std::iter::once(photo), &root, &ignored);

        assert!(folders.is_empty(), "a change under an ignored folder must not trigger a scan");
    }

    /// A change outside the ignored folder, under the same root, must still
    /// map normally -- the filter is scoped to the ignored path, not the
    /// whole root.
    #[test]
    fn a_change_outside_the_ignored_folder_still_maps_normally() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let ignored_dir = root.join("private");
        let kept_dir = root.join("kept");
        fs::create_dir(&ignored_dir).unwrap();
        fs::create_dir(&kept_dir).unwrap();
        let photo = kept_dir.join("public.jpg");
        fs::write(&photo, "x").unwrap();

        let mut ignored = HashSet::new();
        ignored.insert(ignored_dir);

        let folders = affected_folders(std::iter::once(photo), &root, &ignored);

        assert_eq!(folders.len(), 1);
        assert!(folders.contains(&kept_dir));
    }
}
