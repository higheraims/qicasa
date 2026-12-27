//! The photo grid: one scroll through every photo, a header bar per folder, or per month in
//! the Date view. The library calls either one a group.
//! A virtual layout (prefix sums plus binary search) so only visible rows cost anything.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Vec2};
use qicasa_core::types::{FileKind, FileRow, ThumbState};

use crate::bench::Bench;
use crate::commands::{Command, Entry, ThumbCaption};
use crate::dates::{day_title, month_title, Day, GroupKey};
use crate::library::Library;
use crate::selection::{click_mode, range_ids, ClickMode, Held, Selection};
use crate::style::*;
use crate::thumbs::{Job, Requests, Textures};

/// How the grid builds its right-click menus: for the photos an action would cover, and for a folder path.
/// What `Grid::show` draws with besides the library: thumbnails, their requests, and the menus.
pub struct Draw<'a, 'b> {
    pub tex: &'a mut Textures,
    pub reqs: &'a mut Requests,
    pub bench: Option<&'a mut Bench>,
    pub frame: u64,
    pub menus: &'a Menus<'b>,
    pub caption: ThumbCaption,
}

/// Builds a photo's right-click menu: the photos an action covers and the photo that was right-clicked.
pub type PhotoMenu<'a> = dyn Fn(&[i64], i64, &Library) -> Vec<Entry> + 'a;

pub struct Menus<'a> {
    pub photo: &'a PhotoMenu<'a>,
    pub folder: &'a dyn Fn(&str, &Library) -> Vec<Entry>,
}

const HEADER_H: f32 = 30.0;
const CELL_PAD: f32 = 8.0;
/// The line of day headings over a row of photos.
const DAY_H: f32 = 22.0;
/// The label line a caption mode adds under each cell.
const CAPTION_LINE: f32 = 24.0;

/// A folder's description being edited in its header (Folder > Edit Description, or a click on it).
pub struct DescEdit {
    pub folder_id: i64,
    /// What the folder had when the editor opened; Escape puts it back and a commit of it saves nothing.
    pub original: String,
    pub draft: String,
    pub focused: bool,
}

/// The text under a cell for a caption mode, `None` when there is no label line (`captionText`).
pub fn caption_text(f: &FileRow, mode: ThumbCaption) -> Option<String> {
    match mode {
        ThumbCaption::None => None,
        ThumbCaption::Filename => Some(f.name.clone()),
        ThumbCaption::Caption => Some(f.caption.clone().unwrap_or_default()),
        ThumbCaption::Resolution => Some(match (f.width, f.height) {
            (Some(w), Some(h)) => format!("{w} \u{d7} {h}"),
            _ => String::new(),
        }),
        ThumbCaption::Tags => Some(f.file_tags.iter().chain(&f.tags).cloned().collect::<Vec<_>>().join(", ")),
    }
}

/// `cellHeightFor`: the row height of a grid row.
fn row_height(cell: f32, caption: ThumbCaption) -> f32 {
    if caption == ThumbCaption::None { cell } else { cell + CAPTION_LINE }
}

#[derive(Clone, Copy)]
enum Row {
    Header { group: usize },
    /// Headings for the days `first..end` of the group, over the photos from `start`.
    Days { group: usize, start: usize, first: usize, end: usize },
    /// The photos `start..start + len` of the group, from the first column.
    Photos { group: usize, start: usize, len: usize },
}

#[derive(Default)]
pub struct Layout {
    /// (columns, thumbnail size, library version) the rows were built for.
    pub key: (usize, u32, usize),
    rows: Vec<Row>,
    /// `tops[i]` is row i's y offset; one extra entry holds the total height.
    tops: Vec<f32>,
    /// Index into `rows` of each group's header.
    group_row: Vec<usize>,
    pub built_in: Duration,
    cols: usize,
    /// Row height: `cell`, plus the caption line when a caption mode is on.
    row_h: f32,
}

impl Layout {
    /// `groups` is how many photos each group has and the days to head in it, if any.
    fn build<'a>(groups: impl Iterator<Item = (usize, &'a [Day])>, cols: usize, row_h: f32) -> Layout {
        let started = Instant::now();
        let mut l = Layout { cols, row_h, ..Layout::default() };
        let mut y = 0.0;
        for (group, (n, days)) in groups.enumerate() {
            l.group_row.push(l.rows.len());
            l.push(Row::Header { group }, HEADER_H, &mut y);
            if days.is_empty() {
                l.push_photos(group, 0..n, &mut y);
            }
            let end_of = |d: usize| days.get(d + 1).map_or(n, |next| next.start);
            let mut first = 0;
            while first < days.len() {
                // Days that fit side by side share a row; one too long for a row has its rows to itself.
                let start = days[first].start;
                let mut end = first + 1;
                while end < days.len() && end_of(end) - start <= cols {
                    end += 1;
                }
                l.push(Row::Days { group, start, first, end }, DAY_H, &mut y);
                l.push_photos(group, start..end_of(end - 1), &mut y);
                first = end;
            }
            y += CELL_PAD;
        }
        l.tops.push(y);
        l.built_in = started.elapsed();
        l
    }

    fn push(&mut self, row: Row, height: f32, y: &mut f32) {
        self.rows.push(row);
        self.tops.push(*y);
        *y += height;
    }

    fn push_photos(&mut self, group: usize, photos: std::ops::Range<usize>, y: &mut f32) {
        for start in photos.clone().step_by(self.cols) {
            self.push(Row::Photos { group, start, len: self.cols.min(photos.end - start) }, self.row_h, y);
        }
    }

    /// The row holding a group's photo; the last row of the group if it has fewer photos.
    fn row_of(&self, group: usize, at: usize) -> Option<usize> {
        let header = *self.group_row.get(group)?;
        let end = self.group_row.get(group + 1).copied().unwrap_or(self.rows.len());
        // The headings of a row start at the same photo and come before it, so the photos win.
        let before = self.rows[header + 1..end].partition_point(|r| match r {
            Row::Header { .. } => true,
            Row::Days { start, .. } | Row::Photos { start, .. } => *start <= at,
        });
        Some(header + before)
    }

    /// The photo one row down (or up) from `at` in its group: the same column, or the end of a
    /// shorter row. Rows of groups that fail `loaded` are passed over.
    fn step_row(&self, group: usize, at: usize, down: bool, loaded: impl Fn(usize) -> bool) -> Option<(usize, usize)> {
        let here = self.row_of(group, at)?;
        let Row::Photos { start: from, .. } = self.rows[here] else { return None };
        let land = |row: &Row| match *row {
            Row::Photos { group, start, len } if loaded(group) => Some((group, start + (at - from).min(len - 1))),
            _ => None,
        };
        if down { self.rows[here + 1..].iter().find_map(land) } else { self.rows[..here].iter().rev().find_map(land) }
    }

    /// The row of headings directly over `row`, if it has one.
    fn heading_of(&self, row: usize) -> Option<usize> {
        row.checked_sub(1).filter(|&r| matches!(self.rows[r], Row::Days { .. }))
    }

    pub fn total(&self) -> f32 {
        self.tops.last().copied().unwrap_or(0.0)
    }

    /// Rows that intersect `[y0, y1)`.
    fn visible(&self, y0: f32, y1: f32) -> std::ops::Range<usize> {
        let n = self.rows.len();
        let first = self.tops[..n].partition_point(|&t| t <= y0).saturating_sub(1);
        let last = self.tops[..n].partition_point(|&t| t < y1);
        first..last.max(first)
    }
}

