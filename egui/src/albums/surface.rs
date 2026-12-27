//! The page that shows one album, auto album or tag: a flat, wrapping grid of its
//! photos. An album lists its photos in album order and keeps a cell for a photo it
//! cannot find ("Missing", never selectable and never in the viewer's list); an auto
//! album or a tag is a search result. Selection, keys and the right-click menu work as on the folder grid.
//!
//! Rows come from core on a background thread and are kept in step with the library
//! afterwards (a star, a rotate, a caption written elsewhere changes the row here too).

use std::sync::mpsc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Key, Modifiers, Rect, Sense, Stroke, Vec2};
use qicasa_core::api;
use qicasa_core::db::SearchFilter;
use qicasa_core::types::{FileRow, ThumbState};

use super::Source;
use crate::commands::{Entry as MenuEntry, ThumbCaption};
use crate::grid::{cell_row_height, cell_size, paint_photo, photo_tooltip, selectable, Paint, Pick, PAD};
use crate::library::Library;
use crate::selection::{click_mode, range_ids, ClickMode, Held, PhotoDrag, Selection};
use crate::style::*;
use crate::thumbs::{Job, Requests, Textures};

/// One cell of the page: a photo, or (albums only) a hash with no file behind it.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub row: Option<FileRow>,
}

type Fetched = (u64, Result<Vec<Entry>, String>);

/// Builds a photo's right-click menu: see `Draw::menu`.
pub type SurfaceMenu<'a> = dyn Fn(&[FileRow], &[i64], &FileRow) -> Vec<MenuEntry> + 'a;

/// What `show` draws with besides the library.
pub struct Draw<'a, 'b> {
    pub tex: &'a mut Textures,
    pub reqs: &'a mut Requests,
    pub frame: u64,
    pub caption: ThumbCaption,
    pub thumb_px: u32,
    /// Builds a photo's right-click menu from the photos an action covers: the rows this page
    /// has, the ids of held photos it does not have, and the photo clicked.
    pub menu: &'b SurfaceMenu<'b>,
}

/// Where the library had got to when this page last looked, so a change is noticed once.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Seen {
    lib: usize,
    albums: usize,
    tags: usize,
    auto: usize,
}

