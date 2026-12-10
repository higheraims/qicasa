//! Thumbnails: cache-file decode workers, the texture cache, and the requests
//! that ask core to generate thumbnails that do not exist yet.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, TextureHandle};
use qicasa_core::api;
use qicasa_core::scanner::THUMB_SIZE;
use qicasa_core::thumbnails;
use qicasa_core::types::{FileRow, ThumbState};

use crate::library::Library;

/// Upper bound on uploaded thumbnails; the least recently drawn go first.
const MAX_TEXTURES: usize = 1500;

/// Where a decode job gets its pixels.
enum Source {
    /// Cache files to try in order; the first that decodes wins.
    Files(Vec<PathBuf>),
    /// Anything else that yields an image on a worker thread (a map tile fetched through core).
    Fetch(Arc<dyn Fn() -> Option<egui::ColorImage> + Send + Sync>),
}

pub struct Job {
    pub id: i64,
    source: Source,
}

impl Job {
    /// A job whose image comes from `fetch`, run on a decode worker. `id` must come from its own
    /// key space (see `tile_key`).
    pub fn fetch(id: i64, fetch: Arc<dyn Fn() -> Option<egui::ColorImage> + Send + Sync>) -> Job {
        Job { id, source: Source::Fetch(fetch) }
    }
}

#[derive(Default)]
struct Queue {
    /// A stack: the UI refills it every frame with what is on screen, top of
    /// the screen last so it is popped first. Scrolled-past work just vanishes.
    jobs: Vec<Job>,
    decoding: HashSet<i64>,
}

struct Workers {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    results: mpsc::Receiver<(i64, Option<egui::ColorImage>)>,
}

fn spawn_workers(ctx: egui::Context, threads: Option<usize>) -> Workers {
    let queue: Arc<(Mutex<Queue>, Condvar)> = Arc::default();
    let (tx, results) = mpsc::channel();
    let n = threads.unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8));
    for _ in 0..n {
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || loop {
            let job = {
                let (lock, cv) = &*queue;
                let mut q = lock.lock().unwrap();
                loop {
                    if let Some(job) = q.jobs.pop() {
                        q.decoding.insert(job.id);
                        break job;
                    }
                    q = cv.wait(q).unwrap();
                }
            };
            let image = match &job.source {
                Source::Files(paths) => paths.iter().find_map(|p| decode(p)),
                Source::Fetch(fetch) => fetch(),
            };
            if tx.send((job.id, image)).is_err() {
                return;
            }
            ctx.request_repaint();
        });
    }
    Workers { queue, results }
}

fn decode(path: &Path) -> Option<egui::ColorImage> {
    let bytes = std::fs::read(path).ok()?;
    decode_bytes(&bytes)
}

/// Decode an encoded image (a cache file or a tile) to RGBA.
pub fn decode_bytes(bytes: &[u8]) -> Option<egui::ColorImage> {
    let rgba = image::load_from_memory(bytes).ok()?.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// Which cached thumbnail to show, plus the plain render and quick thumbnail as fallbacks.
fn thumb_paths(cache_dir: &Path, f: &FileRow) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    if f.thumb_state == ThumbState::Generated {
        if let Some(hash) = &f.hash {
            if let Some(digest) = &f.edit_digest {
                paths.push(thumbnails::edited_cache_path(cache_dir, hash, THUMB_SIZE, digest));
            }
            paths.push(thumbnails::cache_path(cache_dir, hash, THUMB_SIZE));
        }
    }
    paths.push(thumbnails::quick_cache_path(cache_dir, f.id));
    paths
}

/// Key of a face thumbnail in `Textures`. Photo ids are positive, so faces take the
/// negated id and share the decode workers and the texture cap with the grid.
pub fn face_key(face_id: i64) -> i64 {
    -face_id
}

/// Keys at or below this are map tiles, not photos or faces.
const TILE_KEY_BASE: i64 = -(1 << 60);
/// Uploaded map tiles kept; the least recently drawn go first.
const MAX_TILE_TEXTURES: usize = 400;
/// Threads fetching and decoding tiles.
const TILE_THREADS: usize = 4;

/// Key of a map tile in `Textures`: below every face key, so tiles share the decode workers
/// without colliding with photos (positive) or faces (small negative).
pub fn tile_key(z: u8, x: u32, y: u32) -> i64 {
    TILE_KEY_BASE - ((((z as i64) << 40) | ((x as i64) << 20) | y as i64) + 1)
}