/// A scroll the grid owes the next frame. Resolved after the layout is current,
/// so a request made in the same frame as a relayout still lands on the right row.
#[derive(Clone, Copy)]
enum Jump {
    /// Header of this group at the top.
    Group(GroupKey),
    Offset(f32),
    /// Scroll just far enough to show a cell: (group, index in it).
    Cell(GroupKey, usize),
}

/// What was at the top of the viewport, to put back after the layout changes
/// (a folder above it grew, files arrived, the thumbnail size changed).
struct Anchor {
    group: GroupKey,
    /// The header row, or the row whose first item is `item`.
    header: bool,
    /// That row is the day headings over the photos.
    days: bool,
    item: usize,
    /// That first item, when it is loaded: photos can arrive ahead of it in the Date view.
    photo: Option<i64>,
    /// How far the viewport top is below the row's top.
    delta: f32,
}

pub struct Grid {
    pub layout: Layout,
    pub thumb_px: u32,
    pub selection: Selection,
    jump: Option<Jump>,
    anchor: Option<Anchor>,
    seen_order_epoch: usize,
    seen_flip_epoch: usize,
    offset_y: f32,
    /// The group at the top of the viewport.
    pub top_group: Option<GroupKey>,
    /// A jump to a clicked group was applied this frame, so the one now at the
    /// top is the click's doing and the sidebar keeps what the user clicked.
    pub jumped: bool,
    /// Height of the scroll area, for the benchmark.
    pub height: f32,
    pub first_screen_full: Option<Duration>,
    started: Instant,
    /// The version of the library the selection was last checked against.
    checked_version: usize,
    /// A photo the user asked to open (double-click, Enter); the app takes it.
    pub open_request: Option<i64>,
    /// Commands picked from a right-click menu, with the folder path for a header's; the app runs them.
    pub commands: Vec<Pick>,
    /// The folder description being edited, if any.
    pub editing: Option<DescEdit>,
    /// Descriptions the user finished editing: (folder id, new text). The app saves them.
    pub saved_descriptions: Vec<(i64, String)>,
}

/// A command chosen from a right-click menu, and what the menu was opened on.
pub struct Pick {
    pub cmd: Command,
    /// A folder header's path.
    pub folder: Option<String>,
    /// The photo that was right-clicked.
    pub photo: Option<i64>,
}

#[derive(Clone, Copy)]
enum Nav {
    Left,
    Right,
    Up,
    Down,
    First,
    Last,
}

impl Grid {
    pub fn new(started: Instant, held: Held) -> Self {
        Grid {
            started,
            layout: Layout::default(),
            thumb_px: 128,
            selection: Selection::sharing(held),
            jump: None,
            anchor: None,
            seen_order_epoch: 0,
            seen_flip_epoch: 0,
            offset_y: 0.0,
            top_group: None,
            jumped: false,
            height: 0.0,
            first_screen_full: None,
            checked_version: 0,
            open_request: None,
            commands: Vec::new(),
            editing: None,
            saved_descriptions: Vec::new(),
        }
    }

    /// Folder > Edit Description: open the editor in that folder's header, scrolled into view.
    pub fn edit_description(&mut self, lib: &Library, folder_id: i64) {
        let Some(i) = lib.section_index(folder_id) else { return };
        let original = lib.sections[i].row.description.clone().unwrap_or_default();
        self.editing = Some(DescEdit { folder_id, draft: original.clone(), original, focused: false });
        self.jump = Some(Jump::Group(GroupKey::Folder(folder_id)));
    }

    /// Select `id` alone and scroll to it if it is off screen: where the grid
    /// lands when the viewer closes on that photo.
    pub fn reveal(&mut self, lib: &Library, id: i64) {
        let Some((g, at)) = lib.locate(id) else { return };
        self.selection.replace(id);
        self.jump = lib.group_key(g).map(|key| Jump::Cell(key, at));
    }

    pub fn offset(&self) -> f32 {
        self.offset_y
    }

    /// Scroll so the group has its header at the top.
    pub fn scroll_to_group(&mut self, key: GroupKey) {
        self.jump = Some(Jump::Group(key));
    }

    pub fn scroll_to_offset(&mut self, y: f32) {
        self.jump = Some(Jump::Offset(y));
    }

    /// Moving the selection with the arrow keys and Home/End. The other keys that act on
    /// the selection (select all, star, open, clear) are `Command`s, fired from the key
    /// table in commands.rs. Does nothing while a text field has focus.
    pub fn handle_keys(&mut self, ctx: &egui::Context, lib: &mut Library) {
        use egui::{Key, Modifiers};
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        self.page_scroll(ctx);
        let nav = [(Key::ArrowLeft, Nav::Left), (Key::ArrowRight, Nav::Right), (Key::ArrowUp, Nav::Up), (Key::ArrowDown, Nav::Down), (Key::Home, Nav::First), (Key::End, Nav::Last)];
        for (key, n) in nav {
            // Shift first: `consume_key` ignores an extra Shift, so NONE would also take Shift+arrow.
            for (mods, extend) in [(Modifiers::SHIFT, true), (Modifiers::NONE, false)] {
                if ctx.input_mut(|i| i.consume_key(mods, key)) {
                    self.navigate(lib, n, extend);
                }
            }
        }
    }