#[derive(Clone, Copy)]
enum Jump {
    Top,
    Offset(f32),
    /// Scroll just far enough to show this entry.
    Entry(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Nav {
    Left,
    Right,
    Up,
    Down,
    First,
    Last,
}

pub struct SurfacePage {
    pub source: Option<Source>,
    entries: Vec<Entry>,
    loaded: bool,
    gen: u64,
    tx: mpsc::Sender<Fetched>,
    rx: mpsc::Receiver<Fetched>,
    pub selection: Selection,
    /// Bumped whenever the entries or their rows change, so the app re-reads the selected rows.
    pub version: usize,
    seen: Seen,
    jump: Option<Jump>,
    offset_y: f32,
    height: f32,
    cols: usize,
    /// A photo to open in the viewer: its index among the resolved photos, in page order.
    pub open_request: Option<usize>,
    /// Commands picked from a photo's right-click menu; the app runs them.
    pub commands: Vec<Pick>,
}

impl SurfacePage {
    pub fn new(held: Held) -> Self {
        let (tx, rx) = mpsc::channel();
        SurfacePage {
            source: None,
            entries: Vec::new(),
            loaded: false,
            gen: 0,
            tx,
            rx,
            selection: Selection::sharing(held),
            version: 0,
            seen: Seen::default(),
            jump: None,
            offset_y: 0.0,
            height: 600.0,
            cols: 1,
            open_request: None,
            commands: Vec::new(),
        }
    }

    /// Show `source`: start reading its photos, from the top, with nothing selected.
    pub fn open(&mut self, source: Source, lib: &Library, ctx: &egui::Context) {
        self.entries.clear();
        self.loaded = false;
        self.selection.clear();
        self.jump = Some(Jump::Top);
        self.seen = Seen { lib: lib.version, albums: lib.albums_events, tags: lib.tags_version, auto: lib.auto_version };
        self.source = Some(source);
        self.version += 1;
        self.fetch(lib, ctx);
    }

    /// Read the page's photos again, keeping the selection and scroll (a search after the viewer closes).
    pub fn refresh(&mut self, lib: &Library, ctx: &egui::Context) {
        self.fetch(lib, ctx);
    }

    /// An album was renamed: the page keeps its photos and takes the new name.
    pub fn renamed(&mut self, name: &str) {
        if let Some(Source::Album { name: n, .. }) = self.source.as_mut() {
            *n = name.to_owned();
        }
    }

    fn fetch(&mut self, lib: &Library, ctx: &egui::Context) {
        let Some(source) = self.source.clone() else { return };
        self.gen += 1;
        let (gen, state, tx, ctx) = (self.gen, lib.state(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let plain = |rows: Vec<FileRow>| -> Vec<Entry> { rows.into_iter().map(|r| Entry { name: r.name.clone(), row: Some(r) }).collect() };
            let result = match &source {
                Source::Album { id, .. } => api::albums::album_files(&state, id.clone()).map(|rows| rows.into_iter().map(|r| Entry { name: r.name, row: r.row }).collect()),
                Source::Auto(a) => api::library::search_files(&state, a.filter()).map(plain),
                Source::Tag(t) => api::library::search_files(&state, SearchFilter { tag: Some(t.clone()), ..SearchFilter::default() }).map(plain),
                Source::Place(p) => api::places::list_files_in_place(&state, p.clone()).map(plain),
                Source::Search(spec) => api::library::search_files(&state, spec.filter()).map(plain),
            };
            if let Err(e) = &result {
                eprintln!("[egui] reading the page failed: {e}");
            }
            let _ = tx.send((gen, result));
            ctx.request_repaint();
        });
    }

    /// Take what the background read returned and follow the library: re-read when the album or
    /// tag changed, and refresh the rows the library has newer copies of.
    pub fn poll(&mut self, lib: &Library, ctx: &egui::Context) {
        let Some(source) = self.source.clone() else { return };
        while let Ok((gen, result)) = self.rx.try_recv() {
            if gen != self.gen {
                continue;
            }
            // A failed read leaves the page empty.
            self.entries = result.unwrap_or_default();
            self.loaded = true;
            self.version += 1;
            let present: std::collections::HashSet<i64> = self.entries.iter().filter_map(|e| e.row.as_ref().map(|r| r.id)).collect();
            if self.selection.current().iter().any(|id| !present.contains(id)) {
                self.selection.retain(|id| present.contains(&id));
            }
        }
        let reread = match source {
            Source::Album { .. } => self.seen.albums != lib.albums_events,
            Source::Tag(_) => self.seen.tags != lib.tags_version,
            // A search follows a write the way an auto album does: a star or caption can change what matches.
            // A place's photos change when a location is written, which patches the library the same way.
            Source::Auto(_) | Source::Search(_) | Source::Place(_) => self.seen.auto != lib.auto_version,
        };
        self.seen.albums = lib.albums_events;
        self.seen.tags = lib.tags_version;
        self.seen.auto = lib.auto_version;
        if reread {
            self.fetch(lib, ctx);
        }
        if self.seen.lib != lib.version && lib.listed() && self.loaded {
            self.seen.lib = lib.version;
            let ids: Vec<i64> = self.entries.iter().filter_map(|e| e.row.as_ref().map(|r| r.id)).collect();
            let fresh: std::collections::HashMap<i64, &FileRow> = lib.files_by_id(&ids).into_iter().map(|r| (r.id, r)).collect();
            let mut changed = false;
            for e in &mut self.entries {
                if let Some(row) = e.row.as_mut() {
                    if let Some(new) = fresh.get(&row.id) {
                        if !same_row(row, new) {
                            *row = (*new).clone();
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                self.version += 1;
            }
        }
    }

    /// A row core returned for a write: replace this page's copy.
    pub fn patch_row(&mut self, new: &FileRow) {
        for e in &mut self.entries {
            if let Some(row) = e.row.as_mut().filter(|r| r.id == new.id) {
                *row = new.clone();
                self.version += 1;
            }
        }
    }

    /// A photo went to the trash: drop it from the page and the selection.
    pub fn remove_file(&mut self, id: i64) {
        let before = self.entries.len();
        self.entries.retain(|e| e.row.as_ref().is_none_or(|r| r.id != id));
        if self.entries.len() != before {
            self.version += 1;
        }
        self.selection.forget(id);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The photos of the page that can be viewed and selected, in page order: missing entries
    /// and unsupported files left out.
    pub fn resolved(&self) -> Vec<FileRow> {
        self.entries.iter().filter_map(|e| e.row.as_ref().filter(|r| selectable(r)).cloned()).collect()
    }

    fn resolved_ids(&self) -> Vec<i64> {
        self.entries.iter().filter_map(|e| e.row.as_ref().filter(|r| selectable(r)).map(|r| r.id)).collect()
    }

    /// A page that already holds `rows`, for the tests of what the Places pane pins.
    #[cfg(test)]
    pub fn with_rows(rows: Vec<FileRow>) -> SurfacePage {
        let mut p = SurfacePage::new(Held::default());
        p.entries = rows.into_iter().map(|r| Entry { name: r.name.clone(), row: Some(r) }).collect();
        p.loaded = true;
        p
    }

    /// Every photo the page holds, in page order (the Places pane pins the located ones).
    pub fn rows_iter(&self) -> impl Iterator<Item = &FileRow> {
        self.entries.iter().filter_map(|e| e.row.as_ref())
    }

    /// The rows of `ids`, in the order given.
    pub fn rows_of(&self, ids: &[i64]) -> Vec<FileRow> {
        ids.iter().filter_map(|id| self.entries.iter().find_map(|e| e.row.as_ref().filter(|r| r.id == *id))).cloned().collect()
    }

    pub fn select_all(&mut self) {
        let ids = self.resolved_ids();
        if !ids.is_empty() {
            self.selection.set_all(ids);
        }
    }

    pub fn select_starred(&mut self) {
        let ids: Vec<i64> = self.entries.iter().filter_map(|e| e.row.as_ref()).filter(|r| selectable(r) && r.rating > 0).map(|r| r.id).collect();
        if !ids.is_empty() {
            self.selection.set_all(ids);
        }
    }

    pub fn invert_selection(&mut self) {
        let ids: Vec<i64> = self.resolved_ids().into_iter().filter(|id| !self.selection.contains(*id)).collect();
        self.selection.set_all(ids);
    }

    /// Open the viewer on the focused photo (Enter, View and Edit).
    pub fn open_focus(&mut self) {
        let Some(focus) = self.selection.focus() else { return };
        self.open_request = self.resolved_ids().iter().position(|id| *id == focus);
    }

    /// Select `id` alone and bring it into view: where the page lands when the viewer closes.
    pub fn reveal(&mut self, id: i64) {
        if let Some(at) = self.entries.iter().position(|e| e.row.as_ref().is_some_and(|r| r.id == id)) {
            self.selection.replace(id);
            self.jump = Some(Jump::Entry(at));
        }
    }

    /// Arrow keys and Home/End. Does nothing while a text field has the focus.
    pub fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let presses = |k: Key| ctx.input(|i| i.events.iter().filter(|e| matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. } if *key == k && !modifiers.any())).count()) as i32;
        let (down, up) = (presses(Key::PageDown), presses(Key::PageUp));
        if down + up > 0 {
            ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::PageDown);
                i.consume_key(Modifiers::NONE, Key::PageUp);
            });
            let base = match self.jump {
                Some(Jump::Offset(y)) => y,
                _ => self.offset_y,
            };
            self.jump = Some(Jump::Offset(crate::grid::page_target(base, self.height, down - up)));
        }
        let keys = [(Key::ArrowLeft, Nav::Left), (Key::ArrowRight, Nav::Right), (Key::ArrowUp, Nav::Up), (Key::ArrowDown, Nav::Down), (Key::Home, Nav::First), (Key::End, Nav::Last)];
        for (key, nav) in keys {
            for (mods, extend) in [(Modifiers::SHIFT, true), (Modifiers::NONE, false)] {
                if ctx.input_mut(|i| i.consume_key(mods, key)) {
                    self.navigate(nav, extend);
                }
            }
        }
    }

