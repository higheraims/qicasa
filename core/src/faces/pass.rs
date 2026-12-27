//! The background face pass: for each JPEG candidate under a root, read once,
//! hash if needed, decode at 640px, orient, detect, align + embed each face,
//! cluster, write a face thumbnail, and commit `faces.db`. The decode is
//! skipped when the hash is already in `face_scans` and the quality thumbnail
//! exists, which is every file after a schema wipe and rescan.
//!
//! A worker pool of `max(1, available_parallelism / 4)` threads, smaller than
//! the quality pass's pool so the UI and on-demand thumbnails stay ahead of
//! it. Each worker also runs in the idle scheduling class (see `sched.rs`).
//! [`FacesState`] is the single-run guard `lib.rs` holds in `AppState`:
//! [`start_pass`] is a no-op while a pass is already running, and
//! [`FacesState::request_stop`] ends one cleanly on app exit.
//! [`FacesState::try_reserve`] and [`release`] share the same guard with an
//! operation that isn't the pass itself but still needs exclusive access to
//! `faces.db` (`recluster_unnamed`).

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::Instant;

use sha1::{Digest, Sha1};

use crate::db::{Db, FaceCandidate};
use crate::scan_rules;
use crate::scanner::{self, ScanEmitter};
use crate::sidecar;
use crate::thumbnails;
use crate::types::{FileIngest, ThumbState};

use super::suggest::{Suggestion, SuggestionIndex};
use super::cluster::{self, Centroid};
use super::db::{FacesDb, FacesDbError, NewFace, PersonRow, MODEL_VER};
use super::engine::Engine;
use super::{merge_tags_prefer_new, persist, rotate_rect_raw_to_oriented, seed, xmp};

/// Throttle `people:changed` to at most once per this interval per pass run.
const PEOPLE_CHANGED_THROTTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Face thumbnail size: 96px square.
const FACE_THUMB_SIZE: u32 = 96;
/// Padding around the detected box before cropping the face thumbnail, as a
/// fraction of the box's own width/height on each side.
const FACE_THUMB_PADDING: f32 = 0.4;

/// Shared handle `lib.rs` keeps in `AppState`: the single-run guard, the
/// stop flag, the shared `faces.db` connection, the queue of root ids
/// waiting for the current run, and (while a pass is live) its in-memory
/// centroid list.
pub struct FacesState {
    pub faces_db: FacesDb,
    running: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Root ids waiting to be picked up by the loop `start_pass` spawned
    /// (or, if none is running, by the next call). See `start_pass`'s doc
    /// for why a request during a run is queued rather than dropped.
    pending: Mutex<VecDeque<i64>>,
    /// The live pass's centroid list, `None` when no pass is running.
    /// `name_person`/`move_face`/`ignore_faces` (the wrapper methods below)
    /// drop an entry here the moment they delete its person, so the pass
    /// stops offering a dead person as a merge target -- belt-and-braces
    /// alongside `record_scan`'s own stale-`person_id` substitution, which
    /// is what actually keeps a pass from failing outright if this misses
    /// a race.
    centroids: Mutex<Option<Arc<Mutex<Vec<Centroid>>>>>,
    /// Whether the pass is allowed to run at all (the `enabled` toggle). Set
    /// from `faces.json` at startup and by `faces_set_config`; every call
    /// site that would otherwise start a pass checks this first. Independent
    /// of `running`/`stop`: disabling stops a live pass via `request_stop`,
    /// but the flag itself is what keeps a later
    /// `add_root`/`rescan_root`/startup from starting a new one while
    /// detection is off.
    enabled: AtomicBool,
    /// Sender for the sidecar persister thread, started once by
    /// `start_persister` from `lib.rs`'s setup. `None` until then -- every
    /// wrapper method below skips persisting rather than panicking, which is
    /// also the state a bare `FacesState::new` (most tests) is in.
    persist_tx: Mutex<Option<mpsc::Sender<String>>>,
    /// The suggestion queue's centroid index (`faces::suggest`), built on
    /// first use and dropped by `invalidate_suggestions` whenever an
    /// assignment changes -- every wrapper below, the pass's throttled
    /// `people:changed`, and the `lib.rs` commands that write `faces.db`
    /// without coming through here. `accept_suggestion` updates it in place
    /// instead, so working through a page never rebuilds it.
    suggestions: Mutex<Option<SuggestionIndex>>,
    /// The last `rank` result and the threshold it was ranked at. One
    /// `people:changed` refresh asks for the queue two or three times (the
    /// sidebar total, each person's count, an open person page), and a rank
    /// costs about 110 ms on a library of tens of thousands of photos.
    /// Cleared with the index and by accept and reject.
    ranked: Mutex<Option<(f32, Vec<Suggestion>)>>,
    /// The live pass's work queue, `None` when no pass is running. Published
    /// like `centroids` so `prioritise` can move the strip the user is
    /// looking at to the front.
    queue: Mutex<Option<Arc<Mutex<VecDeque<FaceCandidate>>>>>,
    /// Folders the pass skips, with everything under them. Loaded from
    /// `scan_rules.json` at startup and changed by `set_folder_faces`; the
    /// copy on disk is `lib.rs`'s to save.
    no_faces: RwLock<HashSet<PathBuf>>,
}

impl FacesState {
    pub fn new(faces_db: FacesDb) -> Self {
        Self {
            faces_db,
            running: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            pending: Mutex::new(VecDeque::new()),
            centroids: Mutex::new(None),
            enabled: AtomicBool::new(true),
            persist_tx: Mutex::new(None),
            suggestions: Mutex::new(None),
            ranked: Mutex::new(None),
            queue: Mutex::new(None),
            no_faces: RwLock::new(HashSet::new()),
        }
    }

    /// The folders the pass skips.
    pub fn no_faces(&self) -> HashSet<PathBuf> {
        self.no_faces.read().unwrap().clone()
    }