    /// PageUp and PageDown scroll by a page and leave the selection alone, as a scrolling list does.
    /// Several presses in one frame add up.
    fn page_scroll(&mut self, ctx: &egui::Context) {
        use egui::{Key, Modifiers};
        let presses = |k: Key| ctx.input_mut(|i| i.events.iter().filter(|e| matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. } if *key == k && !modifiers.any())).count());
        let (down, up) = (presses(Key::PageDown) as i32, presses(Key::PageUp) as i32);
        if down + up == 0 {
            return;
        }
        ctx.input_mut(|i| {
            i.consume_key(Modifiers::NONE, Key::PageDown);
            i.consume_key(Modifiers::NONE, Key::PageUp);
        });
        let base = match self.jump {
            Some(Jump::Offset(y)) => y,
            _ => self.offset_y,
        };
        self.jump = Some(Jump::Offset(page_target(base, self.height, down - up)));
    }

    /// Star every selected photo unless they all are already, then unstar them
    /// (a plain toggle for one). The star is boolean: 5 on, 0 off.
    pub fn toggle_star(&self, lib: &mut Library) {
        toggle_star_ids(lib, &self.selection.ids());
    }

    /// The group Select All, Select Starred, Invert and a slideshow work on: the anchor's, or the
    /// one at the top when nothing is anchored.
    fn scope(&self, lib: &Library) -> Option<usize> {
        self.selection.anchor().and_then(|a| lib.locate(a)).map(|(g, _)| g).or_else(|| lib.group_index(self.top_group?))
    }

    /// The selectable photos of `scope` that pass `keep`.
    fn scope_ids(&self, lib: &Library, keep: impl Fn(&FileRow) -> bool) -> Vec<i64> {
        self.scope(lib).map(|g| lib.group_photos(g).filter(|r| selectable(r) && keep(r)).map(|r| r.id).collect()).unwrap_or_default()
    }

    /// The photos a slideshow from the library page plays: the group Select All works on, in its
    /// order, and the index it opens at (the focused photo if it is in that group, else the first).
    pub fn slideshow_rows(&self, lib: &Library) -> (Vec<FileRow>, usize) {
        let rows: Vec<FileRow> = self.scope(lib).map(|g| lib.group_photos(g).cloned().collect()).unwrap_or_default();
        let start = self.selection.focus().and_then(|f| rows.iter().position(|r| r.id == f)).unwrap_or(0);
        (rows, start)
    }

    /// Edit > Select All.
    pub fn select_all(&mut self, lib: &Library) {
        let ids = self.scope_ids(lib, |_| true);
        if !ids.is_empty() {
            self.selection.set_all(ids);
        }
    }

    /// Edit > Select Starred: the starred photos of that set; nothing starred leaves the selection alone.
    pub fn select_starred(&mut self, lib: &Library) {
        let ids = self.scope_ids(lib, |r| r.rating > 0);
        if !ids.is_empty() {
            self.selection.set_all(ids);
        }
    }

    /// Edit > Invert Selection: the photos of that set that are not selected now.
    pub fn invert_selection(&mut self, lib: &Library) {
        if self.scope(lib).is_none() {
            return;
        }
        let ids = self.scope_ids(lib, |r| !self.selection.contains(r.id));
        self.selection.set_all(ids);
    }

    fn lay_out(lib: &Library, cols: usize, row_h: f32) -> Layout {
        Layout::build((0..lib.group_count()).map(|g| (lib.group_len(g), lib.group_days(g))), cols, row_h)
    }

    fn navigate(&mut self, lib: &Library, nav: Nav, extend: bool) {
        let loaded = |si: usize| lib.group_loaded(si);
        let next_with_files = |from: usize| (from + 1..lib.group_count()).find(|&si| loaded(si) > 0);
        let prev_with_files = |from: usize| (0..from).rev().find(|&si| loaded(si) > 0);
        let first = || (0..lib.group_count()).find(|&si| loaded(si) > 0).map(|si| (si, 0));
        let last = || (0..lib.group_count()).rev().find(|&si| loaded(si) > 0).map(|si| (si, loaded(si) - 1));

        let here = self.selection.focus().and_then(|id| lib.locate(id));
        let target = match (here, nav) {
            (_, Nav::First) => first(),
            (_, Nav::Last) => last(),
            // With nothing selected, any arrow lands on the first photo.
            (None, _) => first(),
            (Some((si, li)), Nav::Right) => {
                if li + 1 < loaded(si) { Some((si, li + 1)) } else { next_with_files(si).map(|n| (n, 0)).or(Some((si, li))) }
            }
            (Some((si, li)), Nav::Left) => {
                if li > 0 { Some((si, li - 1)) } else { prev_with_files(si).map(|p| (p, loaded(p) - 1)).or(Some((si, li))) }
            }
            (Some((si, li)), Nav::Down | Nav::Up) => {
                // The library may have changed since the last frame drew.
                let fresh = (self.layout.key.2 != lib.version).then(|| Self::lay_out(lib, self.layout.cols.max(1), self.layout.row_h));
                let layout = fresh.as_ref().unwrap_or(&self.layout);
                layout.step_row(si, li, matches!(nav, Nav::Down), |g| loaded(g) > 0).or(Some((si, li)))
            }
        };
        let Some(mut target) = target else { return };
        // An unsupported file cannot be selected: land on the nearest photo that can, further on
        // in the direction of travel, else back the other way.
        if !lib.group_photo(target.0, target.1).is_some_and(selectable) {
            let forward = matches!(nav, Nav::Right | Nav::Down | Nav::First);
            let Some(found) = Self::nearest_selectable(lib, target, forward) else { return };
            target = found;
        }
        let (si, li) = target;
        let Some(id) = lib.group_photo(si, li).map(|f| f.id) else { return };
        if extend {
            let anchor = self.selection.anchor().or(self.selection.focus());
            let ids = range_ids(&lib.selectable_order(), anchor, id);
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
        self.jump = lib.group_key(si).map(|key| Jump::Cell(key, li));
    }

    /// The selectable cell nearest `from` (a cell that is not one itself), looking `forward` in
    /// display order first and then the other way.
    fn nearest_selectable(lib: &Library, from: (usize, usize), forward: bool) -> Option<(usize, usize)> {
        let cells: Vec<((usize, usize), bool)> = (0..lib.group_count()).flat_map(|g| lib.group_photos(g).enumerate().map(move |(at, r)| ((g, at), selectable(r)))).collect();
        nearest_in(&cells, from, forward)
    }

    /// Apply a click on a photo: replace, toggle, or extend a range in display order.
    fn click(&mut self, lib: &Library, id: i64, mode: ClickMode) {
        match mode {
            ClickMode::Replace => self.selection.replace(id),
            ClickMode::Toggle => self.selection.toggle(id),
            ClickMode::Range => {
                let ids = range_ids(&lib.selectable_order(), self.selection.anchor(), id);
                if !ids.is_empty() {
                    self.selection.set_range(ids);
                }
            }
        }
    }

    /// Top of the viewport after `jump`, or `None` if it needs no scroll.
    fn resolve(&self, lib: &Library, jump: Jump) -> Option<f32> {
        let l = &self.layout;
        match jump {
            Jump::Offset(y) => Some(y),
            Jump::Group(key) => lib.group_index(key).and_then(|g| l.group_row.get(g)).map(|&r| l.tops[r]),
            Jump::Cell(key, local) => {
                let row = l.row_of(lib.group_index(key)?, local)?;
                let (top, bottom) = (*l.tops.get(row)?, *l.tops.get(row + 1)?);
                let bottom = bottom.min(top + l.row_h);
                if top < self.offset_y {
                    Some(l.heading_of(row).map_or(top, |h| l.tops[h]))
                } else if bottom > self.offset_y + self.height {
                    Some(bottom - self.height)
                } else {
                    None
                }
            }
        }
    }

    /// Where the viewport top belongs after a relayout, so the same content stays under it.
    fn restore(&self, lib: &Library, a: &Anchor) -> Option<f32> {
        if lib.by_date() && self.offset_y <= 0.0 {
            // Newer months load in above the first one; someone at the top wants to stay there.
            return Some(0.0);
        }
        let l = &self.layout;
        let g = lib.group_index(a.group)?;
        let item = a.photo.and_then(|id| lib.group_photos(g).position(|f| f.id == id)).unwrap_or(a.item);
        let row = if a.header { *l.group_row.get(g)? } else { l.row_of(g, item)? };
        let row = if a.days { l.heading_of(row).unwrap_or(row) } else { row };
        Some(l.tops[row] + a.delta)
    }

    pub fn show(&mut self, ui: &mut egui::Ui, lib: &Library, draw: Draw) {
        let Draw { tex, reqs, mut bench, frame, menus, caption } = draw;
        let cell = self.thumb_px as f32 + CELL_PAD * 2.0;
        let row_h = row_height(cell, caption);
        let width = ui.available_width() - 14.0; // scrollbar
        let cols = ((width / cell).floor() as usize).max(1);
        let key = (cols, self.thumb_px, lib.version);
        self.height = ui.available_height();
        if self.layout.key != key || self.layout.row_h != row_h {
            self.layout = Self::lay_out(lib, cols, row_h);
            self.layout.key = key;
            if lib.order_epoch != self.seen_order_epoch {
                // A new sort order starts at the top.
                self.seen_order_epoch = lib.order_epoch;
                self.anchor = None;
                if !matches!(self.jump, Some(Jump::Group(_))) {
                    self.jump = Some(Jump::Offset(0.0));
                }
            } else if let Some(top) = self.top_group.filter(|_| lib.flip_epoch != self.seen_flip_epoch) {
                self.jump = Some(Jump::Group(top));
            } else if self.jump.is_none() {
                // Anything else that moved content above the viewport: keep what was at the top.
                self.jump = self.anchor.as_ref().and_then(|a| self.restore(lib, a)).map(Jump::Offset);
            }
            self.seen_flip_epoch = lib.flip_epoch;
        }
        if lib.version != self.checked_version && lib.listed() && !self.selection.current().is_empty() {
            // A refresh may have removed a selected file (a held one is kept: it may be from elsewhere).
            let found: std::collections::HashSet<i64> = lib.files_by_id(self.selection.current()).iter().map(|f| f.id).collect();
            if found.len() < self.selection.current().len() {
                self.selection.retain(|id| found.contains(&id));
            }
            self.checked_version = lib.version;
        }

        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        self.jumped = false;
        if let Some(jump) = self.jump.take() {
            if let Some(y) = self.resolve(lib, jump) {
                area = area.vertical_scroll_offset(y.max(0.0));
                self.jumped = matches!(jump, Jump::Group(_));
            }
        }
        if lib.by_date() {
            // The description box is only in a folder's header. Left open it would hold the keyboard unseen.
            if let Some(edit) = self.editing.take() {
                let text = edit.draft.trim().to_owned();
                if text != edit.original {
                    self.saved_descriptions.push((edit.folder_id, text));
                }
            }
        }
        let layout = &self.layout;
        let selection = &self.selection;
        let mut clicked: Option<(i64, ClickMode)> = None;
        let mut day_clicked: Option<Vec<i64>> = None;
        let mut double_clicked: Option<i64> = None;
        let mut right_clicked: Option<i64> = None;
        let mut picked: Vec<Pick> = Vec::new();
        let mut editing = self.editing.take();
        let mut saved: Vec<(i64, String)> = Vec::new();
        let mut background_clicked = false;
        let mut anchor: Option<Anchor> = None;
        let mut offset_y = self.offset_y;
        let mut wanted: Vec<Job> = Vec::new();
        let mut needs_generating: Vec<i64> = Vec::new();
        let mut finished_edit = false;
        let mut start_edit: Option<i64> = None;
        let mut top_folder = None;
        let mut top_group = None;
        let mut first_screen_full = self.first_screen_full;
        let started = self.started;
        area.show_viewport(ui, |ui, viewport| {
            ui.set_height(layout.total());
            let origin = ui.max_rect().min;
            let painter = ui.painter().clone();
            let visible = layout.visible(viewport.min.y, viewport.max.y);
            offset_y = viewport.min.y;
            // Behind every cell, so a click that lands on no photo clears the selection.
            let backdrop = Rect::from_min_size(origin + viewport.min.to_vec2(), viewport.size());
            if ui.interact(backdrop, ui.scope_id().with("backdrop"), Sense::click()).clicked() {
                background_clicked = true;
            }
            if let Some(&row) = layout.rows.get(visible.start) {
                let (group, item) = match row {
                    Row::Photos { group, start, .. } | Row::Days { group, start, .. } => (group, start),
                    Row::Header { group } => (group, 0),
                };
                let (header, days) = (matches!(row, Row::Header { .. }), matches!(row, Row::Days { .. }));
                top_group = lib.group_key(group);
                top_folder = lib.group_folder(group, item);
                let photo = lib.group_photo(group, item).map(|f| f.id);
                anchor = top_group.map(|group| Anchor { group, header, days, item, photo, delta: viewport.min.y - layout.tops[visible.start] });
            }
            let mut all_drawn = true;
            for r in visible.clone() {
                let top = origin.y + layout.tops[r];
                match layout.rows[r] {
                    Row::Header { group } => {
                        let rect = Rect::from_min_size(egui::pos2(origin.x, top), Vec2::new(ui.max_rect().width(), HEADER_H - 4.0));
                        let folder = match lib.group_key(group) {
                            Some(GroupKey::Month(year, month)) => {
                                painter.rect_filled(rect, CornerRadius::ZERO, BG_HEADER);
                                if ui.interact(rect, ui.scope_id().with(("month", year, month)), Sense::click()).clicked() {
                                    background_clicked = true;
                                }
                                painter.text(rect.left_center() + Vec2::new(10.0, 0.0), egui::Align2::LEFT_CENTER, month_title(year, month), egui::FontId::proportional(14.0), TEXT);
                                painter.text(rect.right_center() - Vec2::new(10.0, 0.0), egui::Align2::RIGHT_CENTER, count_label(lib.group_len(group), lib.group_videos(group)), egui::FontId::proportional(12.0), TEXT_DIM);
                                continue;
                            }
                            Some(GroupKey::Folder(id) | GroupKey::Undated(id)) => id,
                            None => continue,
                        };
                        let undated = lib.by_date();
                        let Some(s) = lib.section_index(folder).map(|i| &lib.sections[i]) else { continue };
                        // A hidden folder header is faded like a hidden cell.
                        let mut painter = painter.clone();
                        if s.row.hidden {
                            painter.set_opacity(HIDDEN_OPACITY);
                        }
                        painter.rect_filled(rect, CornerRadius::ZERO, BG_HEADER);
                        let header = ui.interact(rect, ui.scope_id().with(("header", s.row.folder_id)), Sense::click());
                        if header.clicked() {
                            background_clicked = true;
                        }
                        header.context_menu(|ui| {
                            if let Some(cmd) = crate::menu_ui::show(ui, &(menus.folder)(&s.row.path, lib)) {
                                picked.push(Pick { cmd, folder: Some(s.row.path.clone()), photo: None });
                            }
                        });
                        // An undated group is part of its folder, so the folder's own date would mislead.
                        let date = if undated { Some("No date".to_owned()) } else { s.row.date.map(format_date) };
                        let name = painter.text(rect.left_center() + Vec2::new(10.0, 0.0), egui::Align2::LEFT_CENTER, s.name(), egui::FontId::proportional(14.0), TEXT);
                        // A renamed folder still shows what it is called on disk,
                        // and many folders share a name, so the parent tells them apart.
                        let mut tail = name.right();
                        let small = |t: String| (t, egui::FontId::proportional(11.0));
                        let mut notes = Vec::new();
                        if s.row.display_name.is_some() {
                            notes.push(small(crate::order::basename(&s.row.path).to_owned()));
                        }
                        if let Some(parent) = &s.parent {
                            notes.push(small(format!("in {parent}")));
                        }
                        for (text, font) in notes {
                            let galley = painter.layout_no_wrap(text, font, TEXT_MUTED);
                            painter.galley(egui::pos2(tail + 8.0, rect.center().y - galley.size().y / 2.0), galley.clone(), TEXT_MUTED);
                            tail += 8.0 + galley.size().x;
                        }
                        let left_end = tail;
                        let count = count_label(lib.group_len(group), lib.group_videos(group));
                        let counts = painter.text(rect.right_center() - Vec2::new(10.0, 0.0), egui::Align2::RIGHT_CENTER, date.map_or(count.clone(), |d| format!("{d}    {count}")), egui::FontId::proportional(12.0), TEXT_DIM);
                        // The description sits between the name and the count.
                        let desc = Rect::from_min_max(egui::pos2(left_end + 16.0, rect.top() + 3.0), egui::pos2(counts.left() - 16.0, rect.bottom() - 3.0));
                        if desc.width() > 60.0 && !undated {
                            let id = ui.scope_id().with(("desc", s.row.folder_id));
                            match editing.as_mut().filter(|e| e.folder_id == s.row.folder_id) {
                                Some(edit) => {
                                    let mut out = None;
                                    // Read before the box does: it takes the Escape that ends the edit.
                                    let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                                    ui.scope_builder(egui::UiBuilder::new().max_rect(desc), |ui| {
                                        let resp = ui.add_sized(desc.size(), egui::TextEdit::singleline(&mut edit.draft).id(id).hint_text("Add a description").font(egui::FontId::proportional(12.0)));
                                        if !edit.focused {
                                            resp.request_focus();
                                            edit.focused = true;
                                        }
                                        out = Some(resp);
                                    });
                                    // Escape ends the edit at once and keeps nothing; so does losing the focus,
                                    // which keeps the draft.
                                    if let Some(resp) = out.filter(|r| cancel || r.lost_focus()) {
                                        let text = if cancel { edit.original.clone() } else { edit.draft.trim().to_owned() };
                                        if text != edit.original {
                                            saved.push((s.row.folder_id, text));
                                        }
                                        let _ = resp;
                                        finished_edit = true;
                                    }
                                }
                                None => {
                                    let resp = ui.interact(desc, id, Sense::click()).on_hover_cursor(egui::CursorIcon::Text);
                                    let (text, colour) = match s.row.description.as_deref().filter(|d| !d.is_empty()) {
                                        Some(d) => (d, TEXT),
                                        None => ("Add a description", TEXT_MUTED),
                                    };
                                    paint_clipped(&painter, text, egui::FontId::proportional(12.0), colour, egui::pos2(desc.left() + 4.0, desc.center().y), desc.width() - 8.0, false);
                                    if resp.clicked() {
                                        start_edit = Some(s.row.folder_id);
                                    }
                                }
                            }
                        }
                    }
                    Row::Days { group, start, first, end } => {
                        let Some(GroupKey::Month(year, month)) = lib.group_key(group) else { continue };
                        let days = lib.group_days(group);
                        for d in first..end.min(days.len()) {
                            let photos = days[d].start..days.get(d + 1).map_or(lib.group_len(group), |next| next.start);
                            let left = origin.x + (photos.start - start) as f32 * cell + CELL_PAD;
                            let width = photos.len().min(cols) as f32 * cell - CELL_PAD * 2.0;
                            let rect = Rect::from_min_size(egui::pos2(left, top), Vec2::new(width, DAY_H));
                            let resp = ui.interact(rect, ui.scope_id().with(("day", year, month, days[d].day)), Sense::click());
                            let colour = if resp.hovered() { TEXT } else { TEXT_DIM };
                            paint_clipped(&painter, &day_title(year, month, days[d].day), egui::FontId::proportional(12.0), colour, egui::pos2(left, rect.center().y), width, false);
                            // The line spans the day's photos, which is what tells days on one row apart.
                            painter.hline(rect.x_range(), rect.bottom(), egui::Stroke::new(1.0, BORDER));
                            let videos = photos.clone().filter_map(|at| lib.group_photo(group, at)).filter(|f| f.kind == FileKind::Video).count();
                            if resp.on_hover_text(format!("Select {}", count_label(photos.len(), videos))).clicked() {
                                day_clicked = Some(photos.filter_map(|at| lib.group_photo(group, at)).filter(|f| selectable(f)).map(|f| f.id).collect());
                            }
                        }
                    }
                    Row::Photos { group, start, len } => {
                        if lib.group_loaded(group) == 0 {
                            all_drawn = false;
                            continue;
                        }
                        for (c, f) in (start..start + len).map_while(|at| lib.group_photo(group, at)).enumerate() {
                            let cell_rect = Rect::from_min_size(egui::pos2(origin.x + c as f32 * cell, top), Vec2::splat(cell));
                            // A hidden photo: the whole cell at 55%.
                            let mut painter = painter.clone();
                            if f.hidden {
                                painter.set_opacity(HIDDEN_OPACITY);
                            }
                            let wrap = cell_rect.shrink(CELL_PAD);
                            let is_selected = selection.contains(f.id);
                            // An unsupported file takes the click and does nothing with it: no selection,
                            // no viewer, no menu, no drag (a disabled `<button>`).
                            let live = selectable(f);
                            let resp = ui.interact(cell_rect, ui.scope_id().with(("cell", f.id)), if live { Sense::click_and_drag() } else { Sense::click() });
                            if live {
                                if resp.drag_started() {
                                    resp.dnd_set_drag_payload(crate::selection::PhotoDrag(selection.drag_ids(f.id)));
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
                                    // The click makes the photo part of the selection; this frame's menu already acts so.
                                    let ids: Vec<i64> = if selection.contains(f.id) { selection.ids() } else { vec![f.id] };
                                    if let Some(cmd) = crate::menu_ui::show(ui, &(menus.photo)(&ids, f.id, lib)) {
                                        picked.push(Pick { cmd, folder: None, photo: Some(f.id) });
                                    }
                                });
                            }
                            if paint_photo(&painter, wrap, f, is_selected, resp.hovered(), caption, tex, frame) == Paint::Wanted {
                                all_drawn = false;
                                if let Some(b) = bench.as_mut() {
                                    b.blank();
                                }
                                wanted.push(tex.job_for(f));
                            }
                        }
                    }
                }
            }
            if all_drawn && first_screen_full.is_none() && !visible.is_empty() && lib.version > 0 {
                first_screen_full = Some(started.elapsed());
                eprintln!("[egui] first screen of thumbnails in {} ms", started.elapsed().as_millis());
            }

            // Files on or near the screen that core has not generated a thumbnail for.
            let near = layout.visible(viewport.min.y - cell * 3.0, viewport.max.y + cell * 3.0);
            for r in near {
                if let Row::Photos { group, start, len } = layout.rows[r] {
                    needs_generating.extend((start..start + len).map_while(|at| lib.group_photo(group, at)).filter(|f| selectable(f) && f.thumb_state != ThumbState::Generated).map(|f| f.id));
                }
            }

            // Prefetch two screens below, queued under the visible work so it pops later.
            let below = layout.visible(viewport.max.y, viewport.max.y + viewport.height() * 2.0);
            let mut prefetch = Vec::new();
            for r in below {
                if let Row::Photos { group, start, len } = layout.rows[r] {
                    for f in (start..start + len).map_while(|at| lib.group_photo(group, at)) {
                        if selectable(f) && !tex.has(f.id) && !tex.failed(f.id) {
                            prefetch.push(tex.job_for(f));
                        }
                    }
                }
            }
            prefetch.reverse();
            wanted.reverse();
            prefetch.append(&mut wanted);
            wanted = prefetch;
        });
        self.top_group = top_group;
        self.first_screen_full = first_screen_full;
        self.offset_y = offset_y;
        if anchor.is_some() {
            self.anchor = anchor;
        }
        self.commands.extend(picked);
        self.saved_descriptions.extend(saved);
        self.editing = if finished_edit { None } else { editing };
        if let Some(id) = start_edit {
            self.edit_description(lib, id);
        }
        // A right-click outside the selection replaces it with that photo (the menu then acts on it alone).
        if let Some(id) = right_clicked.filter(|id| !self.selection.contains(*id)) {
            self.click(lib, id, ClickMode::Replace);
        }
        if let Some(id) = double_clicked {
            self.click(lib, id, ClickMode::Replace);
            self.open_request = Some(id);
            ui.ctx().request_repaint();
        } else if let Some((id, mode)) = clicked {
            self.click(lib, id, mode);
        } else if let Some(ids) = day_clicked.filter(|ids| !ids.is_empty()) {
            // Anchored in the day, so Select All widens to its month and not the one at the top.
            self.selection.replace(ids[0]);
            self.selection.set_all(ids);
        } else if background_clicked {
            self.selection.clear();
        }

        tex.set_wanted(wanted);
        reqs.visible(needs_generating, top_folder);
    }
}

