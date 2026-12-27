//! The photo viewer: one photo at a time over the grid's area, with zoom and
//! pan, Picasa's keys, and an info panel on the right.
//!
//! Next and previous walk the list the viewer was opened with: a folder's photos from
//! the grid, the photos behind a People page's faces from a face tile.

mod actions;
mod compare;
mod effects;
mod faces;
mod geometry;
mod images;
mod modes;
mod panel;
mod slideshow;
mod tool_bars;
mod tools;
mod tune;
mod video;
mod zoom;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Key, Modifiers, Pos2, Rect, Sense, Vec2};
use qicasa_core::api::library::ExifInfo;
use qicasa_core::edits::EditOp;
use qicasa_core::types::{FileKind, FileRow};
use qicasa_core::AppState;

use crate::library::{EguiEmitter, Library};
use crate::style::*;

/// The crop preset saved across runs: read at startup, and again to see if it changed.
pub use tool_bars::{restore_crop_preset, saved_crop_preset};
pub use slideshow::{clamp_interval as clamp_slideshow_interval, restore as restore_slideshow, saved as saved_slideshow, INTERVAL_DEFAULT as SLIDESHOW_INTERVAL_DEFAULT};

use actions::{Action, Event, Worker};
use compare::{Compare, CompareMode};
use geometry::straighten_scale;
use tools::{paint_photo, CropMode, RedeyeMode, RetouchMode, TextDefaults, TextMode, TiltMode};
use images::{key_of, Images, Key as RenderKey, LoadError};
use tune::Previews;
use zoom::{fit_size, fit_size_upscaled, wrap_rect, ZoomPan, KEY_STEP};

/// How many photos on each side of the current one are decoded ahead. The
/// viewer warms one on each side; a decoded neighbour costs one texture.
const PREFETCH: usize = 2;

/// Overlay behind the photo (black at 0.88 over the page).
const OVERLAY: Color32 = Color32::from_rgb(4, 4, 4);

/// The info panel's width.
const PANEL_W: f32 = 280.0;

/// How long a load runs before the spinner shows (ViewerImage's timer).
const SPINNER_DELAY: Duration = Duration::from_millis(150);

/// How long the photo stays put before its EXIF and edit list are read.
const INFO_DELAY: Duration = Duration::from_millis(120);

/// A photo on screen: the render and what the panel reads from it.
struct Shown {
    id: i64,
    texture: egui::TextureHandle,
    size: Vec2,
    hist: images::Histogram,
}

/// The edit mode that has the photo and the keyboard, if any (`editMode`).
enum Mode {
    None,
    Tune(tune::TuneMode),
    Effects(effects::EffectsMode),
    Crop(CropMode),
    Tilt(TiltMode),
    Redeye(RedeyeMode),
    Retouch(RetouchMode),
    Text(TextMode),
}

struct ExifData {
    id: i64,
    info: Box<ExifInfo>,
    place: Option<String>,
}

/// A Left/Right press being timed until its photo is drawn.
struct Nav {
    id: i64,
    started: Instant,
    warm: bool,
}

pub struct Viewer {
    /// The folder each photo is listed in, for the photos whose folder is loaded. The
    /// library's row for a photo is the newest; `rows` is what the viewer was opened with.
    homes: HashMap<i64, i64>,
    /// Some photos have no loaded folder yet; looked for again when the library changes.
    unhomed: bool,
    homes_version: usize,
    /// The folder's photos when the viewer opened, less any deleted since.
    ids: Vec<i64>,
    index: usize,
    /// The current photo's row.
    row: FileRow,
    /// Every row the viewer was opened with, brought up to date from the library
    /// while a photo is still there. A refresh drops a missing original from the
    /// library; the viewer keeps showing it, with its message.
    rows: HashMap<i64, FileRow>,
    zp: ZoomPan,
    images: Images,
    worker: Worker,
    shown: Option<Shown>,
    exif: Option<ExifData>,
    edits: Vec<EditOp>,
    redo: Vec<EditOp>,
    caption: String,
    /// Photo the caption box is editing.
    caption_for: Option<i64>,
    /// The caption box had the focus when the last frame ended.
    caption_focus: bool,
    /// The caption before the last write, to put back if the write fails.
    caption_before: Option<(i64, Option<String>)>,
    hist_open: bool,
    confirm_delete: bool,
    /// The "Undo all edits" question is open.
    confirm_clear: bool,
    mode: Mode,
    previews: Previews,
    /// Panel edits (tune, effect, fixes, clear) sent to core and not yet answered.
    saving: u32,
    /// The last frame of the preview, kept until the committed render has loaded.
    hold: Option<tune::Shown>,
    /// The neutral colour picker is waiting for a click on the photo.
    picking: bool,
    cache_dir: std::path::PathBuf,
    state: Arc<AppState>,
    /// The crop preset in use (`cropPreset`), kept across photos and viewers.
    crop_preset: &'static str,
    /// The retouch brush radius, a fraction of the long edge (`brushR`).
    brush_r: f32,
    /// What the next text item starts from.
    text_defaults: TextDefaults,
    compare: Compare,
    /// The compare mode the zoom was last laid out for; a change resets the zoom.
    laid_out: CompareMode,
    closing: bool,
    /// The photo `show` last saw, to notice a move to another one.
    seen_id: Option<i64>,
    since: Instant,
    info_for: Option<i64>,
    nav: Option<Nav>,
    opened: Instant,
    open_logged: bool,
    frame_area: Rect,
    faces: faces::Faces,
    /// "Show on map" was clicked: the photo and its location.
    show_on_map: Option<(i64, f64, f64)>,
    /// "Adjust..." beside the date was clicked.
    adjust_request: bool,
    /// The right-click menu is up for this photo (a right click on the backdrop opens none).
    menu_armed: bool,
    /// The command picked from the right-click menu, once.
    menu_pick: Option<crate::commands::Command>,
    /// The player for the current row when it is a video.
    video: Option<video::Player>,
    /// The slideshow chrome is up in place of the info panel.
    slideshow: Option<slideshow::Slideshow>,
}