    fn navigate(&mut self, nav: Nav, extend: bool) {
        let resolved: Vec<bool> = self.entries.iter().map(|e| e.row.as_ref().is_some_and(selectable)).collect();
        let from = self.selection.focus().and_then(|id| self.entries.iter().position(|e| e.row.as_ref().is_some_and(|r| r.id == id)));
        let Some(to) = step(&resolved, self.cols, from, nav) else { return };
        let Some(id) = self.entries[to].row.as_ref().map(|r| r.id) else { return };
        if extend {
            let anchor = self.selection.anchor().or(self.selection.focus());
            let ids = range_ids(&self.resolved_ids(), anchor, id);
            if self.selection.anchor().is_none() {
                if let Some(a) = anchor {
                    self.selection.replace(a);
                }
            }
            if !ids.is_empty() {
                self.selection.set_range(ids);
            }
        } else {
            self.selection.replace(id);
        }
        self.jump = Some(Jump::Entry(to));
    }

    fn click(&mut self, id: i64, mode: ClickMode) {
        match mode {
            ClickMode::Replace => self.selection.replace(id),
            ClickMode::Toggle => self.selection.toggle(id),
            ClickMode::Range => {
                let ids = range_ids(&self.resolved_ids(), self.selection.anchor(), id);
                if !ids.is_empty() {
                    self.selection.set_range(ids);
                }
            }
        }
    }