/// Whether a cell's thumbnail is on screen: drawn, failed for good, or still to be decoded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Paint {
    Drawn,
    Failed,
    /// No texture yet: the caller queues `tex.job_for(f)`.
    Wanted,
}

/// The scroll offset `pages` pages from `from` (negative is up) in a viewport `height` tall. A page
/// is what a PageDown moves: the viewport less a strip of overlap, never below 1 px of progress
/// and never above the top.
pub fn page_target(from: f32, height: f32, pages: i32) -> f32 {
    let page = (height * 0.875).max(height - 40.0).max(1.0);
    (from + page * pages as f32).max(0.0)
}

/// Whether a photo can be selected, navigated to and opened, and gets a thumbnail: everything
/// but the formats the scanner lists and cannot decode. Videos are selectable.
pub fn selectable(f: &FileRow) -> bool {
    f.kind != FileKind::Unsupported
}

/// `cells` are every loaded cell in display order with whether it can be selected: the one
/// nearest `from`, looking `forward` first and then back (`None` when nothing can be selected).
fn nearest_in(cells: &[((usize, usize), bool)], from: (usize, usize), forward: bool) -> Option<(usize, usize)> {
    let at = cells.iter().position(|(pos, _)| *pos == from)?;
    let ahead = || cells[at..].iter().find(|c| c.1).map(|c| c.0);
    let behind = || cells[..at].iter().rev().find(|c| c.1).map(|c| c.0);
    if forward { ahead().or_else(behind) } else { behind().or_else(ahead) }
}

