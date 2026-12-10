//! Tuning mode: four sliders, a live preview rendered by core off
//! the UI thread, Apply and Cancel.
//!
//! The preview is `preview_tune`: core applies the sliders to the cached 1280
//! render of the log minus a trailing tune and files the JPEG under the digest
//! the committed edit would have. It waits 100 ms after the last slider move
//! and drops any response a later move has overtaken; this does the same, and
//! also drops a request the preview thread has not started when a newer one
//! arrives.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use qicasa_core::api;
use qicasa_core::edits::{EditOp, RetouchStroke, TextItem};
use qicasa_core::scanner::VIEW_THUMB_SIZE;
use qicasa_core::thumbnails;
use qicasa_core::AppState;

use super::images::{decode, Histogram};

/// Wait after the last slider move before asking for a preview.
pub const DEBOUNCE: Duration = Duration::from_millis(100);

/// The sliders, in the order `tune_file` takes them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Values {
    pub fill: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub temperature: f32,
}

impl Values {
    pub const DEFAULT: Values = Values { fill: 0.0, highlights: 0.0, shadows: 0.0, temperature: 0.0 };

    /// `isTuneAtDefault`.
    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }

    pub fn array(&self) -> [f32; 4] {
        [self.fill, self.highlights, self.shadows, self.temperature]
    }
}

/// A decoded render on its way to a texture.
pub struct Loaded {
    pub image: egui::ColorImage,
    pub hist: Histogram,
    /// The cached render the pixels came from.
    pub path: PathBuf,
}

pub enum PreviewEvent {
    /// The mode's starting point: the trailing tune's values and the render
    /// before it, when the log ends in a tune.
    Entered { gen: u64, id: i64, seed: Option<Values>, base: Option<Loaded> },
    Preview { gen: u64, seq: u64, id: i64, image: Loaded, render: Duration },
    /// The neutral colour picker's result: the temperature that evens out the clicked pixel.
    Picked { gen: u64, temperature: f32 },
    Failed { gen: u64, what: &'static str, message: String },
}

enum Job {
    /// Render the photo as it was before the mode's op. `kind` is the name
    /// `ensure_mode_view` takes; only "tune" also reads the seed values.
    Enter { gen: u64, id: i64, hash: Option<String>, kind: &'static str },
    Tune { gen: u64, seq: u64, id: i64, hash: Option<String>, values: Values },
    Retouch { gen: u64, seq: u64, id: i64, hash: Option<String>, strokes: Vec<RetouchStroke> },
    Text { gen: u64, seq: u64, id: i64, hash: Option<String>, items: Vec<TextItem> },
}

#[derive(Default)]
struct Slots {
    enter: Option<Job>,
    /// Only the newest preview request is kept, whichever tool made it.
    live: Option<Job>,
    closed: bool,
}

/// The preview thread and its mailbox.
pub struct Previews {
    slots: Arc<(Mutex<Slots>, Condvar)>,
    pub events: mpsc::Receiver<PreviewEvent>,
    /// Bumped when a mode ends, so work started for it is dropped on arrival.
    gen: Arc<AtomicU64>,
    state: Arc<AppState>,
    tx: mpsc::Sender<PreviewEvent>,
    ctx: egui::Context,
}

impl Previews {
    pub fn new(ctx: &egui::Context, state: Arc<AppState>, cache_dir: &Path) -> Self {
        let slots: Arc<(Mutex<Slots>, Condvar)> = Arc::default();
        let gen = Arc::new(AtomicU64::new(0));
        let (tx, events) = mpsc::channel();
        let (tx_all, ctx_all) = (tx.clone(), ctx.clone());
        {
            let (slots, gen, ctx, state) = (Arc::clone(&slots), Arc::clone(&gen), ctx.clone(), Arc::clone(&state));
            let cache_dir = cache_dir.to_path_buf();
            std::thread::spawn(move || loop {
                let job = {
                    let (lock, cv) = &*slots;
                    let mut s = lock.lock().unwrap();
                    loop {
                        if s.closed {
                            return;
                        }
                        if let Some(j) = s.enter.take().or_else(|| s.live.take()) {
                            break j;
                        }
                        s = cv.wait(s).unwrap();
                    }
                };
                let event = run(&state, &cache_dir, &gen, job);
                if let Some(e) = event {
                    if tx.send(e).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }
        Previews { slots, events, gen, state, tx: tx_all, ctx: ctx_all }
    }

    /// The generation a new mode starts under.
    pub fn begin(&self) -> u64 {
        self.gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Leave the mode: pending and in-flight work is dropped, and the previews
    /// it left on disk go (`discard_tune_previews`).
    pub fn end(&self, id: i64, discard: bool) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        {
            let mut s = self.slots.0.lock().unwrap();
            s.enter = None;
            s.live = None;
        }
        if !discard {
            return;
        }
        let state = Arc::clone(&self.state);
        std::thread::spawn(move || {
            let _ = api::edits::discard_tune_previews(&state, id);
        });
    }

    /// Read the pixel at (`fx`, `fy`) in the render at `path` and work out the
    /// temperature that makes it neutral. `current` is the temperature already
    /// in the displayed render, which is undone first (the backend scales red
    /// by 1 + 0.3t and blue by 1 - 0.3t).
    pub fn pick(&self, gen: u64, path: PathBuf, fx: f32, fy: f32, current: f32) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            match decode(&path).map(|(img, _)| neutral_temperature(&img, fx, fy, current)) {
                Ok(Some(temperature)) => {
                    let _ = tx.send(PreviewEvent::Picked { gen, temperature });
                }
                Ok(None) => {}
                Err(message) => {
                    let _ = tx.send(PreviewEvent::Failed { gen, what: "colour picker", message });
                }
            }
            ctx.request_repaint();
        });
    }