    /// The same set as path strings, sorted, in the shape the DB queries
    /// take.
    pub fn no_faces_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> =
            self.no_faces.read().unwrap().iter().map(|p| crate::pathkey::to_key(p)).collect();
        paths.sort();
        paths
    }

    pub fn set_no_faces(&self, set: HashSet<PathBuf>) {
        *self.no_faces.write().unwrap() = set;
    }

    /// Turns detection on or off for `path` and its subfolders. Turning it
    /// off also takes that subtree's files out of a live pass's queue;
    /// files a worker already holds still finish, and the sweep at the end
    /// of the pass removes what they record.
    pub fn set_folder_faces(&self, path: &Path, enabled: bool) {
        {
            let mut set = self.no_faces.write().unwrap();
            if enabled {
                set.remove(path);
            } else {
                set.insert(path.to_path_buf());
            }
        }
        if !enabled {
            if let Some(queue) = self.queue.lock().unwrap().as_ref() {
                queue.lock().unwrap().retain(|c| !Path::new(&c.folder_path).starts_with(path));
            }
        }
    }

    /// Deletes the face data of every photo that sits only in skipped
    /// folders (`Db::hashes_only_under`) and returns how many photos' scans
    /// went. Sidecars are not touched: a name the user gave a face there
    /// stays on disk, but seeding skips these folders too, so it does not
    /// come back.
    pub fn forget_skipped(&self, db: &Db) -> rusqlite::Result<usize> {
        let paths = self.no_faces_paths();
        if paths.is_empty() {
            return Ok(0);
        }
        let hashes = db.hashes_only_under(&paths)?;
        let (removed, deleted_people) = self.faces_db.delete_scans(&hashes)?;
        for pid in deleted_people {
            self.drop_live_centroid(pid);
        }
        if removed > 0 {
            self.invalidate_suggestions();
            eprintln!("[faces] removed face data for {removed} photo(s) in folders without face detection");
        }
        Ok(removed)
    }

    /// Forgets the cached suggestion index; the next `suggestions` call
    /// rebuilds it from `faces.db`.
    pub fn invalidate_suggestions(&self) {
        *self.suggestions.lock().unwrap() = None;
        *self.ranked.lock().unwrap() = None;
    }

    /// The ranked suggestion queue at `threshold` (see `faces::suggest`),
    /// building the index if nothing is cached. Rejections are read fresh
    /// each call.
    pub fn suggestions(&self, threshold: f32) -> rusqlite::Result<Vec<Suggestion>> {
        if let Some((at, ranked)) = self.ranked.lock().unwrap().as_ref() {
            if *at == threshold {
                return Ok(ranked.clone());
            }
        }
        let mut guard = self.suggestions.lock().unwrap();
        if guard.is_none() {
            let started = Instant::now();
            let index = SuggestionIndex::build(&self.faces_db)?;
            eprintln!("[suggest] index built in {:?}", started.elapsed());
            *guard = Some(index);
        }
        let rejected = self.faces_db.rejected_suggestions()?;
        let ranked = guard.as_ref().expect("built above").rank(threshold, &rejected);
        *self.ranked.lock().unwrap() = Some((threshold, ranked.clone()));
        Ok(ranked)
    }

    /// Accepts a suggestion (`FacesDb::accept_suggestion`): the cluster's
    /// faces become confirmed faces of the person. Drops the cluster's live
    /// centroid if a pass is running (see `centroids`'s doc), keeps the
    /// suggestion index in step without a rebuild, then persists every moved
    /// hash: the faces are confirmed and named now, so the sidecars gain the
    /// name.
    pub fn accept_suggestion(&self, cluster_id: i64, person_id: i64) -> Result<PersonRow, FacesDbError> {
        let hashes: Vec<String> =
            self.faces_db.person_faces(cluster_id)?.into_iter().map(|f| f.hash).collect();
        let person = self.faces_db.accept_suggestion(cluster_id, person_id)?;
        self.drop_live_centroid(cluster_id);
        *self.ranked.lock().unwrap() = None;
        if let Some(index) = self.suggestions.lock().unwrap().as_mut() {
            index.remove_cluster(cluster_id);
            if let Ok(c) = self.faces_db.named_person_centroid(person_id) { index.set_person_centroid(person_id, c) }
        }
        for hash in hashes {
            self.enqueue_persist(hash);
        }
        Ok(person)
    }

    /// Rejects a suggestion (`FacesDb::reject_suggestion`). Nothing in the
    /// index changes: rejections are applied at `rank` time, so only the
    /// cached ranking goes.
    pub fn reject_suggestion(&self, cluster_id: i64, person_id: i64) -> rusqlite::Result<()> {
        self.faces_db.reject_suggestion(cluster_id, person_id)?;
        *self.ranked.lock().unwrap() = None;
        Ok(())
    }

    /// Starts the sidecar persister on its own thread. Called once from
    /// `lib.rs`'s setup, independent of the `enabled` toggle:
    /// naming/moving/confirming/ignoring a face already detected must keep
    /// working even while new detection is switched off.
    pub fn start_persister(&self, db: Db) {
        let tx = persist::spawn(db, self.faces_db.clone());
        *self.persist_tx.lock().unwrap() = Some(tx);
    }

    pub fn enqueue_persist(&self, hash: String) {
        if let Some(tx) = self.persist_tx.lock().unwrap().as_ref() {
            let _ = tx.send(hash);
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Sets the `enabled` toggle. Does not itself start/stop a pass --
    /// `faces_set_config` does that separately once it has decided which
    /// roots to start against.
    pub fn set_enabled(&self, v: bool) {
        self.enabled.store(v, Ordering::SeqCst);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Atomically claims `running` for an operation that isn't the pass
    /// itself (`recluster_unnamed`, which rewrites the same `faces.db` rows a
    /// live pass's in-memory centroids assume are stable): the same flag
    /// `start_pass` sets, via the same compare-and-swap primitive, so a pass
    /// and a reservation can never both believe they own the table. Returns
    /// `false` if a pass or another reservation already holds it. Pair with
    /// [`release`].
    pub fn try_reserve(&self) -> bool {
        self.running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    /// Signals a running pass to stop after its current file (app exit).
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn set_centroids(&self, centroids: Option<Arc<Mutex<Vec<Centroid>>>>) {
        *self.centroids.lock().unwrap() = centroids;
    }

    fn set_queue(&self, queue: Option<Arc<Mutex<VecDeque<FaceCandidate>>>>) {
        *self.queue.lock().unwrap() = queue;
    }

    /// Moves `candidates` to the front of the live pass's queue, keeping
    /// their order, and returns how many were placed; 0 when no pass is
    /// live. The strip on screen is what the user is about to open. A
    /// candidate that is not in the queue (already processed, or never a
    /// candidate) is pushed anyway, since `process_one` skips an
    /// already-scanned hash cheaply.
    pub fn prioritise(&self, candidates: Vec<FaceCandidate>) -> usize {
        let queue = match self.queue.lock().unwrap().as_ref() {
            Some(q) => Arc::clone(q),
            None => return 0,
        };
        let candidates: Vec<FaceCandidate> = {
            let skip = self.no_faces.read().unwrap();
            candidates.into_iter().filter(|c| !scan_rules::is_ignored(Path::new(&c.folder_path), &skip)).collect()
        };
        let wanted: HashSet<i64> = candidates.iter().map(|c| c.id).collect();
        let n = candidates.len();
        let mut q = queue.lock().unwrap();
        q.retain(|c| !wanted.contains(&c.id));
        for c in candidates.into_iter().rev() {
            q.push_front(c);
        }
        n
    }

    /// Drops the live pass's centroid entry for `person_id`, if a pass is
    /// running and has one. Dropping rather than repointing is deliberate
    /// (the centroid list is rebuilt from `faces.db` at the start of every
    /// pass anyway): the next embedding that would have joined this person
    /// just starts a new one instead, no worse than a fresh pass would do.
    fn drop_live_centroid(&self, person_id: i64) {
        if let Some(centroids) = self.centroids.lock().unwrap().as_ref() {
            centroids.lock().unwrap().retain(|c| c.person_id != person_id);
        }
    }

    /// Renames/merges a person (`FacesDb::name_person`), drops the
    /// merged-away person's live centroid if any (see `centroids`'s doc),
    /// then persists every one of the survivor's confirmed faces: a
    /// rename/merge can change the name attached to faces that were already
    /// confirmed under the old person.
    pub fn name_person(&self, person_id: i64, name: &str) -> Result<PersonRow, FacesDbError> {
        let survivor = self.faces_db.name_person(person_id, name)?;
        self.invalidate_suggestions();
        if survivor.id != person_id {
            self.drop_live_centroid(person_id);
        }
        if let Ok(faces) = self.faces_db.person_faces(survivor.id) {
            for f in faces.into_iter().filter(|f| f.confirmed) {
                self.enqueue_persist(f.hash);
            }
        }
        Ok(survivor)
    }

    /// Repoints a face (`FacesDb::move_face`), drops the vacated old person's
    /// live centroid if any (see `centroids`'s doc), then persists the face's
    /// hash.
    pub fn move_face(&self, face_id: i64, person_id: Option<i64>) -> rusqlite::Result<()> {
        let hash = self.faces_db.face_hash(face_id)?;
        if let Some(deleted) = self.faces_db.move_face(face_id, person_id)? {
            self.drop_live_centroid(deleted);
        }
        self.invalidate_suggestions();
        if let Some(hash) = hash {
            self.enqueue_persist(hash);
        }
        Ok(())
    }

    /// Names one face (`FacesDb::name_face`), drops the vacated old person's
    /// live centroid if any (see `centroids`'s doc), then persists the face's
    /// hash.
    pub fn name_face(&self, face_id: i64, name: &str) -> Result<PersonRow, FacesDbError> {
        let hash = self.faces_db.face_hash(face_id)?;
        let (person, deleted) = self.faces_db.name_face(face_id, name)?;
        if let Some(deleted) = deleted {
            self.drop_live_centroid(deleted);
        }
        self.invalidate_suggestions();
        if let Some(hash) = hash {
            self.enqueue_persist(hash);
        }
        Ok(person)
    }

    /// Confirms faces (`FacesDb::confirm_faces`), then persists their hashes.
    /// No centroid bookkeeping needed here, unlike
    /// `name_person`/`move_face`/`ignore_faces`: confirming never changes a
    /// face's `person_id`, so no live pass centroid can go stale.
    pub fn confirm_faces(&self, face_ids: &[i64]) -> rusqlite::Result<()> {
        self.faces_db.confirm_faces(face_ids)?;
        // Confirming changes a named person's anchor (confirmed faces only).
        self.invalidate_suggestions();
        for &id in face_ids {
            if let Some(hash) = self.faces_db.face_hash(id)? {
                self.enqueue_persist(hash);
            }
        }
        Ok(())
    }

    /// Ignores faces (`FacesDb::ignore_faces`), drops every vacated person's
    /// live centroid if any (see `centroids`'s doc), then persists their
    /// hashes: an ignored face's `person_id` is cleared, so it drops out of
    /// its old sidecar tag list.
    pub fn ignore_faces(&self, face_ids: &[i64]) -> rusqlite::Result<()> {
        let mut hashes = Vec::with_capacity(face_ids.len());
        for &id in face_ids {
            if let Some(hash) = self.faces_db.face_hash(id)? {
                hashes.push(hash);
            }
        }
        for deleted in self.faces_db.ignore_faces(face_ids)? {
            self.drop_live_centroid(deleted);
        }
        self.invalidate_suggestions();
        for hash in hashes {
            self.enqueue_persist(hash);
        }
        Ok(())
    }

    /// Deletes a person (`FacesDb::delete_person`), drops the deleted
    /// person's live centroid if any (see `centroids`'s doc), then persists
    /// every affected hash: the faces are unconfirmed and unnamed now, so the
    /// persister's own `confirmed_named_tags` query drops their sidecar tags
    /// without any special-casing here.
    pub fn delete_person(&self, person_id: i64) -> rusqlite::Result<i64> {
        let hashes: Vec<String> =
            self.faces_db.person_faces(person_id)?.into_iter().map(|f| f.hash).collect();
        let new_person = self.faces_db.delete_person(person_id)?;
        self.drop_live_centroid(person_id);
        self.invalidate_suggestions();
        for hash in hashes {
            self.enqueue_persist(hash);
        }
        Ok(new_person)
    }

    /// Merges two people (`FacesDb::merge_people`), drops the merged-away
    /// source's live centroid if any (see `centroids`'s doc), then persists
    /// every one of the survivor's confirmed faces: a merge can change the
    /// name attached to faces that were already confirmed under the source.
    pub fn merge_people(&self, source_id: i64, target_id: i64) -> Result<PersonRow, FacesDbError> {
        let target = self.faces_db.merge_people(source_id, target_id)?;
        self.drop_live_centroid(source_id);
        self.invalidate_suggestions();
        if let Ok(faces) = self.faces_db.person_faces(target.id) {
            for f in faces.into_iter().filter(|f| f.confirmed) {
                self.enqueue_persist(f.hash);
            }
        }
        Ok(target)
    }

    /// Pops the next queued root id, or -- if the queue is empty -- clears
    /// `running` and returns `None`. The pop-or-clear happens under
    /// `pending`'s lock so a `start_pass` call that lands at exactly this
    /// moment either wins the race and gets its id popped immediately by this
    /// same loop, or loses it and finds `running` already false, in which
    /// case its own `swap` spawns a fresh loop. Either way no id is dropped
    /// ("guarded so only one pass runs at a time").
    fn next_or_finish(&self) -> Option<i64> {
        let mut pending = self.pending.lock().unwrap();
        match pending.pop_front() {
            Some(id) => Some(id),
            None => {
                self.running.store(false, Ordering::SeqCst);
                None
            }
        }
    }
}

/// Starts (or extends) the face pass over `root_ids`. Root ids are pushed
/// onto `state`'s pending queue (deduplicated against what's already queued);
/// if no pass is currently running, this spawns the thread that drains it,
/// one root at a time, via `FacesState::next_or_finish`. If one is already
/// running, this is a no-op beyond the enqueue -- the running loop picks the
/// new ids up itself, so a second root's request is never dropped just
/// because the first is still going (the pass is guarded so only one runs at
/// a time). Each root's candidates are queried and processed independently,
/// so one root's progress events never mix with another's.
pub fn start_pass<E: ScanEmitter>(state: &Arc<FacesState>, db: Db, cache_dir: PathBuf, emitter: E, root_ids: Vec<i64>) {
    if root_ids.is_empty() {
        return;
    }
    {
        let mut pending = state.pending.lock().unwrap();
        for id in root_ids {
            if !pending.contains(&id) {
                pending.push_back(id);
            }
        }
    }
    if state.running.swap(true, Ordering::SeqCst) {
        return; // a loop is already draining `pending`
    }
    spawn_drain_loop(state, db, cache_dir, emitter);
}

/// Releases a reservation taken by [`FacesState::try_reserve`]. If a
/// `start_pass` call queued root ids while the reservation was held (it
/// enqueues but never spawns a loop while `running` is already true, trusting
/// whoever holds it to drain `pending`), this spawns the drain loop itself
/// with the caller's `db`/`cache_dir`/`emitter`, the same three
/// `start_pass` needs and `release` has no other way to get; otherwise this
/// just clears `running`. The pending check and the running-clear-or-spawn
/// decision happen under `pending`'s lock together, the same discipline
/// `FacesState::next_or_finish` uses, so a `start_pass` call landing at
/// exactly this moment can't slip an id past both this and that loop.
pub fn release<E: ScanEmitter>(state: &Arc<FacesState>, db: Db, cache_dir: PathBuf, emitter: E) {
    {
        let pending = state.pending.lock().unwrap();
        if pending.is_empty() {
            state.running.store(false, Ordering::SeqCst);
            return;
        }
    }
    spawn_drain_loop(state, db, cache_dir, emitter);
}

/// Spawns the thread that drains `state`'s pending queue one root at a time
/// via `FacesState::next_or_finish`, until the queue is empty. Shared tail of
/// [`start_pass`] and [`release`] -- both reach this only once they've
/// decided a loop needs to exist and `running` is already `true`.
fn spawn_drain_loop<E: ScanEmitter>(state: &Arc<FacesState>, db: Db, cache_dir: PathBuf, emitter: E) {
    state.stop.store(false, Ordering::SeqCst);

    let state = Arc::clone(state);
    std::thread::spawn(move || loop {
        if state.stop.load(Ordering::SeqCst) {
            state.running.store(false, Ordering::SeqCst);
            break;
        }
        let root_id = match state.next_or_finish() {
            Some(id) => id,
            None => break,
        };
        run_pass(&db, &emitter, root_id, &state, &cache_dir);
    });
}

fn run_pass<E: ScanEmitter>(db: &Db, emitter: &E, root_id: i64, state: &Arc<FacesState>, cache_dir: &Path) {
    let faces_db = &state.faces_db;
    let candidates = match db.list_face_candidates(root_id, &state.no_faces_paths()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[faces] list_face_candidates error: {e}");
            return;
        }
    };
    let scanned = match faces_db.scanned_hashes(MODEL_VER) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[faces] scanned_hashes error: {e}");
            return;
        }
    };
    // A file with a known hash already scanned at this model_ver is done;
    // an unhashed file is always a candidate (its hash is discovered inside
    // the worker, same as scanner::ingest_worker).
    let pending: Vec<FaceCandidate> = candidates
        .into_iter()
        .filter(|c| c.hash.as_deref().map(|h| !scanned.contains(h)).unwrap_or(true))
        .collect();

    let total = pending.len();
    if total == 0 {
        if matches!(state.forget_skipped(db), Ok(n) if n > 0) {
            emitter.emit_people_changed();
        }
        emitter.emit_progress(root_id, "faces", 0, 0);
        return;
    }
    eprintln!("[faces] pass: {total} candidate(s) for root {root_id}");

    let queue = Arc::new(Mutex::new(VecDeque::from(pending)));
    state.set_queue(Some(Arc::clone(&queue)));

    // In-memory centroids, one per person, re-derived from every non-ignored
    // face's stored embedding so the pass is reproducible from faces.db alone
    // rather than trusting a cached mean.
    let person_embeddings = match faces_db.person_embeddings() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[faces] person_embeddings error: {e}");
            return;
        }
    };
    let mut centroids: Vec<Centroid> = Vec::with_capacity(person_embeddings.len());
    for (person_id, embeddings) in person_embeddings {
        let mut iter = embeddings.into_iter();
        if let Some(first) = iter.next() {
            let mut c = Centroid::new(person_id, first);
            for e in iter {
                c.add(&e);
            }
            centroids.push(c);
        }
    }
    let centroids = Arc::new(Mutex::new(centroids));
    // Published so `FacesState::drop_live_centroid` (name_person/move_face/
    // ignore_faces) can reach in while this pass is running; cleared again
    // once every worker below has joined.
    state.set_centroids(Some(Arc::clone(&centroids)));

    // Per-run claim on a hash, so two candidates that turn out to share
    // content (a file with `hash IS NULL` is only known to be a duplicate
    // once some worker has read and hashed it) don't both detect and
    // `record_scan` the same hash. See `process_one`.
    let inflight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

    let n_workers = std::thread::available_parallelism()
        .map(|n| (n.get() / 4).max(1))
        .unwrap_or(1);

    let done = Arc::new(Mutex::new(0usize));
    let last_people_emit = Arc::new(Mutex::new(Instant::now() - PEOPLE_CHANGED_THROTTLE));
    let last_progress_emit = Arc::new(Mutex::new(Instant::now()));
    // Set when a call recorded faces (or failed part-way), cleared when
    // `people:changed` goes out for it.
    let dirty = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::new();
    for _ in 0..n_workers {
        let queue = Arc::clone(&queue);
        let db = db.clone();
        let faces_db = faces_db.clone();
        let emitter = emitter.clone();
        let cache_dir = cache_dir.to_owned();
        let centroids = Arc::clone(&centroids);
        let inflight = Arc::clone(&inflight);
        let done = Arc::clone(&done);
        let last_people_emit = Arc::clone(&last_people_emit);
        let last_progress_emit = Arc::clone(&last_progress_emit);
        let dirty = Arc::clone(&dirty);
        let stop = Arc::clone(&state.stop);
        let state = Arc::clone(state);
        handles.push(std::thread::spawn(move || {
            worker(queue, db, faces_db, cache_dir, emitter, root_id, total, centroids, inflight, done, last_people_emit, last_progress_emit, dirty, stop, state);
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    state.set_centroids(None);
    state.set_queue(None);
    state.invalidate_suggestions();
    // Catches what a worker recorded in a folder switched off mid-pass, and
    // photos in skipped folders that a schema wipe left unhashed until now.
    match state.forget_skipped(db) {
        Ok(n) if n > 0 => dirty.store(true, Ordering::SeqCst),
        Ok(_) => {}
        Err(e) => eprintln!("[faces] forget_skipped error: {e}"),
    }
    if dirty.load(Ordering::SeqCst) {
        // Faces recorded after the last throttled tick still reach the sidebar.
        emitter.emit_people_changed();
    }
    emitter.emit_progress(root_id, "faces", total, total);
}

#[allow(clippy::too_many_arguments)]
fn worker<E: ScanEmitter>(
    queue: Arc<Mutex<VecDeque<FaceCandidate>>>,
    db: Db,
    faces_db: FacesDb,
    cache_dir: PathBuf,
    emitter: E,
    root_id: i64,
    total: usize,
    centroids: Arc<Mutex<Vec<Centroid>>>,
    inflight: Arc<Mutex<HashSet<String>>>,
    done: Arc<Mutex<usize>>,
    last_people_emit: Arc<Mutex<Instant>>,
    last_progress_emit: Arc<Mutex<Instant>>,
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    state: Arc<FacesState>,
) {
    // Idle class: the UI takes priority over this pool.
    crate::sched::set_idle_priority();
    // One Engine (and so one ort Session per model) per worker thread --
    // never shared -- per engine.rs's doc comment.
    let mut engine = match Engine::load() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("[faces] engine load error, worker exiting: {e}");
            return;
        }
    };

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let candidate = {
            let mut q = queue.lock().unwrap();
            q.pop_front()
        };
        let candidate = match candidate {
            Some(c) => c,
            None => break,
        };

        match process_one(&candidate, &db, &faces_db, &cache_dir, &mut engine, &centroids, &inflight) {
            Ok(true) => dirty.store(true, Ordering::SeqCst),
            Ok(false) => {}
            Err(e) => {
                eprintln!("[faces] {}: {e}", candidate.name);
                // A `create_person` may have landed before the failure, so
                // treat the people list as touched.
                dirty.store(true, Ordering::SeqCst);
            }
        }

        let d = {
            let mut c = done.lock().unwrap();
            *c += 1;
            *c
        };
        // Same cadence as the scanner's passes; the final count is never
        // swallowed.
        let emit_progress = d == total || {
            let mut last = last_progress_emit.lock().unwrap();
            let due = last.elapsed() >= scanner::PROGRESS_THROTTLE;
            if due {
                *last = Instant::now();
            }
            due
        };
        if emit_progress {
            emitter.emit_progress(root_id, "faces", d, total);
        }

        // Throttled at most once per PEOPLE_CHANGED_THROTTLE, and only when a
        // call since the last emit recorded faces. Every emit costs the UI a
        // suggestion-index rebuild over every stored embedding plus a full
        // people-list fetch, and on a freshly added root the pass spends most
        // of an hour hashing files whose faces are already recorded, where
        // nothing changes.
        let mut last = last_people_emit.lock().unwrap();
        if last.elapsed() >= PEOPLE_CHANGED_THROTTLE && dirty.swap(false, Ordering::SeqCst) {
            // New clusters and grown ones since the last tick: the
            // suggestion index is stale on the same cadence the UI refetches.
            state.invalidate_suggestions();
            emitter.emit_people_changed();
            *last = Instant::now();
        }
    }
}