/// The photos and videos the viewer moves through, with the unsupported files left out (they
/// cannot be opened, so Left and Right never stop on one), and the index `index` becomes. When
/// the row asked for is itself unsupported the viewer opens on the next one that is not, else
/// the previous. `None` when `index` is out of range or nothing in the list can be shown.
fn viewable(rows: Vec<FileRow>, index: usize) -> Option<(Vec<FileRow>, usize)> {
    if index >= rows.len() {
        return None;
    }
    let ok = crate::grid::selectable;
    let at = (index..rows.len()).find(|&i| ok(&rows[i])).or_else(|| (0..index).rev().find(|&i| ok(&rows[i])))?;
    let before = rows[..at].iter().filter(|r| ok(r)).count();
    Some((rows.into_iter().filter(ok).collect(), before))
}

impl Viewer {
    /// Open on `file_id`, with the photos of its folder (or its month, in the Date view) to move
    /// through. `None` when the photo is not loaded.
    pub fn open(ctx: &egui::Context, lib: &Library, cache_dir: &std::path::Path, file_id: i64) -> Option<Viewer> {
        let (group, index) = lib.locate(file_id)?;
        let (files, index) = viewable(lib.group_photos(group).cloned().collect(), index)?;
        Some(Viewer::with_rows(ctx, lib, cache_dir, files, index))
    }

    /// Open on `rows[index]` with the face `face_id` emphasised and every face box showing
    /// until the pointer moves. For a People page tile:
    /// the rows are the photos behind the faces it shows, in tile order, and need not be in
    /// a loaded folder; the viewer works from these rows until the library has them.
    pub fn open_on_face(ctx: &egui::Context, lib: &Library, cache_dir: &std::path::Path, rows: Vec<FileRow>, index: usize, face_id: i64) -> Option<Viewer> {
        let (rows, index) = viewable(rows, index)?;
        let mut viewer = Viewer::with_rows(ctx, lib, cache_dir, rows, index);
        viewer.faces.highlight(face_id);
        Some(viewer)
    }

    /// Open on `rows[index]` with those rows to move through: a list from somewhere other
    /// than a loaded folder (a Places list). `None` when `index` is out of range.
    pub fn open_rows(ctx: &egui::Context, lib: &Library, cache_dir: &std::path::Path, rows: Vec<FileRow>, index: usize) -> Option<Viewer> {
        let (rows, index) = viewable(rows, index)?;
        Some(Viewer::with_rows(ctx, lib, cache_dir, rows, index))
    }

    /// The photo and location "Show on map" was clicked for, once.
    pub fn take_show_on_map(&mut self) -> Option<(i64, f64, f64)> {
        self.show_on_map.take()
    }

    /// Whether "Adjust..." beside the date was clicked, once.
    pub fn take_adjust_request(&mut self) -> bool {
        std::mem::take(&mut self.adjust_request)
    }

    /// The command picked from the photo's right-click menu, once.
    pub fn take_menu_pick(&mut self) -> Option<crate::commands::Command> {
        self.menu_pick.take()
    }

    fn with_rows(ctx: &egui::Context, lib: &Library, cache_dir: &std::path::Path, files: Vec<FileRow>, index: usize) -> Viewer {
        let ids: Vec<i64> = files.iter().map(|f| f.id).collect();
        let row = files[index].clone();
        let rows: HashMap<i64, FileRow> = files.into_iter().map(|f| (f.id, f)).collect();
        let homes = homes_of(lib, &ids);
        let state: Arc<AppState> = lib.state();
        let emitter: EguiEmitter = lib.emitter();
        Viewer {
            unhomed: homes.len() < ids.len(),
            homes_version: lib.version,
            homes,
            ids,
            index,
            row,
            rows,
            zp: ZoomPan::default(),
            images: Images::new(ctx, &state, &emitter, cache_dir),
            previews: Previews::new(ctx, Arc::clone(&state), cache_dir),
            worker: Worker::new(ctx, Arc::clone(&state), emitter.clone()),
            state: Arc::clone(&state),
            shown: None,
            exif: None,
            edits: Vec::new(),
            redo: Vec::new(),
            caption: String::new(),
            caption_for: None,
            caption_focus: false,
            caption_before: None,
            hist_open: false,
            confirm_delete: false,
            confirm_clear: false,
            mode: Mode::None,
            saving: 0,
            hold: None,
            picking: false,
            cache_dir: cache_dir.to_path_buf(),
            crop_preset: tool_bars::saved_crop_preset(),
            brush_r: 0.04,
            text_defaults: TextDefaults::default(),
            compare: Compare::new(),
            laid_out: CompareMode::A,
            closing: false,
            seen_id: None,
            since: Instant::now(),
            info_for: None,
            nav: None,
            opened: Instant::now(),
            open_logged: false,
            frame_area: Rect::NOTHING,
            faces: faces::Faces::new(ctx, Arc::clone(&state), emitter),
            show_on_map: None,
            adjust_request: false,
            menu_armed: false,
            menu_pick: None,
            video: None,
            slideshow: None,
        }
    }

    /// A slideshow is running: the app hides its title bar and goes full screen.
    pub fn in_slideshow(&self) -> bool {
        self.slideshow.is_some()
    }

    /// The photo to put the grid's selection on once the viewer has closed.
    pub fn close_request(&self) -> Option<i64> {
        self.closing.then_some(self.row.id)
    }