    pub fn enter(&self, gen: u64, id: i64, hash: Option<String>, kind: &'static str) {
        let (lock, cv) = &*self.slots;
        lock.lock().unwrap().enter = Some(Job::Enter { gen, id, hash, kind });
        cv.notify_all();
    }

    pub fn request(&self, gen: u64, seq: u64, id: i64, hash: Option<String>, values: Values) {
        self.queue(Job::Tune { gen, seq, id, hash, values });
    }

    pub fn request_retouch(&self, gen: u64, seq: u64, id: i64, hash: Option<String>, strokes: Vec<RetouchStroke>) {
        self.queue(Job::Retouch { gen, seq, id, hash, strokes });
    }

    pub fn request_text(&self, gen: u64, seq: u64, id: i64, hash: Option<String>, items: Vec<TextItem>) {
        self.queue(Job::Text { gen, seq, id, hash, items });
    }

    fn queue(&self, job: Job) {
        let (lock, cv) = &*self.slots;
        lock.lock().unwrap().live = Some(job);
        cv.notify_all();
    }
}

impl Drop for Previews {
    fn drop(&mut self) {
        let (lock, cv) = &*self.slots;
        lock.lock().unwrap().closed = true;
        cv.notify_all();
    }
}

fn render_path(cache_dir: &Path, hash: &str, digest: &str) -> PathBuf {
    thumbnails::edited_cache_path(cache_dir, hash, VIEW_THUMB_SIZE, digest)
}

fn run(state: &AppState, cache_dir: &Path, gen: &AtomicU64, job: Job) -> Option<PreviewEvent> {
    match job {
        Job::Enter { gen: g, id, hash, kind } => {
            let result = (|| -> Result<(Option<Values>, Option<Loaded>), String> {
                let hash = hash.ok_or("the photo has no hash yet")?;
                let seed = match api::edits::get_edits(state, id)?.last() {
                    Some(EditOp::Tune { fill, highlights, shadows, temperature }) if kind == "tune" => {
                        Some(Values { fill: *fill, highlights: *highlights, shadows: *shadows, temperature: *temperature })
                    }
                    _ => None,
                };
                // The render before the trailing op, which the mode's control acts on.
                let base = match api::edits::ensure_mode_view(state, id, kind.to_owned())? {
                    Some(digest) => {
                        let path = render_path(cache_dir, &hash, &digest);
                        let (image, hist) = decode(&path)?;
                        Some(Loaded { image, hist, path })
                    }
                    None => None,
                };
                Ok((seed, base))
            })();
            if g != gen.load(Ordering::SeqCst) {
                return None;
            }
            Some(match result {
                Ok((seed, base)) => PreviewEvent::Entered { gen: g, id, seed, base },
                Err(message) => PreviewEvent::Failed { gen: g, what: "mode view", message },
            })
        }
        Job::Tune { gen: g, seq, id, hash, values } => {
            let [fill, highlights, shadows, temperature] = values.array();
            preview(state, cache_dir, gen, g, seq, id, hash, |s| api::edits::preview_tune(s, id, fill, highlights, shadows, temperature))
        }
        Job::Retouch { gen: g, seq, id, hash, strokes } => preview(state, cache_dir, gen, g, seq, id, hash, |s| api::edits::preview_retouch(s, id, strokes)),
        Job::Text { gen: g, seq, id, hash, items } => preview(state, cache_dir, gen, g, seq, id, hash, |s| api::edits::preview_text(s, id, items)),
    }
}

/// Render a candidate through `make` (a `preview_*` call that returns the digest
/// it filed the JPEG under), decode it, and drop it if the mode has ended.
#[allow(clippy::too_many_arguments)]
fn preview(state: &AppState, cache_dir: &Path, gen: &AtomicU64, g: u64, seq: u64, id: i64, hash: Option<String>, make: impl FnOnce(&AppState) -> Result<String, String>) -> Option<PreviewEvent> {
    let started = Instant::now();
    let result = (|| -> Result<Loaded, String> {
        let hash = hash.ok_or("the photo has no hash yet")?;
        let digest = make(state)?;
        let path = render_path(cache_dir, &hash, &digest);
        let (image, hist) = decode(&path)?;
        Ok(Loaded { image, hist, path })
    })();
    if g != gen.load(Ordering::SeqCst) {
        // The mode ended while this rendered; its file is a leftover.
        let _ = api::edits::discard_tune_previews(state, id);
        return None;
    }
    Some(match result {
        Ok(image) => PreviewEvent::Preview { gen: g, seq, id, image, render: started.elapsed() },
        Err(message) => PreviewEvent::Failed { gen: g, what: "preview", message },
    })
}

/// The picker: the mean red and blue of the 3x3 pixels around the click,
/// with the current temperature taken back out, give the temperature at which
/// they are equal. None when the pixel is black.
fn neutral_temperature(img: &egui::ColorImage, fx: f32, fy: f32, current: f32) -> Option<f32> {
    let (w, h) = (img.width() as i64, img.height() as i64);
    let px = ((fx * w as f32).floor() as i64).clamp(0, w - 1);
    let py = ((fy * h as f32).floor() as i64).clamp(0, h - 1);
    let (mut r, mut b, mut n) = (0.0f32, 0.0f32, 0.0f32);
    for y in (py - 1).max(0)..=(py + 1).min(h - 1) {
        for x in (px - 1).max(0)..=(px + 1).min(w - 1) {
            let p = img.pixels[(y * w + x) as usize];
            r += p.r() as f32;
            b += p.b() as f32;
            n += 1.0;
        }
    }
    let r = r / n / (1.0 + 0.3 * current);
    let b = b / n / (1.0 - 0.3 * current);
    if r + b <= 0.0 {
        return None;
    }
    let t = ((b - r) / (0.3 * (r + b))).clamp(-1.0, 1.0);
    Some((t * 100.0).round() / 100.0)
}

/// What the viewer keeps while the mode is open.
pub struct TuneMode {
    pub gen: u64,
    pub values: Values,
    /// Set once the sliders have been moved, so a late seed does not undo that.
    pub touched: bool,
    /// The seed and the pre-op render have arrived.
    pub entered: bool,
    /// When the sliders last moved and the values that move left them at, not yet sent.
    pub pending: Option<(Instant, Values)>,
    /// Sequence of the newest request sent, and of the newest one shown.
    pub sent: u64,
    pub shown: u64,
    /// When the move that produced request `sent` happened.
    pub sent_move: Option<Instant>,
    /// Pre-op render (when the log ended in a tune) and the live preview.
    pub base: Option<Shown>,
    pub live: Option<Shown>,
}

#[derive(Clone)]
pub struct Shown {
    pub texture: egui::TextureHandle,
    pub size: egui::Vec2,
    pub hist: Histogram,
    pub path: PathBuf,
}

impl Shown {
    pub fn upload(ctx: &egui::Context, name: String, l: Loaded) -> Shown {
        let size = egui::Vec2::new(l.image.width() as f32, l.image.height() as f32);
        let texture = ctx.load_texture(name, l.image, egui::TextureOptions::LINEAR);
        Shown { texture, size, hist: l.hist, path: l.path }
    }
}

impl TuneMode {
    pub fn new(gen: u64) -> Self {
        TuneMode { gen, values: Values::DEFAULT, touched: false, entered: false, pending: None, sent: 0, shown: 0, sent_move: None, base: None, live: None }
    }