    /// One line of state for the smoke script.
    pub fn summary(&self) -> String {
        let missing = self.entries.iter().filter(|e| e.row.is_none()).count();
        let names: Vec<&str> = self.entries.iter().take(8).map(|e| e.name.as_str()).collect();
        format!(
            "src={} entries={} missing={missing} loaded={} sel={} first={names:?}",
            self.source.as_ref().map(Source::summary).unwrap_or_default(),
            self.entries.len(),
            self.loaded,
            self.selection.len()
        )
    }

    /// Draw the page: the title bar of an auto album or tag, then the grid (or the empty note).
    pub fn show(&mut self, ui: &mut egui::Ui, draw: Draw) {
        let Draw { tex, reqs, frame, caption, thumb_px, menu } = draw;
        if let Some(title) = self.source.as_ref().and_then(Source::title) {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 33.0), Sense::hover());
            let font = FontId::new(13.0, FontFamily::Name(WORDMARK.into()));
            ui.painter().text(rect.left_center() + Vec2::new(12.0, 0.0), egui::Align2::LEFT_CENTER, title, font, TEXT);
            ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, BORDER));
        }
        if self.entries.is_empty() {
            if self.loaded {
                let text = if matches!(self.source, Some(Source::Album { .. })) { "This album has no photos yet." } else { "No photos match the current filter." };
                ui.centered_and_justified(|ui| {
                    ui.label(egui::RichText::new(text).size(13.0).color(TEXT_MUTED));
                });
            }
            reqs.visible(Vec::new(), None);
            tex.set_wanted(Vec::new());
            return;
        }
        let cell = cell_size(thumb_px);
        let row_h = cell_row_height(cell, caption);
        self.cols = (((ui.available_width() - 14.0) / cell).floor() as usize).max(1);
        let cols = self.cols;
        let n_rows = self.entries.len().div_ceil(cols);
        self.height = ui.available_height();
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        match self.jump.take() {
            Some(Jump::Top) => area = area.vertical_scroll_offset(0.0),
            Some(Jump::Offset(y)) => area = area.vertical_scroll_offset(y),
            Some(Jump::Entry(i)) => {
                let (top, bottom) = ((i / cols) as f32 * row_h, (i / cols + 1) as f32 * row_h);
                if top < self.offset_y {
                    area = area.vertical_scroll_offset(top);
                } else if bottom > self.offset_y + self.height {
                    area = area.vertical_scroll_offset(bottom - self.height);
                }
            }
            None => {}
        }
        let selection = &self.selection;
        let entries = &self.entries;
        let mut clicked: Option<(i64, ClickMode)> = None;
        let mut double_clicked: Option<i64> = None;
        let mut right_clicked: Option<i64> = None;
        let mut background = false;
        let mut picked: Vec<Pick> = Vec::new();
        let mut wanted: Vec<Job> = Vec::new();
        let mut generate: Vec<i64> = Vec::new();
        let mut offset_y = self.offset_y;
        let resolved_ids = self.resolved_ids();
        area.show_viewport(ui, |ui, viewport| {
            ui.set_height(n_rows as f32 * row_h);
            let origin = ui.max_rect().min;
            let painter = ui.painter().clone();
            offset_y = viewport.min.y;
            // Behind every cell, so a click that lands on no photo clears the selection.
            let backdrop = Rect::from_min_size(origin + viewport.min.to_vec2(), viewport.size());
            if ui.interact(backdrop, ui.scope_id().with("backdrop"), Sense::click()).clicked() {
                background = true;
            }
            let first = (viewport.min.y / row_h).floor().max(0.0) as usize;
            let last = ((viewport.max.y / row_h).ceil() as usize).min(n_rows);
            for r in first..last {
                let top = origin.y + r as f32 * row_h;
                for (c, e) in entries.iter().skip(r * cols).take(cols).enumerate() {
                    let cell_rect = Rect::from_min_size(egui::pos2(origin.x + c as f32 * cell, top), Vec2::splat(cell));
                    let wrap = cell_rect.shrink(PAD);
                    let Some(f) = &e.row else {
                        paint_missing(&painter, wrap, &e.name, caption);
                        continue;
                    };
                    let mut painter = painter.clone();
                    if f.hidden {
                        painter.set_opacity(0.55);
                    }
                    // An unsupported file takes the click and does nothing with it, and cannot be dragged.
                    let live = selectable(f);
                    let resp = ui.interact(cell_rect, ui.scope_id().with(("cell", f.id)), if live { Sense::click_and_drag() } else { Sense::click() });
                    if live {
                        if resp.drag_started() {
                            resp.dnd_set_drag_payload(PhotoDrag(selection.drag_ids(f.id)));
                        }
                        if resp.double_clicked() {
                            double_clicked = Some(f.id);
                        } else if resp.clicked() {
                            clicked = Some((f.id, click_mode(ui.input(|i| i.modifiers))));
                        }
                        if resp.secondary_clicked() {
                            right_clicked = Some(f.id);
                        }
                    }
                    let resp = resp.on_hover_text(photo_tooltip(ui, wrap, f));
                    if live {
                        resp.context_menu(|ui| {
                            let ids: Vec<i64> = if selection.contains(f.id) { selection.ids() } else { vec![f.id] };
                            let rows: Vec<FileRow> = ids.iter().filter_map(|id| entries.iter().find_map(|e| e.row.as_ref().filter(|r| r.id == *id))).cloned().collect();
                            // Held photos this page does not list are the app's to resolve.
                            let elsewhere: Vec<i64> = ids.iter().copied().filter(|id| !rows.iter().any(|r| r.id == *id)).collect();
                            if let Some(cmd) = crate::menu_ui::show(ui, &menu(&rows, &elsewhere, f)) {
                                picked.push(Pick { cmd, folder: None, photo: Some(f.id) });
                            }
                        });
                    }
                    if paint_photo(&painter, wrap, f, selection.contains(f.id), resp.hovered(), caption, tex, frame) == Paint::Wanted {
                        wanted.push(tex.job_for(f));
                    }
                }
            }
            // Photos on or near the screen that core has not generated a thumbnail for, and two
            // screens of prefetch below, queued under what is visible.
            let near_first = ((viewport.min.y - cell * 3.0) / row_h).floor().max(0.0) as usize;
            let near_last = (((viewport.max.y + cell * 3.0) / row_h).ceil() as usize).min(n_rows);
            for e in entries.iter().skip(near_first * cols).take((near_last - near_first) * cols) {
                if let Some(f) = e.row.as_ref().filter(|f| selectable(f) && f.thumb_state != ThumbState::Generated) {
                    generate.push(f.id);
                }
            }
            let below_last = (((viewport.max.y + viewport.height() * 2.0) / row_h).ceil() as usize).min(n_rows);
            let mut prefetch = Vec::new();
            for e in entries.iter().skip(last * cols).take(below_last.saturating_sub(last) * cols) {
                if let Some(f) = e.row.as_ref().filter(|f| selectable(f) && !tex.has(f.id) && !tex.failed(f.id)) {
                    prefetch.push(tex.job_for(f));
                }
            }
            prefetch.reverse();
            wanted.reverse();
            prefetch.append(&mut wanted);
            wanted = prefetch;
        });
        self.offset_y = offset_y;
        self.commands.extend(picked);
        if let Some(id) = right_clicked.filter(|id| !self.selection.contains(*id)) {
            self.click(id, ClickMode::Replace);
        }
        if let Some(id) = double_clicked {
            self.click(id, ClickMode::Replace);
            self.open_request = resolved_ids.iter().position(|i| *i == id);
            ui.ctx().request_repaint();
        } else if let Some((id, mode)) = clicked {
            self.click(id, mode);
        } else if background {
            self.selection.clear();
        }
        tex.set_wanted(wanted);
        reqs.visible(generate, None);
    }
}