/// What a cell says when hovered: its name, or the badge under the pointer (`title` attributes).
pub fn photo_tooltip(ui: &egui::Ui, wrap: Rect, f: &FileRow) -> String {
    let badges = badge_rects(wrap, f.hidden, f.rating > 0, f.lat.is_some());
    cell_tooltip(&f.name, !selectable(f), &badges, ui.input(|i| i.pointer.hover_pos()))
}

/// A thumbnail is the quick (embedded, low-resolution) one until core has generated the real
/// one: `thumbForFile` picks the hash route only for a generated thumbnail with a hash.
pub fn low_res(f: &FileRow) -> bool {
    !(f.thumb_state == ThumbState::Generated && f.hash.is_some())
}

/// One photo cell, shared by every page that shows a flat grid: the frame, the thumbnail
/// (an hourglass while it is pending or failed, the warning for an unsupported file), the
/// hidden, star and location badges and the caption line.
#[allow(clippy::too_many_arguments)]
pub fn paint_photo(painter: &egui::Painter, wrap: Rect, f: &FileRow, selected: bool, hovered: bool, caption: ThumbCaption, tex: &mut Textures, frame: u64) -> Paint {
    let inner = wrap.shrink(1.0);
    let video = f.kind == FileKind::Video;
    let state = if !selectable(f) {
        paint_unsupported_cell(painter, wrap, hovered);
        Paint::Drawn
    } else {
        paint_thumb_img_wrap(painter, wrap, selected, hovered);
        if let Some(t) = tex.get_mut(f.id) {
            t.last_drawn = frame;
            let size = t.texture.size_vec2();
            let scale = (inner.width() / size.x).min(inner.height() / size.y);
            let img = Rect::from_center_size(inner.center(), size * scale);
            // The quick thumbnail is shown at 75% until the real one replaces it.
            let tint = if low_res(f) { Color32::from_white_alpha(191) } else { Color32::WHITE };
            painter.image(t.texture.id(), img, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), tint);
            if video {
                paint_video_play(painter, img);
            }
            Paint::Drawn
        } else if video {
            // No poster frame yet, or none to be had (ffmpeg missing or the file unreadable):
            // a dark frame with the play glyph still says what the cell is.
            let frame_rect = Rect::from_center_size(inner.center(), egui::vec2(inner.width(), inner.width() * 9.0 / 16.0));
            painter.rect_filled(frame_rect, 2.0, Color32::from_gray(0x14));
            paint_video_play(painter, frame_rect);
            if tex.failed(f.id) { Paint::Failed } else { Paint::Wanted }
        } else {
            paint_hourglass(painter, inner.center());
            if tex.failed(f.id) { Paint::Failed } else { Paint::Wanted }
        }
    };
    if let (true, Some(ms)) = (video, f.duration_ms) {
        paint_video_duration(painter, wrap, ms);
    }
    let badges = badge_rects(wrap, f.hidden, f.rating > 0, f.lat.is_some());
    if f.hidden {
        paint_thumb_hidden_badge(painter, wrap);
    }
    if let Some(pin) = badges.pin {
        paint_thumb_location_badge(painter, pin);
    }
    if f.rating > 0 {
        paint_thumb_star_badge(painter, wrap);
    }
    if let Some(text) = caption_text(f, caption) {
        // Photo name: 4px under the photo, 11px, centred, cut with an ellipsis.
        paint_clipped(painter, &text, egui::FontId::proportional(11.0), TEXT_DIM, egui::pos2(wrap.center().x, wrap.bottom() + 4.0 + 7.0), wrap.width(), true);
    }
    state
}