    /// What the photo area draws: the live preview, else the pre-op render, else nothing special.
    pub fn display(&self) -> Option<&Shown> {
        if self.values.is_default() {
            self.base.as_ref()
        } else {
            self.live.as_ref().or(self.base.as_ref())
        }
    }

    /// Note a slider move.
    pub fn moved(&mut self, now: Instant) {
        self.touched = true;
        self.pending = Some((now, self.values));
    }

    /// Send the pending values once the sliders have been still for `DEBOUNCE`.
    /// Returns the request to make, or how long to wait.
    pub fn due(&mut self, now: Instant) -> Result<Option<(u64, Values, Instant)>, Duration> {
        let Some((at, values)) = self.pending else { return Ok(None) };
        let waited = now.duration_since(at);
        if waited < DEBOUNCE {
            return Err(DEBOUNCE - waited);
        }
        self.pending = None;
        if values.is_default() {
            // Nothing to render: the pre-op render stands in.
            self.live = None;
            self.sent += 1;
            self.shown = self.sent;
            return Ok(None);
        }
        self.sent += 1;
        self.sent_move = Some(at);
        Ok(Some((self.sent, values, at)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode() -> TuneMode {
        TuneMode::new(1)
    }

    #[test]
    fn default_values_are_all_zero() {
        assert!(Values::DEFAULT.is_default());
        assert!(!Values { temperature: -0.01, ..Values::DEFAULT }.is_default());
    }

    #[test]
    fn picker_warms_a_blue_cast_and_cools_a_red_one() {
        let blue = egui::ColorImage::new([3, 3], vec![egui::Color32::from_rgb(100, 120, 140); 9]);
        let t = neutral_temperature(&blue, 0.5, 0.5, 0.0).unwrap();
        assert!(t > 0.0 && t < 1.0);
        let red = egui::ColorImage::new([3, 3], vec![egui::Color32::from_rgb(140, 120, 100); 9]);
        assert!(neutral_temperature(&red, 0.5, 0.5, 0.0).unwrap() < 0.0);
        let grey = egui::ColorImage::new([3, 3], vec![egui::Color32::from_rgb(90, 90, 90); 9]);
        assert_eq!(neutral_temperature(&grey, 0.5, 0.5, 0.0), Some(0.0));
        let black = egui::ColorImage::new([3, 3], vec![egui::Color32::BLACK; 9]);
        assert_eq!(neutral_temperature(&black, 0.5, 0.5, 0.0), None);
    }

    #[test]
    fn nothing_is_sent_until_the_sliders_rest() {
        let mut m = mode();
        let t0 = Instant::now();
        m.values.fill = 0.3;
        m.moved(t0);
        assert!(matches!(m.due(t0 + Duration::from_millis(40)), Err(d) if d == Duration::from_millis(60)));
        // Another move restarts the wait, and only the latest values go out.
        m.values.fill = 0.6;
        m.moved(t0 + Duration::from_millis(40));
        assert!(m.due(t0 + Duration::from_millis(120)).is_err());
        let (seq, v, _) = m.due(t0 + Duration::from_millis(141)).unwrap().unwrap();
        assert_eq!((seq, v.fill), (1, 0.6));
        assert!(m.due(t0 + Duration::from_millis(300)).unwrap().is_none());
    }

    #[test]
    fn back_to_default_sends_nothing_and_drops_the_preview() {
        let mut m = mode();
        let t0 = Instant::now();
        m.moved(t0);
        assert!(m.due(t0 + DEBOUNCE).unwrap().is_none());
        assert_eq!(m.sent, m.shown);
        assert!(m.live.is_none());
    }
}