    /// One line for the smoke script's `log` step.
    pub fn summary(&self) -> String {
        format!(
            "viewer id={} at={}/{} zoom={:.2} pan=({:.0},{:.0}) shown={:?} textures={} rating={} caption={:?} edits={} redo={} err={} confirm={} mode={} saving={}",
            self.row.id,
            self.index + 1,
            self.ids.len(),
            self.zp.zoom,
            self.zp.pan.x,
            self.zp.pan.y,
            self.shown.as_ref().map(|s| s.id),
            self.images.len(),
            self.row.rating,
            self.row.caption,
            self.edits.len(),
            self.redo.len(),
            self.images.error(self.row.id).is_some(),
            self.confirm_delete,
            match &self.mode {
                Mode::None => "none".to_owned(),
                Mode::Tune(t) => format!("tune{:?}", t.values.array()),
                Mode::Effects(e) => format!("effects:{:?} centre={:.2},{:.2}", e.selected, e.center[0], e.center[1]),
                Mode::Crop(c) => format!("crop[{:.3},{:.3},{:.3},{:.3}] preset={} rotate={} entered={}", c.rect.l, c.rect.t, c.rect.r, c.rect.b, self.crop_preset, c.rotate, c.mv.entered),
                Mode::Tilt(t) => format!("tilt[{:.1}] entered={}", t.angle, t.mv.entered),
                Mode::Redeye(r) => format!("redeye[{} boxes]", r.rects.len()),
                Mode::Retouch(r) => format!("retouch[{} strokes pending={:?} r={:.3}] entered={} shown={}/{}", r.strokes.len(), r.pending, self.brush_r, r.mv.entered, r.mv.shown, r.mv.sent),
                Mode::Text(t) => format!("text[{} items sel={:?}] entered={} shown={}/{}", t.items.len(), t.sel, t.mv.entered, t.mv.shown, t.mv.sent),
            },
            self.saving,
        ) + &format!(" compare={} {} {}", self.compare.mode.name(), self.faces.summary(), self.slideshow_summary())
            + &self.video.as_ref().map(|v| format!(" {}", v.summary())).unwrap_or_default()
    }

    fn current_error(&self) -> Option<&LoadError> {
        self.images.error(self.row.id)
    }