/// The grid cell size for a thumbnail edge, and the row height with a caption line.
pub fn cell_size(thumb_px: u32) -> f32 {
    thumb_px as f32 + CELL_PAD * 2.0
}

pub fn cell_row_height(cell: f32, caption: ThumbCaption) -> f32 {
    row_height(cell, caption)
}

/// The inset of a cell's picture from its cell.
pub const PAD: f32 = CELL_PAD;

/// Star every photo of `ids` unless they all are already, then unstar them (a plain
/// toggle for one). The star is boolean: 5 on, 0 off.
pub fn toggle_star_ids(lib: &mut Library, ids: &[i64]) {
    let all_starred = {
        let rows = lib.files_by_id(ids);
        !rows.is_empty() && rows.iter().all(|f| f.rating > 0)
    };
    lib.set_star(ids, if all_starred { 0 } else { 5 });
}

/// The header's count (`library-section-count`) of `n` items, `videos` of them videos:
/// "1,234 photos", "1 photo", "68 photos, 5 videos", or "5 videos" when there are no photos.
/// Thousands separated as `toLocaleString` does in an English locale.
pub fn count_label(n: usize, videos: usize) -> String {
    let videos = videos.min(n);
    let part = |k: usize, one: &str, many: &str| format!("{} {}", crate::people::widgets::thousands(k as i64), if k == 1 { one } else { many });
    match (n - videos, videos) {
        (photos, 0) => part(photos, "photo", "photos"),
        (0, videos) => part(videos, "video", "videos"),
        (photos, videos) => format!("{}, {}", part(photos, "photo", "photos"), part(videos, "video", "videos")),
    }
}

