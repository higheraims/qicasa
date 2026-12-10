//! The viewer's display images: the 1280 px render core keeps in the cache
//! (`ensure_view`), decoded on worker threads and held as a few textures around
//! the photo being viewed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};

use eframe::egui::{self, TextureHandle, Vec2};
use qicasa_core::api::library::{ensure_view, ViewError};
use qicasa_core::scanner::VIEW_THUMB_SIZE;
use qicasa_core::thumbnails;
use qicasa_core::types::FileRow;
use qicasa_core::AppState;

use crate::library::EguiEmitter;

pub type Histogram = Box<[[u32; 256]; 3]>;

/// What identifies a render: the hash and edit digest it was made from.
pub type Key = (Option<String>, Option<String>);

pub fn key_of(f: &FileRow) -> Key {
    (f.hash.clone(), f.edit_digest.clone())
}

/// Why a photo could not be shown.
#[derive(Clone, Debug)]
pub enum LoadError {
    /// The original is gone; the name is the file's own.
    Missing(String),
    Other(String),
}

struct Decoded {
    row: FileRow,
    image: egui::ColorImage,
    hist: Histogram,
}

enum Done {
    Ok(i64, Box<Decoded>),
    Err(i64, LoadError),
}

#[derive(Default)]
struct Queue {
    /// A stack: the last element is the most urgent.
    jobs: Vec<i64>,
    decoding: HashSet<i64>,
    closed: bool,
}

pub struct Entry {
    pub key: Key,
    pub texture: TextureHandle,
    /// Pixel size of the render, which is also its natural size in points.
    pub size: Vec2,
    pub hist: Histogram,
}

pub struct Images {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    results: mpsc::Receiver<Done>,
    cache: HashMap<i64, Entry>,
    errors: HashMap<i64, LoadError>,
    /// Hashes learned from `ensure_view` for rows that had none, for the caller to store.
    hashed: Vec<(i64, String)>,
}

pub fn view_path(cache_dir: &Path, row: &FileRow) -> Option<PathBuf> {
    let hash = row.hash.as_deref()?;
    Some(match &row.edit_digest {
        Some(d) => thumbnails::edited_cache_path(cache_dir, hash, VIEW_THUMB_SIZE, d),
        None => thumbnails::cache_path(cache_dir, hash, VIEW_THUMB_SIZE),
    })
}

pub fn decode(path: &Path) -> Result<(egui::ColorImage, Histogram), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read the cached render: {e}"))?;
    let rgba = image::load_from_memory(&bytes).map_err(|e| format!("cannot decode the cached render: {e}"))?.to_rgba8();
    let hist = histogram(rgba.as_raw());
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok((egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), hist))
}

/// 256-bin red, green and blue counts of RGBA bytes.
pub fn histogram(rgba: &[u8]) -> Histogram {
    let mut bins: Histogram = Box::new([[0; 256]; 3]);
    for px in rgba.as_chunks::<4>().0 {
        for c in 0..3 {
            bins[c][px[c] as usize] += 1;
        }
    }
    bins
}

fn spawn_workers(ctx: &egui::Context, state: &Arc<AppState>, emitter: &EguiEmitter, cache_dir: &Path) -> (Arc<(Mutex<Queue>, Condvar)>, mpsc::Receiver<Done>) {
    let queue: Arc<(Mutex<Queue>, Condvar)> = Arc::default();
    let (tx, rx) = mpsc::channel();
    for _ in 0..3 {
        let (queue, tx, ctx) = (Arc::clone(&queue), tx.clone(), ctx.clone());
        let (state, emitter, cache_dir) = (Arc::clone(state), emitter.clone(), cache_dir.to_path_buf());
        std::thread::spawn(move || loop {
            let id = {
                let (lock, cv) = &*queue;
                let mut q = lock.lock().unwrap();
                loop {
                    if q.closed {
                        return;
                    }
                    if let Some(id) = q.jobs.pop() {
                        q.decoding.insert(id);
                        break id;
                    }
                    q = cv.wait(q).unwrap();
                }
            };
            let done = match ensure_view(&state, &emitter, id) {
                Err(ViewError::Missing { name }) => Done::Err(id, LoadError::Missing(name)),
                Err(ViewError::Other { message }) => Done::Err(id, LoadError::Other(message)),
                Ok(row) => match view_path(&cache_dir, &row).ok_or_else(|| "the photo has no hash".to_owned()).and_then(|p| decode(&p)) {
                    Ok((image, hist)) => Done::Ok(id, Box::new(Decoded { row, image, hist })),
                    Err(message) => Done::Err(id, LoadError::Other(message)),
                },
            };
            if tx.send(done).is_err() {
                return;
            }
            ctx.request_repaint();
        });
    }
    (queue, rx)
}