/// Claims `hash` for detection in `inflight`, returning whether the claim was
/// won. A hash already present is being worked on by another worker right now
/// (the duplicate-content race -- see `process_one`).
fn try_claim(inflight: &Mutex<HashSet<String>>, hash: &str) -> bool {
    inflight.lock().unwrap().insert(hash.to_string())
}

fn release_claim(inflight: &Mutex<HashSet<String>>, hash: &str) {
    inflight.lock().unwrap().remove(hash);
}

/// Releases an [`try_claim`]'d hash on drop, so every return path out of
/// `process_one` -- success, a detect/embed error, or an early "someone
/// else already finished this" skip -- frees it up rather than leaving a
/// duplicate candidate stuck for the rest of the run.
struct ClaimGuard<'a> {
    inflight: &'a Mutex<HashSet<String>>,
    hash: String,
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        release_claim(self.inflight, &self.hash);
    }
}

/// Decodes a candidate at 640px on the long edge.
///
/// Same two-step decode the quality pass uses
/// (`scanner::generate_thumbnail`): turbojpeg first for the DCT-scaled fast
/// path, then the image crate for whatever turbojpeg rejects. libjpeg-turbo
/// refuses a file over damage the image crate reads straight through, and
/// Picasa's own re-saves trip it often: "138 extraneous bytes before marker
/// 0xd9", "bad ICC marker", "premature end of data segment" were all seen in
/// practice. Every such photo already had a thumbnail (the quality pass has
/// this fallback) and silently never got a face. A Camera RAW is decoded
/// through its embedded JPEG preview. A HEIC is decoded by its own decoder,
/// already upright.
fn decode_at_640(bytes: &[u8], name: &str) -> Result<image::DynamicImage, String> {
    thumbnails::decode_source(bytes, thumbnails::ext_of(name), Some(640))
        .map_err(|e| format!("decode failed: {e}"))
}