/// "Mar 4, 2009", Picasa's folder date style.
fn format_date(ms: i64) -> String {
    use time::format_description::{self, BorrowedFormatItem};
    static FORMAT: OnceLock<Vec<BorrowedFormatItem<'static>>> = OnceLock::new();
    let fmt = FORMAT.get_or_init(|| format_description::parse_borrowed::<2>("[month repr:short] [day padding:none], [year]").unwrap_or_default());
    // Stored as wall-clock time, so it is formatted without a zone shift.
    crate::order::taken_datetime(ms).and_then(|d| d.format(fmt).ok()).unwrap_or_default()
}

/// Opacity of a hidden photo cell and a hidden folder header.
const HIDDEN_OPACITY: f32 = 0.55;

/// One line of text cut to `width` with an ellipsis, left aligned at `at` or centred on it.
pub(crate) fn paint_clipped(painter: &egui::Painter, text: &str, font: egui::FontId, colour: Color32, at: egui::Pos2, width: f32, centred: bool) {
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, colour, width);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('\u{2026}');
    let galley = painter.layout_job(job);
    let x = if centred { at.x - galley.size().x / 2.0 } else { at.x };
    painter.galley(egui::pos2(x, at.y - galley.size().y / 2.0), galley, Color32::PLACEHOLDER);
}

#[cfg(test)]
mod tests {
    use super::count_label;

    #[test]
    fn the_header_count_reads_as_expected() {
        assert_eq!(count_label(0, 0), "0 photos");
        assert_eq!(count_label(1, 0), "1 photo");
        assert_eq!(count_label(999, 0), "999 photos");
        assert_eq!(count_label(1000, 0), "1,000 photos");
        assert_eq!(count_label(1234567, 0), "1,234,567 photos");
        assert_eq!(count_label(73, 5), "68 photos, 5 videos");
        assert_eq!(count_label(2, 1), "1 photo, 1 video");
        assert_eq!(count_label(5, 5), "5 videos");
        assert_eq!(count_label(1, 1), "1 video");
    }

    use super::page_target;

    #[test]
    fn a_page_is_the_viewport_less_a_strip_and_stops_at_the_top() {
        assert_eq!(page_target(0.0, 800.0, 1), 760.0);
        assert_eq!(page_target(0.0, 200.0, 1), 175.0);
        assert_eq!(page_target(1000.0, 800.0, -1), 240.0);
        assert_eq!(page_target(100.0, 800.0, -1), 0.0);
        assert_eq!(page_target(0.0, 800.0, 3), 2280.0);
    }

    use super::*;

    fn row() -> FileRow {
        FileRow {
            duration_ms: None,
            id: 1,
            name: "a.jpg".into(),
            mtime: 0,
            taken_at: None,
            rating: 0,
            caption: Some("Sunny".into()),
            kind: FileKind::SupportedImage,
            thumb_state: ThumbState::Generated,
            hash: None,
            width: Some(4000),
            height: Some(3000),
            orientation: None,
            edit_digest: None,
            lat: None,
            lon: None,
            hidden: false,
            date_override: None,
            tags: vec!["mine".into()],
            file_tags: vec!["camera".into()],
            location_source: None,
        }
    }