impl Images {
    pub fn new(ctx: &egui::Context, state: &Arc<AppState>, emitter: &EguiEmitter, cache_dir: &Path) -> Self {
        let (queue, results) = spawn_workers(ctx, state, emitter, cache_dir);
        Images { queue, results, cache: HashMap::new(), errors: HashMap::new(), hashed: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// The decoded render for `id`, if it was made from `key`.
    pub fn fresh(&self, id: i64, key: &Key) -> Option<&Entry> {
        self.cache.get(&id).filter(|e| &e.key == key)
    }

    pub fn error(&self, id: i64) -> Option<&LoadError> {
        self.errors.get(&id)
    }

    /// Forget a failure so the photo is tried again.
    pub fn retry(&mut self, id: i64) {
        self.errors.remove(&id);
    }

    /// Hashes `ensure_view` computed for photos that had none.
    pub fn take_hashed(&mut self) -> Vec<(i64, String)> {
        std::mem::take(&mut self.hashed)
    }

    /// Replace the work queue with the photos in `wanted` that are not already
    /// shown from the right render (most urgent first), and drop textures
    /// outside `keep`.
    pub fn want(&mut self, wanted: &[(i64, Key)], keep: &HashSet<i64>) {
        self.cache.retain(|id, _| keep.contains(id));
        self.errors.retain(|id, _| keep.contains(id));
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap();
        let decoding = std::mem::take(&mut q.decoding);
        q.jobs = wanted
            .iter()
            .rev()
            .filter(|(id, key)| self.fresh(*id, key).is_none() && !self.errors.contains_key(id) && !decoding.contains(id))
            .map(|(id, _)| *id)
            .collect();
        q.decoding = decoding;
        if !q.jobs.is_empty() {
            cv.notify_all();
        }
    }

    pub fn has_jobs(&self) -> bool {
        let q = self.queue.0.lock().unwrap();
        !q.jobs.is_empty() || !q.decoding.is_empty()
    }

    /// Upload finished decodes, at most two a frame so a burst cannot stall the UI.
    /// Returns the ids that arrived.
    pub fn drain(&mut self, ctx: &egui::Context) -> Vec<i64> {
        let mut arrived = Vec::new();
        for _ in 0..2 {
            let Ok(done) = self.results.try_recv() else { return arrived };
            match done {
                Done::Ok(id, d) => {
                    self.queue.0.lock().unwrap().decoding.remove(&id);
                    let Decoded { row, image, hist } = *d;
                    let size = Vec2::new(image.width() as f32, image.height() as f32);
                    let texture = ctx.load_texture(format!("view{id}"), image, egui::TextureOptions::LINEAR);
                    if let Some(h) = &row.hash {
                        self.hashed.push((id, h.clone()));
                    }
                    self.errors.remove(&id);
                    self.cache.insert(id, Entry { key: key_of(&row), texture, size, hist });
                    arrived.push(id);
                }
                Done::Err(id, e) => {
                    self.queue.0.lock().unwrap().decoding.remove(&id);
                    self.errors.insert(id, e);
                    arrived.push(id);
                }
            }
        }
        // Two came in this frame; there may be more waiting.
        ctx.request_repaint();
        arrived
    }
}

impl Drop for Images {
    fn drop(&mut self) {
        let (lock, cv) = &*self.queue;
        lock.lock().unwrap().closed = true;
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_counts_each_channel() {
        let px = [10, 20, 30, 255, 10, 0, 30, 255, 0, 20, 30, 255];
        let h = histogram(&px);
        assert_eq!((h[0][10], h[1][20], h[2][30]), (2, 2, 3));
        assert_eq!(h[0].iter().sum::<u32>(), 3);
    }
}