/// Processes one candidate. Returns `true` when the call changed what the
/// People sidebar shows, i.e. it recorded a scan with at least one face, and
/// `false` when it recorded none or skipped (lost claim, already scanned).
/// The decode is lazy: a file whose hash is already scanned and whose quality
/// thumbnail exists is skipped without decoding.
fn process_one(
    candidate: &FaceCandidate,
    db: &Db,
    faces_db: &FacesDb,
    cache_dir: &Path,
    engine: &mut Engine,
    centroids: &Mutex<Vec<Centroid>>,
    inflight: &Mutex<HashSet<String>>,
) -> Result<bool, String> {
    let file_path = PathBuf::from(&candidate.folder_path).join(&candidate.name);
    // The candidate is a snapshot from pass start. The viewer may have hashed
    // the file since (on-the-spot hash, `face_files`), so ask the library for
    // the current hash rather than hashing twice.
    let known_hash: Option<String> = match &candidate.hash {
        Some(h) => Some(h.clone()),
        None => db.get_file_thumb_info(candidate.id).ok().flatten().and_then(|(h, _)| h),
    };
    let bytes = std::fs::read(&file_path).map_err(|e| format!("read: {e}"))?;

    // The decode is the dominant per-file cost, so it is deferred until it is
    // needed: the hash comes from the bytes, and a file whose scan is already
    // recorded and whose quality thumbnail already exists never decodes.
    let mut decoded: Option<image::DynamicImage> = None;

    let (hash, orientation) = match &known_hash {
        Some(h) => (h.clone(), candidate.orientation),
        None => {
            // Unhashed: this file predates any pass touching it, or the
            // library DB was rebuilt after a schema bump (the hash-keyed
            // `faces.db` and thumbnail cache survive that). Hash it, parse
            // EXIF, and finish the quality pass's job for it too. Done
            // unconditionally, before the in-flight claim below, so this
            // file's own row stops being a candidate even if detection ends
            // up skipped as a duplicate.
            let mut hasher = Sha1::new();
            hasher.update(&bytes);
            let hash = format!("{:x}", hasher.finalize());

            let meta = scanner::exif_meta_for(&bytes, thumbnails::ext_of(&candidate.name));
            let (taken_at, orientation, width, height) = (meta.taken_at, meta.orientation, meta.width, meta.height);
            let (lat, lon) = meta.gps.map(|(a, b)| (Some(a), Some(b))).unwrap_or((None, None));
            let keywords = meta.keywords;
            let cache_path = thumbnails::cache_path(cache_dir, &hash, scanner::THUMB_SIZE);
            let thumb_state = if cache_path.exists() {
                ThumbState::Generated
            } else {
                let img = decode_at_640(&bytes, &candidate.name)?;
                let oriented_for_thumb = thumbnails::apply_orientation(img.clone(), orientation);
                let state = write_quality_thumb(&oriented_for_thumb, &hash, cache_dir);
                decoded = Some(img);
                state
            };
            let ingest = FileIngest { duration_ms: None, id: candidate.id, hash: hash.clone(), taken_at, width, height, orientation, lat, lon, keywords, thumb_state };
            if let Err(e) = db.update_file_ingest(ingest) {
                eprintln!("[faces] update_file_ingest error for {}: {e}", file_path.display());
            }
            (hash, orientation)
        }
    };

    // Two candidates can share content: a duplicate file, or two files
    // that both had `hash IS NULL` before this run and turn out identical
    // once hashed above. Claim the hash so only one worker detects+records
    // it; a lost claim, or a hash some other candidate already finished
    // recording, skips detection but the ingest update above still ran.
    if !try_claim(inflight, &hash) {
        return Ok(false);
    }
    let _claim_guard = ClaimGuard { inflight, hash: hash.clone() };
    if faces_db.is_scanned(&hash, MODEL_VER).map_err(|e| format!("is_scanned: {e}"))? {
        if let Err(e) = faces_db.touch_scan_path(&hash, &crate::pathkey::to_key(&file_path)) {
            eprintln!("[faces] touch_scan_path error: {e}");
        }
        return Ok(false);
    }

    let img = match decoded.take() {
        Some(d) => d,
        None => decode_at_640(&bytes, &candidate.name)?,
    };
    let oriented = thumbnails::apply_orientation(img, orientation).to_rgb8();
    let (width, height) = (oriented.width() as i64, oriented.height() as i64);

    let detections = engine.detect(&oriented).map_err(|e| format!("detect: {e}"))?;

    let mut new_faces = Vec::with_capacity(detections.len());
    for det in &detections {
        // Detection kps are normalised (engine.rs); embed() wants pixel
        // coordinates in the same image they were detected against.
        let mut px_kps = det.kps;
        for p in px_kps.iter_mut() {
            p[0] *= oriented.width() as f32;
            p[1] *= oriented.height() as f32;
        }
        let embedding = engine.embed(&oriented, &px_kps).map_err(|e| format!("embed: {e}"))?;

        let person_id = {
            let mut centroids = centroids.lock().unwrap();
            let person_id = match cluster::assign(&centroids, &embedding) {
                cluster::Assignment::Joined { person_id } => person_id,
                cluster::Assignment::NewPerson => {
                    faces_db.create_person().map_err(|e| format!("create_person: {e}"))?
                }
            };
            match centroids.iter_mut().find(|c| c.person_id == person_id) {
                Some(c) => c.add(&embedding),
                None => centroids.push(Centroid::new(person_id, embedding)),
            }
            person_id
        };

        new_faces.push(NewFace { rect: det.rect, score: det.score, kps: det.kps, embedding, person_id });
    }

    let result = faces_db
        .record_scan(&hash, MODEL_VER, width, height, &new_faces)
        .map_err(|e| format!("record_scan: {e}"))?;
    // Remember where this hash was read, so a later library wipe can still
    // locate the file from a face tile.
    if let Err(e) = faces_db.touch_scan_path(&hash, &crate::pathkey::to_key(&file_path)) {
        eprintln!("[faces] touch_scan_path error: {e}");
    }

    // A face's assigned person was deleted (name_person merge / move_face /
    // ignore_faces) between this worker reading `centroids` and this
    // `record_scan` call; `record_scan` already substituted a fresh person
    // for the DB row, so repoint the same entry in this run's in-memory
    // centroids to match, or a later face in this run would keep offering
    // the dead id as a join target.
    if !result.substitutions.is_empty() {
        let mut centroids = centroids.lock().unwrap();
        for (&old_id, &new_id) in &result.substitutions {
            if let Some(c) = centroids.iter_mut().find(|c| c.person_id == old_id) {
                c.person_id = new_id;
            }
        }
    }

    for (face_id, det) in result.face_ids.iter().zip(detections.iter()) {
        write_face_thumb(&oriented, det.rect, *face_id, cache_dir);
    }

    // This file's own embedded XMP can carry face regions Picasa wrote
    // directly into the JPEG, a later generation of the same data as a
    // `.picasa.ini` `faces=` line. `bytes` is already in memory, so this
    // costs one more parse, not one more read, and a candidate that reached
    // here without being a JPEG at all (a PNG under a `.jpg` name, decoded by
    // the fallback above) scans no markers and returns no regions. Merged
    // into the sidecar entry under `write_lock` -- get-or-create like the
    // Picasa importer's own sidecar entry, so a file with no prior entry
    // still ends up with a hash -- and only saved if the merge actually
    // changed anything. The lock is scoped to this block alone; it's released
    // well before the seeding read below.
    let folder_dir = PathBuf::from(&candidate.folder_path);
    let xmp_regions = xmp::regions_from_jpeg(&bytes);
    if !xmp_regions.is_empty() {
        let xmp_tags: Vec<sidecar::FaceTag> = xmp_regions
            .into_iter()
            .map(|r| sidecar::FaceTag { rect: rotate_rect_raw_to_oriented(r.rect, orientation), name: r.name })
            .collect();

        let _sidecar_lock = sidecar::write_lock();
        match sidecar::load(&folder_dir) {
            Ok(sf) => {
                let mut sf = sf.unwrap_or_else(sidecar::SidecarFile::new);
                let entry = sf.files.entry(candidate.name.clone()).or_default();
                entry.hash = hash.clone();
                let existing = entry.faces.get_or_insert_with(Vec::new);
                let merge = merge_tags_prefer_new(existing, xmp_tags);
                if merge.added + merge.renamed > 0 {
                    if let Err(e) = sidecar::save(&folder_dir, &sf) {
                        eprintln!("[faces] xmp sidecar save error for {}: {e}", file_path.display());
                    }
                }
            }
            Err(e) => eprintln!("[faces] xmp sidecar load error for {}: {e}", file_path.display()),
        }
    }

    // If this file's own sidecar entry now carries named face tags -- from
    // the XMP merge just above, an earlier Picasa import, or a fresh machine
    // re-detecting against sidecars an earlier machine wrote -- seed them
    // onto what was just detected. Read fresh here rather than reusing the
    // XMP block's `sf`, so this sees the merge's own save (when it ran) and
    // behaves identically whether or not this file had any XMP regions at
    // all.
    if let Ok(Some(sf)) = sidecar::load(&folder_dir) {
        if let Some(tags) = sf.files.get(&candidate.name).and_then(|e| e.faces.as_ref()).filter(|t| !t.is_empty()) {
            // A tag no detection takes becomes a manual face; `oriented` and
            // the engine are right here, so it gets a real embedding.
            let mut embed = |kps: &[[f32; 2]; 5]| seed::embed_in(engine, &oriented, kps);
            match seed::apply_tags(&hash, tags, faces_db, Some(&mut embed)) {
                Ok(outcome) => {
                    for m in &outcome.manual {
                        write_face_thumb(&oriented, m.rect, m.face_id, cache_dir);
                    }
                }
                Err(e) => eprintln!("[faces] apply_tags error for {}: {e}", file_path.display()),
            }
        }
    }

    Ok(!new_faces.is_empty())
}