/// Two rows that mean the same to the page: nothing it shows or acts on differs.
fn same_row(a: &FileRow, b: &FileRow) -> bool {
    let shown = |r: &FileRow| (r.rating, r.hidden, r.caption.clone(), r.tags.clone(), r.file_tags.clone(), r.edit_digest.clone(), r.hash.clone(), r.thumb_state, r.mtime, r.name.clone());
    let placed = |r: &FileRow| (r.orientation, r.lat.map(f64::to_bits), r.lon.map(f64::to_bits), r.width, r.height);
    shown(a) == shown(b) && placed(a) == placed(b)
}

/// Where an arrow key or Home/End takes the selection, over entries of which `resolved[i]` have
/// a photo. Missing cells are skipped; `None` means stay. With nothing selected any key lands on
/// the first photo.
pub fn step(resolved: &[bool], cols: usize, from: Option<usize>, nav: Nav) -> Option<usize> {
    let n = resolved.len();
    let first = resolved.iter().position(|r| *r);
    let last = resolved.iter().rposition(|r| *r);
    let forward = |i: usize| (i..n).find(|j| resolved[*j]);
    let backward = |i: usize| (0..=i).rev().find(|j| resolved[*j]);
    match (from, nav) {
        (_, Nav::First) => first,
        (_, Nav::Last) => last,
        (None, _) => first,
        (Some(i), Nav::Right) => forward(i + 1).or(Some(i)),
        (Some(i), Nav::Left) => i.checked_sub(1).and_then(backward).or(Some(i)),
        (Some(i), Nav::Down) => {
            let target = if i + cols < n {
                i + cols
            } else if i / cols < (n - 1) / cols {
                // A short last row sits below: go to its end.
                n - 1
            } else {
                return Some(i);
            };
            forward(target).or_else(|| backward(target)).or(Some(i))
        }
        (Some(i), Nav::Up) => {
            if i < cols {
                return Some(i);
            }
            backward(i - cols).or_else(|| forward(i - cols)).or(Some(i))
        }
    }
}