    #[test]
    fn caption_text_follows_the_mode() {
        let f = row();
        assert_eq!(caption_text(&f, ThumbCaption::None), None);
        assert_eq!(caption_text(&f, ThumbCaption::Filename).as_deref(), Some("a.jpg"));
        assert_eq!(caption_text(&f, ThumbCaption::Caption).as_deref(), Some("Sunny"));
        assert_eq!(caption_text(&f, ThumbCaption::Resolution).as_deref(), Some("4000 \u{d7} 3000"));
        // The file's own keywords come first, then the user's tags.
        assert_eq!(caption_text(&f, ThumbCaption::Tags).as_deref(), Some("camera, mine"));
        let bare = FileRow { caption: None, width: None, tags: vec![], file_tags: vec![], ..f };
        // A mode with nothing to say still keeps its line, empty.
        assert_eq!(caption_text(&bare, ThumbCaption::Caption).as_deref(), Some(""));
        assert_eq!(caption_text(&bare, ThumbCaption::Resolution).as_deref(), Some(""));
        assert_eq!(caption_text(&bare, ThumbCaption::Tags).as_deref(), Some(""));
    }

    #[test]
    fn a_caption_mode_adds_one_label_line_to_the_row() {
        assert_eq!(row_height(192.0, ThumbCaption::None), 192.0);
        assert_eq!(row_height(192.0, ThumbCaption::Filename), 216.0);
        assert_eq!(row_height(128.0, ThumbCaption::Tags), 152.0);
    }

    #[test]
    fn an_unsupported_file_is_not_selectable_but_a_photo_is() {
        let f = row();
        assert!(selectable(&f));
        assert!(!selectable(&FileRow { kind: FileKind::Unsupported, ..f }));
    }

    #[test]
    fn keyboard_navigation_steps_over_unsupported_files() {
        // Two folders: [photo, raw, raw] and [raw, photo].
        let cells = [((0, 0), true), ((0, 1), false), ((0, 2), false), ((1, 0), false), ((1, 1), true)];
        // Right from the first photo lands on the raw next door; forward finds the next real photo.
        assert_eq!(nearest_in(&cells, (0, 1), true), Some((1, 1)));
        // Left from the last photo lands on a raw; backward finds the first photo.
        assert_eq!(nearest_in(&cells, (1, 0), false), Some((0, 0)));
        // Nothing further on: fall back the other way rather than stay on a raw.
        assert_eq!(nearest_in(&cells[..3], (0, 2), true), Some((0, 0)));
        // Nothing selectable at all: stay.
        assert_eq!(nearest_in(&[((0, 0), false), ((0, 1), false)], (0, 0), true), None);
    }

    #[test]
    fn a_pending_or_generated_thumbnail_is_low_res_until_core_makes_the_real_one() {
        let f = row();
        assert!(!low_res(&FileRow { hash: Some("h".into()), ..f.clone() }));
        assert!(low_res(&FileRow { thumb_state: ThumbState::EmbeddedShown, hash: Some("h".into()), ..f.clone() }));
        assert!(low_res(&FileRow { thumb_state: ThumbState::Generated, hash: None, ..f }));
    }

    fn days(starts: &[usize]) -> Vec<Day> {
        starts.iter().enumerate().map(|(i, &start)| Day { day: i as u8 + 1, start }).collect()
    }

    type Spans = Vec<(usize, usize)>;

    /// Photo rows as (start, len), and heading rows as (first day, end day).
    fn shape(l: &Layout) -> (Spans, Spans) {
        let photos = l.rows.iter().filter_map(|r| if let Row::Photos { start, len, .. } = r { Some((*start, *len)) } else { None });
        let heads = l.rows.iter().filter_map(|r| if let Row::Days { first, end, .. } = r { Some((*first, *end)) } else { None });
        (photos.collect(), heads.collect())
    }

    #[test]
    fn small_days_share_a_row_and_a_long_day_stands_alone() {
        // Days of 1, 2, 2, 6 and 1 photos, four to a row.
        let d = days(&[0, 1, 3, 5, 11]);
        let l = Layout::build([(12, &d[..])].into_iter(), 4, 100.0);
        assert_eq!(shape(&l), (vec![(0, 3), (3, 2), (5, 4), (9, 2), (11, 1)], vec![(0, 2), (2, 3), (3, 4), (4, 5)]));
        assert_eq!(l.total(), HEADER_H + 4.0 * DAY_H + 5.0 * 100.0 + CELL_PAD);
        // One column: every day on its own.
        assert_eq!(shape(&Layout::build([(12, &d[..])].into_iter(), 1, 100.0)).1.len(), 5);
    }

    #[test]
    fn without_days_rows_are_full_but_the_last() {
        let l = Layout::build([(5, &[][..]), (0, &[][..]), (4, &[][..])].into_iter(), 4, 100.0);
        assert_eq!(shape(&l), (vec![(0, 4), (4, 1), (0, 4)], vec![]));
        assert_eq!(l.total(), 3.0 * (HEADER_H + CELL_PAD) + 300.0);
    }

    #[test]
    fn a_photo_is_found_under_its_heading() {
        let d = days(&[0, 1, 3, 5, 11]);
        let l = Layout::build([(12, &d[..])].into_iter(), 4, 100.0);
        for at in 0..12 {
            let row = l.row_of(0, at).unwrap();
            assert!(matches!(l.rows[row], Row::Photos { start, len, .. } if (start..start + len).contains(&at)), "{at}");
        }
        assert_eq!(l.heading_of(l.row_of(0, 0).unwrap()), Some(1));
        // The second row of the long day has photos above it, not a heading.
        assert_eq!(l.heading_of(l.row_of(0, 9).unwrap()), None);
        assert_eq!(l.row_of(1, 0), None);
    }

    #[test]
    fn up_and_down_keep_the_column_across_days_and_groups() {
        let d = days(&[0, 1, 3, 5, 11]);
        let l = Layout::build([(12, &d[..]), (3, &[][..]), (4, &[][..])].into_iter(), 4, 100.0);
        let step = |g, at, down| l.step_row(g, at, down, |g| g != 1);
        assert_eq!(step(0, 2, true), Some((0, 4)));
        assert_eq!(step(0, 4, true), Some((0, 6)));
        assert_eq!(step(0, 8, true), Some((0, 10)));
        assert_eq!(step(0, 6, false), Some((0, 4)));
        // Group 1 is not loaded, so it is passed over both ways.
        assert_eq!(step(0, 11, true), Some((2, 0)));
        assert_eq!(step(2, 3, false), Some((0, 11)));
        assert_eq!((step(0, 0, false), step(2, 0, true)), (None, None));
    }
}