/// Finishes the quality pass's job for a file discovered unhashed: the same
/// post-decode steps `scanner::generate_thumbnail` runs, reusing the decode
/// already in hand instead of paying for a second one.
fn write_quality_thumb(oriented: &image::DynamicImage, hash: &str, cache_dir: &Path) -> ThumbState {
    let cache_path = thumbnails::cache_path(cache_dir, hash, scanner::THUMB_SIZE);
    if cache_path.exists() {
        return ThumbState::Generated;
    }
    match thumbnails::encode_thumbnail(oriented, scanner::THUMB_SIZE) {
        Ok(bytes) => match thumbnails::write_cache(&cache_path, &bytes) {
            Ok(_) => ThumbState::Generated,
            Err(e) => {
                eprintln!("[faces] quality thumb write error for {hash}: {e}");
                ThumbState::None
            }
        },
        Err(e) => {
            eprintln!("[faces] quality thumb encode error for {hash}: {e}");
            ThumbState::None
        }
    }
}

/// Crops a face thumbnail from the detection-time decode: the box expanded
/// by `FACE_THUMB_PADDING` on each side, squared on the longer dimension so
/// the resize to `FACE_THUMB_SIZE` isn't stretched, clamped to the image
/// bounds.
fn crop_face_thumb(img: &image::RgbImage, rect: [f32; 4]) -> image::RgbImage {
    let (img_w, img_h) = (img.width() as f32, img.height() as f32);
    let (l, t, r, b) = (rect[0] * img_w, rect[1] * img_h, rect[2] * img_w, rect[3] * img_h);
    let (bw, bh) = ((r - l).max(1.0), (b - t).max(1.0));
    let cx = (l + r) / 2.0;
    let cy = (t + b) / 2.0;
    let side = (bw * (1.0 + 2.0 * FACE_THUMB_PADDING)).max(bh * (1.0 + 2.0 * FACE_THUMB_PADDING));
    let half = side / 2.0;

    let x0 = (cx - half).max(0.0).round() as u32;
    let y0 = (cy - half).max(0.0).round() as u32;
    let x1 = ((cx + half).min(img_w).round() as u32).max(x0 + 1).min(img.width());
    let y1 = ((cy + half).min(img_h).round() as u32).max(y0 + 1).min(img.height());

    image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image()
}