fn is_tile_key(id: i64) -> bool {
    id <= TILE_KEY_BASE && id > REMOTE_KEY_BASE
}

/// Keys at or below this are Immich thumbnails, below every tile key.
const REMOTE_KEY_BASE: i64 = -(1 << 62);
/// Uploaded Immich thumbnails kept; the least recently drawn go first.
const MAX_REMOTE_TEXTURES: usize = 800;
/// Threads fetching and decoding Immich thumbnails.
const REMOTE_THREADS: usize = 4;

/// Key of a remote Immich asset's thumbnail in `Textures`: a 61-bit hash of the asset id (FNV-1a)
/// below `REMOTE_KEY_BASE`, so it cannot meet a photo, face or tile key.
pub fn remote_key(asset_id: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in asset_id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    REMOTE_KEY_BASE - (h & ((1 << 61) - 1)) as i64
}

fn is_remote_key(id: i64) -> bool {
    id <= REMOTE_KEY_BASE
}

pub struct Thumb {
    pub texture: TextureHandle,
    pub last_drawn: u64,
}

/// Decoded thumbnails as GPU textures, plus the decode queue feeding them.
pub struct Textures {
    cache_dir: PathBuf,
    workers: Workers,
    /// Map tiles decode (and fetch, which can block for seconds on a bad network) on their own
    /// threads, so they can never hold up thumbnails.
    tile_workers: Workers,
    /// Immich thumbnails download on threads of their own for the same reason.
    remote_workers: Workers,
    thumbs: HashMap<i64, Thumb>,
    /// Files whose cache files would not decode. Cleared for a file when the
    /// library reports it changed, so it gets another try.
    failed: HashSet<i64>,
    /// Files invalidated while a decode of the old image was in flight; that
    /// result is dropped when it arrives.
    stale: HashSet<i64>,
    pub decoded_total: usize,
}

impl Textures {
    pub fn new(ctx: &egui::Context, cache_dir: PathBuf) -> Self {
        Textures { cache_dir, workers: spawn_workers(ctx.clone(), None), tile_workers: spawn_workers(ctx.clone(), Some(TILE_THREADS)), remote_workers: spawn_workers(ctx.clone(), Some(REMOTE_THREADS)), thumbs: HashMap::new(), failed: HashSet::new(), stale: HashSet::new(), decoded_total: 0 }
    }

    pub fn len(&self) -> usize {
        self.thumbs.len()
    }

    pub fn get_mut(&mut self, id: i64) -> Option<&mut Thumb> {
        self.thumbs.get_mut(&id)
    }

    /// Forget every map tile: the places settings changed, so cached blanks and failures are stale.
    pub fn drop_tiles(&mut self) {
        self.thumbs.retain(|id, _| !is_tile_key(*id));
        self.failed.retain(|id| !is_tile_key(*id));
    }

    /// Give Immich thumbnails that failed another try (the server may be back).
    pub fn retry_remote(&mut self) {
        self.failed.retain(|id| !is_remote_key(*id));
    }

    /// Give tiles that failed another try (the network may be back).
    pub fn retry_tiles(&mut self) {
        self.failed.retain(|id| !is_tile_key(*id));
    }

    pub fn has(&self, id: i64) -> bool {
        self.thumbs.contains_key(&id)
    }

    pub fn failed(&self, id: i64) -> bool {
        self.failed.contains(&id)
    }

    pub fn job_for(&self, f: &FileRow) -> Job {
        Job { id: f.id, source: Source::Files(thumb_paths(&self.cache_dir, f)) }
    }

    /// The decode job for a face's cached 96 px crop (the `thumb://.../face/<id>` route).
    pub fn face_job(&self, face_id: i64) -> Job {
        Job { id: face_key(face_id), source: Source::Files(vec![thumbnails::face_thumb_path(&self.cache_dir, face_id)]) }
    }

    /// Give faces whose crop would not decode another try: the face pass may have
    /// written it since. Called when the people data changes.
    pub fn retry_faces(&mut self) {
        self.failed.retain(|id| *id >= 0 || is_tile_key(*id) || is_remote_key(*id));
    }

    /// Drop the texture and the failed mark of files whose hash, edit digest or
    /// thumbnail state changed, so they decode again from the new cache file.
    pub fn invalidate(&mut self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let decoding = self.workers.queue.0.lock().unwrap().decoding.clone();
        for id in ids {
            self.thumbs.remove(id);
            self.failed.remove(id);
            if decoding.contains(id) {
                self.stale.insert(*id);
            }
        }
    }