    fn row_in<'a>(&self, lib: &'a Library, id: i64) -> Option<&'a FileRow> {
        let folder = *self.homes.get(&id)?;
        lib.section_index(folder).and_then(|i| lib.sections[i].files.as_ref()).and_then(|f| f.iter().find(|r| r.id == id))
    }

    /// Look again for the folders of photos that had none loaded when the viewer opened.
    fn find_homes(&mut self, lib: &Library) {
        if self.unhomed && self.homes_version != lib.version {
            self.homes_version = lib.version;
            self.homes = homes_of(lib, &self.ids);
            self.unhomed = self.homes.len() < self.ids.len();
        }
    }

    // ── Keys ────────────────────────────────────────────────────────────────

    /// The photo on show.
    pub fn current(&self) -> &FileRow {
        &self.row
    }

    /// Picture > Star / Unstar, with the viewer open.
    pub fn star(&mut self, lib: &mut Library) {
        if self.current_error().is_none() {
            self.toggle_star(lib);
        }
    }

    /// Picture > Rotate, with the viewer open: the viewer's own edit log and undo stack.
    pub fn rotate_by(&mut self, turns: u8) {
        // A video takes no rotation.
        if self.current_error().is_none() && !self.editing() && self.video.is_none() {
            self.rotate(turns);
        }
    }

    /// File > Move to Trash, with the viewer open: its own confirm.
    pub fn ask_delete(&mut self) {
        if self.current_error().is_none() {
            self.confirm_delete = true;
        }
    }

    /// Picture > Undo All Edits, with the viewer open: its own confirm.
    pub fn ask_clear_edits(&mut self) {
        if self.current_error().is_none() && !self.edits.is_empty() {
            self.confirm_clear = true;
        }
    }

    /// The viewer owns the keyboard while it is open; the grid's keys do not run. `blocked`
    /// is true while a menu or a dialog of the app has the keyboard: only the viewer's own
    /// confirm questions still read keys then, the rest wait.
    pub fn handle_keys(&mut self, ctx: &egui::Context, lib: &mut Library, blocked: bool) {
        let pressed = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        if self.confirm_delete {
            if pressed(Modifiers::NONE, Key::Enter) || pressed(Modifiers::NONE, Key::Y) {
                self.confirm_delete = false;
                self.worker.submit(self.row.id, Action::Delete);
            } else if pressed(Modifiers::NONE, Key::Escape) || pressed(Modifiers::NONE, Key::N) {
                self.confirm_delete = false;
            }
            return;
        }
        if self.confirm_clear {
            if pressed(Modifiers::NONE, Key::Enter) || pressed(Modifiers::NONE, Key::Y) {
                self.clear_edits();
            } else if pressed(Modifiers::NONE, Key::Escape) || pressed(Modifiers::NONE, Key::N) {
                self.confirm_clear = false;
            }
            return;
        }
        if blocked {
            return;
        }
        // A face name box owns the keyboard; the refusal under a drawn box only takes Escape.
        if self.faces.typing() {
            if pressed(Modifiers::NONE, Key::Escape) {
                self.faces.escape();
            }
            return;
        }
        if self.faces.error_shown() && pressed(Modifiers::NONE, Key::Escape) {
            self.faces.escape();
            return;
        }
        // An edit mode owns the keyboard: Escape leaves it, every other viewer key waits.
        if self.editing() {
            if pressed(Modifiers::NONE, Key::Escape) {
                self.cancel_edit();
            }
            return;
        }
        // A text box (the caption) has the keyboard.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        // egui takes the focus off a text box when Escape arrives, before this
        // runs, so that Escape is the box's, not a request to close.
        if std::mem::take(&mut self.caption_focus) && pressed(Modifiers::NONE, Key::Escape) {
            return;
        }
        // Trim mode has the keys that set and save the trim.
        if let Some(player) = self.video.as_mut().filter(|p| p.trimming()) {
            if pressed(Modifiers::NONE, Key::Escape) {
                player.cancel_trim();
                return;
            }
            if pressed(Modifiers::NONE, Key::Enter) {
                let save = player.trim_to_save();
                if let Some(trim) = save {
                    self.save_trim(trim);
                }
                return;
            }
            if pressed(Modifiers::NONE, Key::I) {
                player.trim_here(true);
            }
            if pressed(Modifiers::NONE, Key::O) {
                player.trim_here(false);
            }
        }
        // The first Escape on a zoomed photo resets the zoom.
        if pressed(Modifiers::NONE, Key::Escape) {
            if self.slideshow.is_some() {
                // Escape ends the show, whatever the zoom (there is none in it).
                self.closing = true;
            } else if self.zp.is_zoomed() {
                self.zp.reset();
            } else {
                self.closing = true;
            }
            return;
        }
        // Every press in the frame counts (a held key repeats once a frame, a script can send several).
        let presses = |k: Key| -> i32 {
            let n = ctx.input(|i| i.events.iter().filter(|e| matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. } if *key == k && !modifiers.ctrl && !modifiers.alt && !modifiers.command)).count());
            if n > 0 {
                ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
            }
            n as i32
        };
        let step = presses(Key::ArrowRight) - presses(Key::ArrowLeft);
        if step != 0 {
            // In a slideshow the arrows step and pause.
            if let Some(show) = self.slideshow.as_mut() {
                show.pause();
            }
            self.go_to(lib, self.index as i64 + i64::from(step));
        }
        // The show has no zoom: the keys are taken and do nothing.
        let slide = self.slideshow.is_some();
        if pressed(Modifiers::NONE, Key::ArrowUp) && !slide {
            self.zoom_keyboard(KEY_STEP);
        }
        if pressed(Modifiers::NONE, Key::ArrowDown) && !slide {
            self.zoom_keyboard(1.0 / KEY_STEP);
        }
        // A photo that failed to load has nothing to star, rotate, delete or undo;
        // the keys are taken so they do nothing.
        let writable = self.current_error().is_none();
        // Space plays and pauses a slideshow or a video, so only Ctrl+8 stars there.
        let space = pressed(Modifiers::NONE, Key::Space);
        let star = pressed(Modifiers::COMMAND, Key::Num8);
        let is_video = self.video.is_some();
        if space && slide {
            if let Some(show) = self.slideshow.as_mut() {
                show.toggle();
            }
        } else if space && is_video {
            if let Some(player) = self.video.as_mut() {
                player.toggle();
            }
        }
        if pressed(Modifiers::NONE, Key::M) {
            if let Some(player) = self.video.as_mut() {
                player.toggle_mute();
            }
        }
        if ((space && !slide && !is_video) || star) && writable {
            self.toggle_star(lib);
        }
        if pressed(Modifiers::NONE, Key::Delete) && writable {
            self.confirm_delete = true;
        }
        // Shift first: `consume_key` ignores an extra Shift, so the plain pattern would also match it.
        let rotate_ccw = pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
        let rotate_cw = pressed(Modifiers::COMMAND, Key::R);
        let redo = pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) | pressed(Modifiers::COMMAND, Key::Y);
        let undo = pressed(Modifiers::COMMAND, Key::Z);
        // A video takes no image edits.
        if writable && !is_video {
            if rotate_ccw {
                self.rotate(3);
            } else if rotate_cw {
                self.rotate(1);
            }
            if redo {
                self.redo();
            } else if undo {
                self.undo();
            }
        }
    }

    /// A row core returned for a write made outside the viewer (a caption, a date, a hide,
    /// a pasted edit log): take it, so a photo the library does not list keeps current too.
    pub fn patch_row(&mut self, row: &FileRow) {
        if let Some(r) = self.rows.get_mut(&row.id) {
            *r = row.clone();
        }
        if row.id == self.row.id {
            self.row = row.clone();
        }
    }

    /// Effects were pasted onto these photos: the current photo's edit log (and so its undo
    /// stack) is read again.
    pub fn edits_replaced(&mut self, ids: &[i64]) {
        if ids.contains(&self.row.id) {
            self.redo.clear();
            self.worker.read_edits(self.row.id);
        }
    }

    fn go_to(&mut self, lib: &Library, to: i64) {
        let to = to.clamp(0, self.ids.len() as i64 - 1) as usize;
        if to == self.index {
            return;
        }
        self.index = to;
        let id = self.ids[to];
        let warm = self.row_in(lib, id).or_else(|| self.rows.get(&id)).is_some_and(|r| self.images.fresh(id, &key_of(r)).is_some());
        self.nav = Some(Nav { id, started: Instant::now(), warm });
    }

    fn zoom_keyboard(&mut self, factor: f32) {
        // The keyboard zooms about the centre, not a stale pointer position.
        let Some(size) = self.shown.as_ref().map(|s| s.size) else { return };
        let area = self.frame_area.size();
        let wrap = self.layer_wrap(size, area, self.effective_compare());
        self.zp.zoom_toward(factor, wrap.size() / 2.0, wrap, area);
    }

    fn toggle_star(&mut self, lib: &mut Library) {
        let rating = if self.row.rating > 0 { 0 } else { 5 };
        lib.set_star(&[self.row.id], rating);
    }

    fn rotate(&mut self, turns: u8) {
        // A new edit ends whatever undo had popped.
        self.redo.clear();
        self.worker.submit(self.row.id, Action::Rotate(turns));
    }

    fn undo(&mut self) {
        let Some(popped) = self.edits.pop() else { return };
        self.redo.push(popped);
        self.worker.submit(self.row.id, Action::Undo);
    }

    fn redo(&mut self) {
        let Some(op) = self.redo.last().filter(|op| actions::can_redo(op)).cloned() else { return };
        self.redo.pop();
        self.edits.push(op.clone());
        self.worker.submit(self.row.id, Action::Redo(op));
    }

    /// Save the caption box's text if it differs from the photo's caption.
    fn commit_caption(&mut self, lib: &mut Library) {
        let id = self.row.id;
        if self.caption_for != Some(id) {
            return;
        }
        let trimmed = self.caption.trim();
        let new = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        if new == self.row.caption {
            return;
        }
        self.caption_before = Some((id, self.row.caption.clone()));
        let shown = new.clone();
        lib.patch_file(id, |f| f.caption = shown);
        self.row.caption = new.clone();
        self.worker.submit(id, Action::Caption(new));
    }

    // ── Events and state that follows the current photo ─────────────────────

    fn poll(&mut self, ctx: &egui::Context, lib: &mut Library) {
        while let Ok(event) = self.worker.events.try_recv() {
            match event {
                Event::Exif { id, info, place } => {
                    if id == self.row.id {
                        self.exif = Some(ExifData { id, info, place });
                    }
                }
                Event::Edits { id, ops } => {
                    if id == self.row.id {
                        // A video's trim, as core now has it (after a save, or one that failed).
                        if let Some(player) = self.video.as_mut().filter(|p| p.id == id && !p.trimming()) {
                            let trim = qicasa_core::edits::trim_of(&ops);
                            if player.trim() != trim {
                                player.set_trim(trim);
                            }
                        }
                        self.edits = ops;
                    }
                }
                Event::Row { what, row } => {
                    if actions::is_panel_edit(what) {
                        let changed = key_of(&row) != key_of(&self.row);
                        self.panel_edit_done(what, changed);
                    }
                    if what == "caption" {
                        lib.patch_file(row.id, |f| f.caption = row.caption.clone());
                    } else {
                        // The render changed; the rest of the row (a star set meanwhile) is left alone.
                        lib.patch_file(row.id, |f| {
                            f.hash = row.hash.clone();
                            f.edit_digest = row.edit_digest.clone();
                            f.width = row.width;
                            f.height = row.height;
                            f.orientation = row.orientation;
                            f.thumb_state = row.thumb_state;
                        });
                    }
                }
                Event::Deleted(id) => self.deleted(lib, id),
                Event::Failed { id, what, message } => {
                    eprintln!("[egui] viewer {what} failed: {message}");
                    if actions::is_panel_edit(what) {
                        self.panel_edit_failed();
                    }
                    if what == "caption" {
                        if let Some((cid, before)) = self.caption_before.take().filter(|(cid, _)| *cid == id) {
                            lib.patch_file(cid, |f| f.caption = before.clone());
                            if self.row.id == cid {
                                self.caption = before.clone().unwrap_or_default();
                                self.row.caption = before;
                            }
                        }
                    }
                }
            }
        }
        self.poll_previews(ctx);
        for (id, hash) in self.images.take_hashed() {
            // The first hash of a photo that had none; never overwrites one.
            lib.patch_file(id, |f| {
                if f.hash.is_none() {
                    f.hash = Some(hash);
                }
            });
        }
    }

    fn deleted(&mut self, lib: &mut Library, id: i64) {
        lib.remove_file(id);
        let current = self.row.id;
        self.ids.retain(|&i| i != id);
        self.rows.remove(&id);
        if self.ids.is_empty() {
            self.closing = true;
            return;
        }
        // The next photo takes the deleted one's place; past the end, the last one.
        self.index = self.ids.iter().position(|&i| i == current).unwrap_or_else(|| self.index.min(self.ids.len() - 1));
    }

    /// Follow the library's row for the current photo, and reset what belongs to one photo.
    fn sync(&mut self, lib: &Library) {
        self.find_homes(lib);
        let id = self.ids[self.index];
        if let Some(r) = self.row_in(lib, id).cloned() {
            self.rows.insert(id, r);
        }
        if let Some(r) = self.rows.get(&id) {
            self.row = r.clone();
        }
        // Undo All Edits from the menu removed the trim.
        if let Some(player) = self.video.as_mut().filter(|p| p.id == id && self.row.edit_digest.is_none() && p.trim().is_some() && !p.trimming()) {
            player.set_trim(None);
        }
        if self.seen_id != Some(id) {
            self.end_mode_for(self.seen_id);
            self.seen_id = Some(id);
            self.video = None;
            if self.row.kind == FileKind::Video {
                match qicasa_core::api::library::file_abs_path(&self.state, id) {
                    // A slideshow plays a video only while the show plays; the viewer plays it at once.
                    Ok(path) => self.video = Some(video::Player::open(id, path.into(), self.slideshow.as_ref().is_none_or(|s| s.playing), Arc::clone(&self.state))),
                    Err(e) => eprintln!("[egui] viewer: no path for video {id}: {e}"),
                }
            }
            self.zp.reset();
            self.exif = None;
            self.edits.clear();
            self.redo.clear();
            self.images.retry(id);
            self.since = Instant::now();
            self.info_for = None;
            if self.caption_for != Some(id) {
                self.caption = self.row.caption.clone().unwrap_or_default();
                self.caption_for = Some(id);
            }
        }
    }

    fn start_loads(&mut self, lib: &Library) {
        let mut wanted: Vec<(i64, RenderKey)> = Vec::new();
        let mut keep = HashSet::new();
        let mut near = vec![self.index];
        for d in 1..=PREFETCH {
            near.push(self.index + d);
            if let Some(b) = self.index.checked_sub(d) {
                near.push(b);
            }
        }
        for at in near {
            let Some(&id) = self.ids.get(at) else { continue };
            keep.insert(id);
            let row = self.row_in(lib, id).or_else(|| self.rows.get(&id));
            // A video has no rendered image to load; its player starts when it is current.
            if let Some(row) = row.filter(|r| r.kind != FileKind::Video) {
                wanted.push((id, key_of(row)));
            }
        }
        self.images.want(&wanted, &keep);
    }

    fn update_shown(&mut self) {
        let id = self.row.id;
        if self.current_error().is_some() {
            self.shown = None;
            return;
        }
        let key = key_of(&self.row);
        let Some(entry) = self.images.fresh(id, &key) else { return };
        if self.shown.as_ref().is_some_and(|s| s.id == id && s.texture.id() == entry.texture.id()) {
            return;
        }
        self.shown = Some(Shown { id, texture: entry.texture.clone(), size: entry.size, hist: entry.hist.clone() });
        self.hold = None;
        if let Some(nav) = self.nav.take().filter(|n| n.id == id) {
            eprintln!("[egui] viewer: key to photo {id} in {} ms ({})", nav.started.elapsed().as_millis(), if nav.warm { "warm" } else { "cold" });
        } else if !std::mem::replace(&mut self.open_logged, true) {
            eprintln!("[egui] viewer: opened on photo {id} in {} ms", self.opened.elapsed().as_millis());
        }
    }

    fn request_info(&mut self, ctx: &egui::Context) {
        let id = self.row.id;
        if self.info_for == Some(id) {
            return;
        }
        let waited = self.since.elapsed();
        if waited < INFO_DELAY {
            ctx.request_repaint_after(INFO_DELAY - waited);
            return;
        }
        self.info_for = Some(id);
        let loc = self.row.lat.zip(self.row.lon);
        self.worker.read_exif(id, loc);
        self.worker.read_edits(id);
    }

    // ── Drawing ─────────────────────────────────────────────────────────────

    /// Draw the viewer over everything below the title bar. Returns nothing; `close_request` says when to stop.
    pub fn show(&mut self, ui: &mut egui::Ui, lib: &mut Library, menu: &[crate::commands::Entry]) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx, lib);
        self.sync(lib);
        self.start_loads(lib);
        let arrived = self.images.drain(&ctx);
        if !arrived.is_empty() {
            self.sync(lib);
            self.start_loads(lib);
        }
        self.update_shown();
        if let Some(player) = self.video.as_mut() {
            // Decode no larger than the screen, in pixels.
            let screen = ctx.content_rect().size() * ctx.pixels_per_point();
            player.update(&ctx, (screen.x.min(3840.0) as u32, screen.y.min(2160.0) as u32));
        }
        self.faces.poll();
        self.faces.follow(self.row.id, lib.people_events);
        // A video's details come from its row; reading EXIF would load the whole file.
        if self.slideshow.is_none() && self.video.is_none() {
            self.request_info(&ctx);
        }
        self.drive_slideshow(&ctx, lib);
        self.drive_tune(&ctx);
        self.drive_tools(&ctx);
        self.drive_effects(&ctx);
        self.drive_compare(&ctx);
        if self.images.has_jobs() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        let slide = self.slideshow.is_some();
        if !slide {
            egui::Panel::right("viewer_panel")
                .exact_size(PANEL_W)
                .resizable(false)
                .frame(egui::Frame::new().fill(BG_SIDEBAR).inner_margin(egui::Margin::same(16)))
                .show(ui, |ui| {
                    let r = ui.max_rect();
                    // The info panel border, on its left.
                    ui.painter().vline(r.left() - 16.0 + 0.5, ui.clip_rect().y_range(), egui::Stroke::new(1.0, BORDER));
                    self.info_panel(ui, lib);
                });
        }
        // A slideshow overlay is plain black.
        egui::CentralPanel::default().frame(egui::Frame::new().fill(if slide { Color32::BLACK } else { OVERLAY })).show(ui, |ui| {
            self.image_area(ui, lib, menu);
        });
        self.action_bar(&ctx);
        self.slideshow_overlay(&ctx, lib);
        if self.show_compare() {
            if let Some(mode) = compare::bar(&ctx, self.frame_area, self.compare.mode) {
                self.compare.mode = mode;
            }
        }
        if self.confirm_delete {
            self.delete_modal(&ctx);
        }
        if self.confirm_clear {
            self.clear_modal(&ctx);
        }
        if self.closing {
            self.commit_caption(lib);
        }
    }

    /// The box that zoom and pan are relative to: the fitted photo, or the whole
    /// area when two panes share it. A slideshow enlarges the photo to the screen.
    fn layer_wrap(&self, size: Vec2, area: Vec2, compare: CompareMode) -> Rect {
        if compare == CompareMode::A {
            let fit = if self.slideshow.is_some() { fit_size_upscaled(size, area) } else { fit_size(size, area) };
            wrap_rect(fit, area)
        } else {
            Rect::from_min_size(Pos2::ZERO, area)
        }
    }

    fn image_area(&mut self, ui: &mut egui::Ui, lib: &Library, menu: &[crate::commands::Entry]) {
        let area = ui.max_rect();
        self.frame_area = area;
        let area_size = area.size();
        let painter = ui.painter_at(area);
        let resp = ui.interact(area, ui.scope_id().with("viewer_image"), Sense::click_and_drag());

        let editing = self.editing();
        let slide = self.slideshow.is_some();
        let compare = self.effective_compare();
        if compare != self.laid_out {
            // The zoom layer is a different box now, so its pan means something else.
            self.laid_out = compare;
            self.zp.reset();
        }
        if self.video.is_some() {
            self.video_area(ui, &painter, area, &resp, menu);
        } else if let Some((tex, size)) = self.display().map(|(t, s, _)| (t.clone(), s)) {
            let wrap = self.layer_wrap(size, area_size, compare);
            if resp.hovered() && !slide {
                let zoom = ui.input(|i| i.zoom_delta());
                if zoom != 1.0 {
                    let at = ui.input(|i| i.pointer.hover_pos()).map(|p| p - area.min - wrap.min.to_vec2()).unwrap_or(wrap.size() / 2.0);
                    self.zp.zoom_toward(zoom, at.max(Vec2::ZERO).min(wrap.size()), wrap, area_size);
                }
                if self.zp.is_zoomed() {
                    // Plain wheel pans once zoomed (what a trackpad's two-finger scroll sends).
                    let scroll = ui.input(|i| i.smooth_scroll_delta);
                    if scroll != Vec2::ZERO {
                        self.zp.pan_by(scroll, wrap, area_size);
                    }
                }
            }
            // Dragging pans only outside an edit mode, where drags belong to the tool.
            if self.zp.is_zoomed() && !editing && !slide && !self.faces.drawing() && !(ui.input(|i| i.modifiers.shift)) {
                if resp.dragged_by(egui::PointerButton::Primary) {
                    self.zp.pan_by(resp.drag_delta(), wrap, area_size);
                    ui.set_cursor_icon(egui::CursorIcon::Grabbing);
                } else if resp.hovered() {
                    ui.set_cursor_icon(egui::CursorIcon::Grab);
                }
            }
            let layer = self.zp.photo_rect(wrap).translate(area.min.to_vec2());
            let z = self.zp.zoom;
            // Where each photo goes. In a single pane the layer is the photo.
            let original = (compare == CompareMode::AB).then(|| self.row.hash.as_deref().and_then(|h| self.compare.original(self.row.id, h))).flatten();
            let left_size = original.map_or(size, |o| o.size);
            let panes = compare::layout(compare, wrap.size(), size, left_size);
            let place = |r: Rect| Rect::from_min_size(layer.min + r.min.to_vec2() * z, r.size() * z);
            let rect = if compare == CompareMode::A { layer } else { place(panes.main) };
            let tilt = match &self.mode {
                Mode::Tilt(t) => Some((t.angle, straighten_scale(t.angle, size.x, size.y))),
                _ => None,
            };
            if let Some(left) = panes.left.map(place) {
                match (compare, original) {
                    (CompareMode::AB, Some(o)) => paint_photo(&painter, o.texture.id(), left, None),
                    (CompareMode::AA, _) => paint_photo(&painter, tex.id(), left, tilt),
                    _ => {}
                }
            }
            paint_photo(&painter, tex.id(), rect, tilt);
            // The photo's own menu, on the photo and not the backdrop.
            if resp.secondary_clicked() {
                self.menu_armed = resp.interact_pointer_pos().is_some_and(|p| rect.intersect(area).contains(p));
            }
            if self.menu_armed {
                resp.context_menu(|ui| {
                    if let Some(cmd) = crate::menu_ui::show(ui, menu) {
                        self.menu_pick = Some(cmd);
                    }
                });
            }
            self.tool_overlay(ui, &painter, rect, &resp);
            if matches!(self.mode, Mode::None) && !slide {
                // The overlay is shown while the wrap is hovered: the photo, or the whole area beside another pane.
                let hover = if compare == CompareMode::A { rect.intersect(area) } else { area };
                self.face_overlay(ui, &painter, rect, hover, &resp, &lib.people);
            }
            if self.picking {
                ui.set_cursor_icon(egui::CursorIcon::Crosshair);
                if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos().filter(|p| rect.contains(*p)) {
                        let f = (p - rect.min) / rect.size();
                        self.pick_at(f.x, f.y);
                    }
                }
            }
        } else if let Some(err) = self.current_error() {
            load_failure(ui, area, err, &self.row.name);
        } else if self.since.elapsed() > SPINNER_DELAY {
            let r = Rect::from_center_size(area.center(), Vec2::splat(28.0));
            egui::Spinner::new().size(28.0).color(TEXT_MUTED).paint_at(ui, r);
        } else {
            ui.ctx().request_repaint_after(SPINNER_DELAY);
        }

        // Previous and next buttons, and the zoom badge.
        let size = Vec2::new(40.0, 48.0);
        if !editing && !slide && self.index > 0 && nav_button(ui, Rect::from_center_size(area.left_center() + Vec2::new(12.0 + size.x / 2.0, 0.0), size), "\u{2039}", "Previous photo (Left)") {
            self.go_to(lib, self.index as i64 - 1);
        }
        if !editing && !slide && self.index + 1 < self.ids.len() && nav_button(ui, Rect::from_center_size(area.right_center() - Vec2::new(12.0 + size.x / 2.0, 0.0), size), "\u{203a}", "Next photo (Right)") {
            self.go_to(lib, self.index as i64 + 1);
        }
        if self.zp.is_zoomed() {
            let text = format!("{}%", (self.zp.zoom * 100.0).round());
            let galley = painter.layout_no_wrap(text, egui::FontId::proportional(12.0), Color32::WHITE);
            let rect = Rect::from_min_size(area.min + Vec2::splat(12.0), galley.size() + Vec2::new(16.0, 10.0));
            painter.rect_filled(rect, CornerRadius::same(4), Color32::from_black_alpha(115));
            painter.galley(rect.min + Vec2::new(8.0, 5.0), galley, Color32::WHITE);
        }
    }

    /// The current video: its picture fitted to the area, and its controls when the pointer is over it.
    fn video_area(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, area: Rect, resp: &egui::Response, menu: &[crate::commands::Entry]) {
        let slide = self.slideshow.is_some();
        let Some(player) = self.video.as_mut() else { return };
        let fitted = player.frame_size().map(|size| {
            let fit = if slide { fit_size_upscaled(size, area.size()) } else { fit_size(size, area.size()) };
            wrap_rect(fit, area.size()).translate(area.min.to_vec2())
        });
        if let (Some(rect), Some(tex)) = (fitted, player.texture()) {
            paint_photo(painter, tex.id(), rect, None);
        } else if let Some(text) = player.status_text() {
            video::paint_status(painter, area, &text);
        } else if self.since.elapsed() > SPINNER_DELAY {
            let r = Rect::from_center_size(area.center(), Vec2::splat(28.0));
            egui::Spinner::new().size(28.0).color(TEXT_MUTED).paint_at(ui, r);
        }
        // In a slideshow the show's own bar is the control; elsewhere the video's bar shows
        // while the pointer is over the video, it is paused, or trim mode is open.
        let mut on_controls = false;
        let mut save = None;
        if !slide && (ui.rect_contains_pointer(area) || !player.is_playing() || player.trimming()) {
            let out = player.controls(ui, area);
            on_controls = out.hovered;
            save = out.save;
        }
        if let Some(trim) = save {
            self.save_trim(trim);
        }
        let Some(player) = self.video.as_mut() else { return };
        if resp.clicked() && !on_controls && !slide {
            player.toggle();
        }
        if resp.secondary_clicked() {
            self.menu_armed = resp.interact_pointer_pos().is_some_and(|p| fitted.is_some_and(|r| r.contains(p)));
        }
        if self.menu_armed {
            resp.context_menu(|ui| {
                if let Some(cmd) = crate::menu_ui::show(ui, menu) {
                    self.menu_pick = Some(cmd);
                }
            });
        }
    }

    /// Store the current video's trim (`None` for the whole clip) and leave trim mode.
    pub(super) fn save_trim(&mut self, trim: Option<(i64, i64)>) {
        let Some(player) = self.video.as_mut() else { return };
        player.set_trim(trim);
        self.worker.submit(player.id, Action::Trim(trim));
    }

    fn delete_modal(&mut self, ctx: &egui::Context) {
        let spec = crate::modal::Spec { title: "Delete photo", width: 340.0, buttons: &crate::modal::YES_NO, enter: Some(0) };
        match crate::modal::show(ctx, egui::Id::unique("viewer_delete"), &spec, |ui| {
            ui.label(format!("Move {} to the system trash?", self.row.name));
        }) {
            crate::modal::Outcome::Button(0) => {
                self.confirm_delete = false;
                self.worker.submit(self.row.id, Action::Delete);
            }
            crate::modal::Outcome::Open => {}
            _ => self.confirm_delete = false,
        }
    }
}