pub fn write_face_thumb(img: &image::RgbImage, rect: [f32; 4], face_id: i64, cache_dir: &Path) {
    let crop = crop_face_thumb(img, rect);
    let dyn_img = image::DynamicImage::ImageRgb8(crop);
    let resized = match thumbnails::resize_rgb(&dyn_img, FACE_THUMB_SIZE) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[faces] face thumb resize error for face {face_id}: {e}");
            return;
        }
    };
    let bytes = match thumbnails::encode_jpeg(&resized) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[faces] face thumb encode error for face {face_id}: {e}");
            return;
        }
    };
    let path = thumbnails::face_thumb_path(cache_dir, face_id);
    if let Err(e) = thumbnails::write_cache(&path, &bytes) {
        eprintln!("[faces] face thumb write error for face {face_id}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: i64) -> FaceCandidate {
        FaceCandidate {
            id,
            folder_id: 1,
            folder_path: "/mnt/a".into(),
            name: "x.jpg".into(),
            hash: None,
            orientation: None,
        }
    }

    fn face_at(person_id: i64, e: [f32; 128]) -> NewFace {
        NewFace { rect: [0.1, 0.1, 0.5, 0.5], score: 0.9, kps: [[0.2, 0.2]; 5], embedding: e, person_id }
    }

    /// The ranked queue is cached, and a reject must not leave the rejected
    /// cluster in that cache.
    #[test]
    fn reject_clears_the_cached_ranking() {
        let state = FacesState::new(FacesDb::open_in_memory().unwrap());
        let mut e = [0f32; 128];
        e[0] = 1.0;
        let person = state.faces_db.create_person().unwrap();
        state.faces_db.record_scan("h1", MODEL_VER, 1, 1, &[face_at(person, e)]).unwrap();
        state.faces_db.name_person(person, "user_a").unwrap();
        let cluster = state.faces_db.create_person().unwrap();
        state.faces_db.record_scan("h2", MODEL_VER, 1, 1, &[face_at(cluster, e)]).unwrap();

        let first = state.suggestions(0.45).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].cluster_id, first[0].person_id), (cluster, person));
        assert_eq!(state.suggestions(0.45).unwrap(), first, "served from the cache");

        state.reject_suggestion(cluster, person).unwrap();
        assert!(state.suggestions(0.45).unwrap().is_empty());
    }

    #[test]
    fn prioritise_moves_candidates_to_the_front_in_order() {
        let state = FacesState::new(FacesDb::open_in_memory().unwrap());
        assert_eq!(state.prioritise(vec![candidate(3)]), 0, "no live pass");

        let queue = Arc::new(Mutex::new(VecDeque::from(vec![candidate(1), candidate(2), candidate(3)])));
        state.set_queue(Some(Arc::clone(&queue)));
        assert_eq!(state.prioritise(vec![candidate(3), candidate(9)]), 2);
        let ids: Vec<i64> = queue.lock().unwrap().iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![3, 9, 1, 2]);

        state.set_queue(None);
        assert_eq!(state.prioritise(vec![candidate(1)]), 0);
    }

    #[test]
    fn crop_face_thumb_stays_within_image_bounds() {
        let img = image::RgbImage::from_pixel(200, 150, image::Rgb([10, 20, 30]));
        // A box right at the top-left corner: padding would push the crop
        // past (0, 0) without clamping.
        let rect = [0.0, 0.0, 0.1, 0.1];
        let crop = crop_face_thumb(&img, rect);
        assert!(crop.width() > 0 && crop.height() > 0);
        assert!(crop.width() <= 200 && crop.height() <= 150);
    }

    #[test]
    fn crop_face_thumb_is_roughly_square_away_from_edges() {
        let img = image::RgbImage::from_pixel(1000, 1000, image::Rgb([0, 0, 0]));
        let rect = [0.4, 0.45, 0.6, 0.55]; // 200x100px box, centred
        let crop = crop_face_thumb(&img, rect);
        let diff = (crop.width() as i64 - crop.height() as i64).abs();
        assert!(diff <= 1, "expected a near-square crop, got {}x{}", crop.width(), crop.height());
    }

    #[test]
    fn try_claim_is_exclusive_until_released() {
        let inflight: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
        assert!(try_claim(&inflight, "abc"));
        assert!(!try_claim(&inflight, "abc"), "a second claim on the same hash must lose");
        assert!(try_claim(&inflight, "def"), "a different hash is unaffected");
        release_claim(&inflight, "abc");
        assert!(try_claim(&inflight, "abc"), "a released hash is claimable again");
    }

    #[test]
    fn next_or_finish_clears_running_only_once_the_queue_is_empty() {
        let state = FacesState::new(FacesDb::open_in_memory().unwrap());
        state.running.store(true, Ordering::SeqCst);
        state.pending.lock().unwrap().push_back(10);
        state.pending.lock().unwrap().push_back(20);

        assert_eq!(state.next_or_finish(), Some(10));
        assert!(state.is_running(), "items remain, running must stay true");
        assert_eq!(state.next_or_finish(), Some(20));
        assert_eq!(state.next_or_finish(), None);
        assert!(!state.is_running(), "queue drained, running must clear");
    }

    #[derive(Clone)]
    struct RootLoggingEmitter(Arc<Mutex<Vec<i64>>>);

    impl ScanEmitter for RootLoggingEmitter {
        fn emit_progress(&self, root_id: i64, _phase: &'static str, _done: usize, _total: usize) {
            self.0.lock().unwrap().push(root_id);
        }
        fn emit_folder_changed(&self, _folder_id: i64) {}
    }

    #[test]
    fn start_pass_queues_a_second_root_while_the_first_runs_and_drains_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::db::Db::open(&dir.path().join("lib.db")).unwrap();
        let state = Arc::new(FacesState::new(FacesDb::open_in_memory().unwrap()));
        let log: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        let emitter = RootLoggingEmitter(Arc::clone(&log));

        // Neither root has any files, so `run_pass` takes the `total == 0`
        // fast path and returns without spawning workers or loading the
        // detection engine -- this test is about the queue, not detection.
        start_pass(&state, db.clone(), dir.path().to_path_buf(), emitter.clone(), vec![1]);
        // Enqueued right behind it, with no synchronisation forcing an
        // order: this can land while the spawned loop is still draining
        // root 1, or just after it finished and cleared `running`. Either
        // way `start_pass`'s contract is that root 2 is never lost.
        start_pass(&state, db.clone(), dir.path().to_path_buf(), emitter.clone(), vec![2]);

        for _ in 0..200 {
            if !state.is_running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!state.is_running(), "pass should have finished draining both roots");
        let seen = log.lock().unwrap().clone();
        assert!(seen.contains(&1), "root 1's progress should have been emitted");
        assert!(seen.contains(&2), "root 2's progress should have been emitted, not dropped");
    }

    /// `recluster_unnamed`'s reservation: a `start_pass` call landing while
    /// `try_reserve` holds the flag only enqueues -- it must not see `running
    /// == false` and spawn its own loop, since that would race the
    /// reservation holder over `faces.db`. `release` is what has to notice
    /// the queued root and drain it.
    #[test]
    fn try_reserve_blocks_start_pass_and_release_drains_what_queued() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::db::Db::open(&dir.path().join("lib.db")).unwrap();
        let state = Arc::new(FacesState::new(FacesDb::open_in_memory().unwrap()));
        let log: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        let emitter = RootLoggingEmitter(Arc::clone(&log));

        assert!(state.try_reserve(), "nothing else holds the flag yet");
        assert!(!state.try_reserve(), "a second reservation must fail while the first is held");

        start_pass(&state, db.clone(), dir.path().to_path_buf(), emitter.clone(), vec![7]);
        assert!(state.is_running(), "still reserved -- start_pass must not have spawned its own loop");

        release(&state, db, dir.path().to_path_buf(), emitter);

        for _ in 0..200 {
            if !state.is_running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!state.is_running(), "release should have drained the queued root and finished");
        assert!(
            log.lock().unwrap().contains(&7),
            "the root queued during the reservation must not be dropped"
        );
    }
}