    /// Replace the decode queues with `wanted` (last element pops first). Tile jobs go to the
    /// tile pool, Immich jobs to the remote pool, everything else to the photo pool.
    pub fn set_wanted(&self, wanted: Vec<Job>) {
        let (remote, rest): (Vec<Job>, Vec<Job>) = wanted.into_iter().partition(|j| is_remote_key(j.id));
        let (tiles, photos): (Vec<Job>, Vec<Job>) = rest.into_iter().partition(|j| is_tile_key(j.id));
        for (workers, jobs) in [(&self.workers, photos), (&self.tile_workers, tiles), (&self.remote_workers, remote)] {
            let (lock, cv) = &*workers.queue;
            let mut q = lock.lock().unwrap();
            let decoding = std::mem::take(&mut q.decoding);
            q.jobs = jobs.into_iter().filter(|j| !decoding.contains(&j.id)).collect();
            q.decoding = decoding;
            if !q.jobs.is_empty() {
                cv.notify_all();
            }
        }
    }

    /// For what a pane beside the page needs after the page has called `set_wanted`: replace the
    /// tile queue with the map's tiles (last element pops first), and put the other jobs (a popup's
    /// photo) on top of the photo queue, as `add_wanted` does.
    pub fn set_extra(&self, wanted: Vec<Job>) {
        let (tiles, photos): (Vec<Job>, Vec<Job>) = wanted.into_iter().partition(|j| is_tile_key(j.id));
        {
            let (lock, cv) = &*self.tile_workers.queue;
            let mut q = lock.lock().unwrap();
            let decoding = std::mem::take(&mut q.decoding);
            q.jobs = tiles.into_iter().filter(|j| !decoding.contains(&j.id)).collect();
            q.decoding = decoding;
            if !q.jobs.is_empty() {
                cv.notify_all();
            }
        }
        self.add_wanted(photos);
    }

    /// Queue `wanted` as well as what `set_wanted` queued this frame: it pops first. For the few
    /// thumbnails outside the page's own list (the selection tray's).
    pub fn add_wanted(&self, wanted: Vec<Job>) {
        let (lock, cv) = &*self.workers.queue;
        let mut q = lock.lock().unwrap();
        for job in wanted.into_iter().rev() {
            if !q.decoding.contains(&job.id) && !q.jobs.iter().any(|j| j.id == job.id) {
                q.jobs.push(job);
            }
        }
        if !q.jobs.is_empty() {
            cv.notify_all();
        }
    }

    pub fn has_jobs(&self) -> bool {
        [&self.workers, &self.tile_workers, &self.remote_workers].iter().any(|w| !w.queue.0.lock().unwrap().jobs.is_empty())
    }