/// The folder of each of `ids` that is in a loaded section.
fn homes_of(lib: &Library, ids: &[i64]) -> HashMap<i64, i64> {
    let want: HashSet<i64> = ids.iter().copied().collect();
    let mut homes = HashMap::new();
    for s in &lib.sections {
        let Some(files) = &s.files else { continue };
        for f in files {
            if want.contains(&f.id) {
                homes.insert(f.id, s.row.folder_id);
            }
        }
    }
    homes
}

/// Previous and next button: a dim chip with a large arrow glyph. True when clicked.
fn nav_button(ui: &mut egui::Ui, rect: Rect, glyph: &str, tip: &str) -> bool {
    let resp = ui.interact(rect, ui.scope_id().with(glyph), Sense::click()).on_hover_text(tip);
    let bg = if resp.hovered() { Color32::from_black_alpha(178) } else { Color32::from_black_alpha(115) };
    ui.painter().rect_filled(rect, CornerRadius::same(4), bg);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, glyph, egui::FontId::proportional(32.0), Color32::WHITE);
    resp.clicked()
}

/// The failure block.
fn load_failure(ui: &mut egui::Ui, area: Rect, err: &LoadError, name: &str) {
    let warning = Color32::from_rgb(0xdc, 0xdc, 0xaa);
    let mut inner = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(area.center(), Vec2::new(360.0, 160.0))).layout(egui::Layout::top_down(egui::Align::Center)));
    inner.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        match err {
            LoadError::Missing(n) => {
                ui.label(egui::RichText::new("\u{1F5D1}").size(28.0).color(TEXT_MUTED));
                ui.label(egui::RichText::new(if n.is_empty() { name } else { n }).size(13.0).color(TEXT_DIM));
                ui.label(egui::RichText::new("THE ORIGINAL IS NO LONGER ON DISK. IT HAS BEEN REMOVED FROM THE LIBRARY.").size(10.0).strong().color(TEXT_MUTED).extra_letter_spacing(0.5));
            }
            LoadError::Other(message) => {
                ui.label(egui::RichText::new("Failed to load photo").size(12.0).color(warning));
                ui.label(egui::RichText::new(message.to_uppercase()).size(10.0).strong().color(TEXT_MUTED).extra_letter_spacing(0.5));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use qicasa_core::types::{FileKind, ThumbState};

    fn row(id: i64, kind: FileKind) -> FileRow {
        FileRow {
            duration_ms: None,
            id,
            name: format!("{id}.jpg"),
            mtime: 0,
            taken_at: None,
            rating: 0,
            caption: None,
            kind,
            thumb_state: ThumbState::Generated,
            hash: None,
            width: None,
            height: None,
            orientation: None,
            edit_digest: None,
            lat: None,
            lon: None,
            hidden: false,
            date_override: None,
            tags: vec![],
            file_tags: vec![],
            location_source: None,
        }
    }

    fn ids(rows: &[FileRow]) -> Vec<i64> {
        rows.iter().map(|r| r.id).collect()
    }

    #[test]
    fn the_viewer_never_stops_on_an_unsupported_file() {
        let list = vec![row(1, FileKind::SupportedImage), row(2, FileKind::Unsupported), row(3, FileKind::SupportedImage), row(4, FileKind::Unsupported)];
        // Opening photo 3: the list is [1, 3] and photo 3 is its second.
        let (rows, at) = viewable(list.clone(), 2).unwrap();
        assert_eq!((ids(&rows), at), (vec![1, 3], 1));
        // Asked for a raw (a slideshow starting at index 1): the next real photo.
        let (rows, at) = viewable(list.clone(), 1).unwrap();
        assert_eq!((ids(&rows), at), (vec![1, 3], 1));
        // Asked for a raw with nothing after it: the one before.
        let (rows, at) = viewable(list.clone(), 3).unwrap();
        assert_eq!((ids(&rows), at), (vec![1, 3], 1));
        assert!(viewable(list.clone(), 9).is_none());
        assert!(viewable(vec![row(5, FileKind::Unsupported)], 0).is_none());
        // Videos stay in the list and open where they are.
        let list = vec![row(1, FileKind::Video), row(2, FileKind::Unsupported), row(3, FileKind::Video)];
        let (rows, at) = viewable(list, 2).unwrap();
        assert_eq!((ids(&rows), at), (vec![1, 3], 1));
    }
}