/// `MissingPhotoCell`: a muted frame with a bin and "MISSING" in place of the thumbnail.
fn paint_missing(painter: &egui::Painter, wrap: Rect, name: &str, caption: ThumbCaption) {
    let mut painter = painter.clone();
    painter.set_opacity(0.7);
    let radius = CornerRadius::same(3);
    painter.rect_filled(wrap, radius, BG_HOVER);
    painter.rect_stroke(wrap, radius, Stroke::new(1.0, BORDER_LIGHT), egui::StrokeKind::Inside);
    let c = wrap.center() - Vec2::new(0.0, 8.0);
    let s = Stroke::new(1.6, TEXT_MUTED);
    // A bin: lid, handle, body.
    painter.line_segment([c + Vec2::new(-9.0, -7.0), c + Vec2::new(9.0, -7.0)], s);
    painter.line(vec![c + Vec2::new(-3.0, -7.0), c + Vec2::new(-3.0, -10.0), c + Vec2::new(3.0, -10.0), c + Vec2::new(3.0, -7.0)], s);
    painter.line(vec![c + Vec2::new(-7.0, -7.0), c + Vec2::new(-6.0, 9.0), c + Vec2::new(6.0, 9.0), c + Vec2::new(7.0, -7.0)], s);
    painter.line_segment([c + Vec2::new(0.0, -3.0), c + Vec2::new(0.0, 5.0)], Stroke::new(1.2, TEXT_MUTED));
    painter.text(egui::pos2(wrap.center().x, c.y + 22.0), egui::Align2::CENTER_CENTER, "MISSING", FontId::proportional(10.0), TEXT_MUTED);
    if caption != ThumbCaption::None {
        // The caption line keeps its place; only the filename mode has text to put in it (`MissingPhotoCell`).
        if caption == ThumbCaption::Filename {
            let mut job = egui::text::LayoutJob::simple(name.to_owned(), FontId::proportional(11.0), TEXT_DIM, wrap.width());
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
            job.wrap.overflow_character = Some('\u{2026}');
            let galley = painter.layout_job(job);
            let at = egui::pos2(wrap.center().x - galley.size().x / 2.0, wrap.bottom() + 4.0 + 7.0 - galley.size().y / 2.0);
            painter.galley(at, galley, Color32::PLACEHOLDER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(n: usize) -> Vec<bool> {
        vec![true; n]
    }

    #[test]
    fn a_key_with_nothing_selected_lands_on_the_first_photo() {
        for nav in [Nav::Left, Nav::Right, Nav::Up, Nav::Down] {
            assert_eq!(step(&all(5), 3, None, nav), Some(0));
        }
        assert_eq!(step(&[false, true, true], 3, None, Nav::Right), Some(1));
        assert_eq!(step(&[], 3, None, Nav::Right), None);
    }

    #[test]
    fn left_and_right_stop_at_the_ends() {
        let r = all(4);
        assert_eq!(step(&r, 2, Some(1), Nav::Right), Some(2));
        assert_eq!(step(&r, 2, Some(3), Nav::Right), Some(3));
        assert_eq!(step(&r, 2, Some(0), Nav::Left), Some(0));
        assert_eq!(step(&r, 2, Some(2), Nav::Left), Some(1));
    }

    #[test]
    fn up_and_down_move_a_row_and_a_short_last_row_is_reached() {
        let r = all(8);
        assert_eq!(step(&r, 3, Some(1), Nav::Down), Some(4));
        assert_eq!(step(&r, 3, Some(4), Nav::Up), Some(1));
        assert_eq!(step(&r, 3, Some(1), Nav::Up), Some(1));
        // Row 2 holds entries 6 and 7 only: down from 5 goes to the end of it.
        assert_eq!(step(&r, 3, Some(5), Nav::Down), Some(7));
        assert_eq!(step(&r, 3, Some(7), Nav::Down), Some(7));
    }

    #[test]
    fn missing_cells_are_skipped_but_still_take_a_place() {
        let r = [true, false, true, true];
        assert_eq!(step(&r, 4, Some(0), Nav::Right), Some(2));
        assert_eq!(step(&r, 4, Some(2), Nav::Left), Some(0));
        // Down from entry 0 lands on entry 2 when 1 + 1 = 2 columns wide and the cell below is missing.
        assert_eq!(step(&r, 2, Some(0), Nav::Down), Some(2));
        assert_eq!(step(&[true, true, false, true], 2, Some(1), Nav::Down), Some(3));
        assert_eq!(step(&[true, false, false], 1, Some(0), Nav::Down), Some(0));
    }

    #[test]
    fn home_and_end_go_to_the_first_and_last_photo() {
        let r = [false, true, true, false];
        assert_eq!(step(&r, 2, Some(2), Nav::First), Some(1));
        assert_eq!(step(&r, 2, Some(1), Nav::Last), Some(2));
    }

    fn entry(id: i64) -> Entry {
        let row = qicasa_core::types::FileRow {
            duration_ms: None,
            id,
            name: format!("{id}.jpg"),
            mtime: 0,
            taken_at: None,
            rating: 0,
            caption: None,
            kind: qicasa_core::types::FileKind::SupportedImage,
            thumb_state: ThumbState::Generated,
            hash: Some(format!("h{id}")),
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
        };
        Entry { name: row.name.clone(), row: Some(row) }
    }

    fn page_with(ids: &[Option<i64>]) -> SurfacePage {
        let mut p = SurfacePage::new(Held::default());
        p.entries = ids.iter().map(|id| match id {
            Some(id) => entry(*id),
            None => Entry { name: "gone.jpg".into(), row: None },
        }).collect();
        p.loaded = true;
        p
    }

    #[test]
    fn missing_entries_never_reach_the_viewer_or_select_all() {
        let mut p = page_with(&[Some(1), None, Some(2)]);
        assert_eq!(p.resolved().iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2]);
        p.select_all();
        assert_eq!(p.selection.ids(), [1, 2]);
        p.selection.replace(2);
        p.open_focus();
        // The viewer's list leaves the missing cell out, so photo 2 is its second.
        assert_eq!(p.open_request, Some(1));
    }

    #[test]
    fn invert_and_starred_work_on_the_resolved_photos() {
        let mut p = page_with(&[Some(1), Some(2), None, Some(3)]);
        p.entries[1].row.as_mut().unwrap().rating = 5;
        p.select_starred();
        assert_eq!(p.selection.ids(), [2]);
        p.invert_selection();
        assert_eq!(p.selection.ids(), [1, 3]);
    }

    #[test]
    fn a_trashed_photo_leaves_the_page_and_the_selection() {
        let mut p = page_with(&[Some(1), Some(2)]);
        p.selection.replace(2);
        p.remove_file(2);
        assert_eq!(p.len(), 1);
        assert!(p.selection.is_empty());
    }

    #[test]
    fn a_written_row_replaces_the_pages_copy() {
        let mut p = page_with(&[Some(1)]);
        let before = p.version;
        let mut row = p.entries[0].row.clone().unwrap();
        row.tags = vec!["beach".into()];
        p.patch_row(&row);
        assert_eq!(p.entries[0].row.as_ref().unwrap().tags, ["beach"]);
        assert!(p.version > before);
        assert!(!same_row(&p.entries[0].row.clone().unwrap(), &entry(1).row.unwrap()));
    }

    fn unsupported(id: i64) -> Entry {
        let mut e = entry(id);
        e.row.as_mut().unwrap().kind = qicasa_core::types::FileKind::Unsupported;
        e
    }

    #[test]
    fn unsupported_files_are_not_selected_opened_or_walked_to() {
        let mut p = page_with(&[Some(1)]);
        p.entries.push(unsupported(2));
        p.entries.push(entry(3));
        assert_eq!(p.resolved().iter().map(|r| r.id).collect::<Vec<_>>(), [1, 3]);
        p.select_all();
        assert_eq!(p.selection.ids(), [1, 3]);
        p.selection.replace(3);
        p.open_focus();
        // The viewer's list is [1, 3]: photo 3 is its second.
        assert_eq!(p.open_request, Some(1));
        // Arrow keys step over the cell as they do over a missing one.
        let usable: Vec<bool> = p.entries.iter().map(|e| e.row.as_ref().is_some_and(selectable)).collect();
        assert_eq!(step(&usable, 3, Some(0), Nav::Right), Some(2));
        assert_eq!(step(&usable, 3, Some(2), Nav::Left), Some(0));
        // A range and Invert skip it as well.
        p.selection.replace(1);
        p.invert_selection();
        assert_eq!(p.selection.ids(), [3]);
    }

    #[test]
    fn held_photos_survive_opening_a_page_and_a_vanished_read() {
        let held = Held::default();
        let mut p = SurfacePage::new(held.clone());
        let mut other = Selection::sharing(held);
        other.replace(40);
        other.toggle_hold(&[]);
        p.entries = vec![entry(1)];
        p.loaded = true;
        p.selection.replace(1);
        assert_eq!(p.selection.ids(), [40, 1]);
        p.selection.clear();
        assert_eq!(p.selection.ids(), [40]);
        // The page re-reads and photo 40 is not on it: it stays held.
        p.selection.replace(1);
        p.selection.retain(|id| id != 1);
        assert_eq!(p.selection.ids(), [40]);
    }
}