    /// Upload finished decodes and evict the least recently drawn over the cap.
    pub fn drain(&mut self, ctx: &egui::Context, frame: u64) {
        // Uploading is the one GPU-bound step; a budget per frame keeps a fast
        // scroll from stalling on a burst of decodes.
        let budget = Instant::now() + Duration::from_millis(6);
        let mut grew = false;
        while Instant::now() < budget {
            let pools = [&self.workers, &self.tile_workers, &self.remote_workers];
            let Some((pool, (id, image))) = pools.into_iter().find_map(|p| p.results.try_recv().ok().map(|r| (p, r))) else { break };
            pool.queue.0.lock().unwrap().decoding.remove(&id);
            if self.stale.remove(&id) {
                continue;
            }
            match image {
                Some(img) => {
                    let texture = ctx.load_texture(format!("t{id}"), img, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(id, Thumb { texture, last_drawn: frame });
                    self.decoded_total += 1;
                    grew = true;
                }
                None => {
                    self.failed.insert(id);
                }
            }
        }
        // Tiles, Immich thumbnails and photos are capped apart, so panning a map does not push out the grid.
        type Class = fn(i64) -> bool;
        let classes: [(Class, usize); 3] = [(is_tile_key, MAX_TILE_TEXTURES), (is_remote_key, MAX_REMOTE_TEXTURES), (|id| !is_tile_key(id) && !is_remote_key(id), MAX_TEXTURES)];
        for (in_class, cap) in classes.into_iter().filter(|_| grew) {
            let mut by_age: Vec<(u64, i64)> = self.thumbs.iter().filter(|(id, _)| in_class(**id)).map(|(id, t)| (t.last_drawn, *id)).collect();
            if by_age.len() > cap {
                by_age.sort_unstable();
                for (_, id) in by_age.iter().take(by_age.len() - cap * 9 / 10) {
                    self.thumbs.remove(id);
                }
            }
        }
    }
}

/// How long the same files stay on screen before core is asked to generate
/// their thumbnails.
const REQUEST_DEBOUNCE: Duration = Duration::from_millis(300);

/// Asks core to produce thumbnails the cache does not have yet: `prioritize_folder` for
/// the folder at the top of the screen and `ensure_thumbs` for the on-screen files that
/// are not `Generated`.
/// The results arrive as `folder_changed` events, which refresh the files.
#[derive(Default)]
pub struct Requests {
    /// Ids already sent to `ensure_thumbs`; not sent again until the file changes.
    ensured: HashSet<i64>,
    candidate: Vec<i64>,
    candidate_since: Option<Instant>,
    folder: Option<i64>,
    folder_since: Option<Instant>,
    prioritized: Option<i64>,
}

impl Requests {
    /// Called by the grid every frame with the on-screen files that have no
    /// generated thumbnail and the folder at the top of the screen.
    pub fn visible(&mut self, mut ids: Vec<i64>, top_folder: Option<i64>) {
        ids.sort_unstable();
        ids.dedup();
        ids.retain(|id| !self.ensured.contains(id));
        if ids != self.candidate {
            self.candidate_since = Some(Instant::now());
            self.candidate = ids;
        }
        if top_folder != self.folder {
            self.folder_since = Some(Instant::now());
            self.folder = top_folder;
        }
    }

    /// The file changed (a thumbnail landed); a later change is worth asking about.
    pub fn forget(&mut self, ids: &[i64]) {
        for id in ids {
            self.ensured.remove(id);
        }
    }

    /// Send what has been steady for the debounce interval, on a background
    /// thread: both calls read the database.
    pub fn tick(&mut self, ctx: &egui::Context, lib: &Library) {
        let now = Instant::now();
        let mut wait: Option<Duration> = None;
        let mut due = |since: Option<Instant>| -> bool {
            let Some(since) = since else { return false };
            let age = now.duration_since(since);
            if age >= REQUEST_DEBOUNCE {
                return true;
            }
            let left = REQUEST_DEBOUNCE - age;
            wait = Some(wait.map_or(left, |w| w.min(left)));
            false
        };
        if !self.candidate.is_empty() && due(self.candidate_since) {
            let ids = std::mem::take(&mut self.candidate);
            self.ensured.extend(ids.iter().copied());
            let (state, emitter) = (lib.state(), lib.emitter());
            std::thread::spawn(move || {
                if let Err(e) = api::library::ensure_thumbs(&state, &emitter, ids) {
                    eprintln!("[egui] ensure_thumbs failed: {e}");
                }
            });
        }
        if let Some(folder) = self.folder.filter(|f| self.prioritized != Some(*f)) {
            if due(self.folder_since) {
                self.prioritized = Some(folder);
                let state = lib.state();
                std::thread::spawn(move || {
                    let _ = api::library::prioritize_folder(&state, folder);
                });
            }
        }
        if let Some(w) = wait {
            ctx.request_repaint_after(w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_keys_are_distinct_and_apart_from_photos_and_faces() {
        let mut seen = HashSet::new();
        for z in [0u8, 1, 5, 19] {
            for (x, y) in [(0u32, 0u32), (1, 0), (0, 1), (524_287, 524_287)] {
                let k = tile_key(z, x, y);
                assert!(is_tile_key(k) && seen.insert(k), "{z}/{x}/{y}");
            }
        }
        assert!(!is_tile_key(face_key(1_000_000)) && !is_tile_key(42));
    }

    #[test]
    fn remote_keys_stay_clear_of_every_other_key_space() {
        let a = remote_key("0f3c9a52-aaaa-bbbb-cccc-000000000001");
        let b = remote_key("0f3c9a52-aaaa-bbbb-cccc-000000000002");
        assert_ne!(a, b);
        for k in [a, b, remote_key(""), remote_key("x")] {
            assert!(is_remote_key(k) && !is_tile_key(k) && k < 0);
        }
        assert!(!is_remote_key(tile_key(19, 524_287, 524_287)) && !is_remote_key(face_key(5)) && !is_remote_key(7));
    }
}
