//! The folder pane on the left, a Folders
//! collection with a tree view (one node per root, nested folders) and a flat
//! view (every folder, in the grid's order, under year dividers for the date
//! sort), or in the Date view the years and months photos were taken in. Only the
//! rows on screen are laid out.

use qicasa_core::pathkey::trim_key;
use std::collections::HashSet;
use std::time::Instant;

use eframe::egui::{self, Color32, Rect, Sense, Shape, Stroke, Vec2};

use crate::albums::sidebar::{AlbumsSection, TagsSection};
use crate::albums::{AlbumKey, Source};
use crate::commands::{Command, Entry};
use crate::dates::{month_name, DateOrder, GroupKey};
use crate::immich::{sidebar::ImmichSection, Immich};
use crate::library::Library;
use crate::order::{FlatSort, FolderView};
use qicasa_core::db::PlaceCount;

use crate::people::{sidebar::PeopleSection, Selection};
use crate::places::sidebar::PlacesSection;
use crate::style::*;
use crate::tree::{self, RootTree};
use crate::uistate::UiState;

/// A folder the user clicked. The grid scrolls to its section, or for a folder
/// with no photos of its own, to the first section below it.
pub struct Goto {
    pub path: String,
    pub folder_id: Option<i64>,
    /// The folder was already the highlighted one. From a People page that means "back to
    /// the grid where I was", not a jump.
    pub same: bool,
}

/// What a click in the pane asks the app to do.
pub enum Action {
    /// Show the folder in the grid.
    Goto(Goto),
    /// Show a group of the Date view; `same` as in `Goto`.
    Date { key: GroupKey, same: bool },
    /// Show a People page.
    People(Selection),
    /// Show an album, an auto album or a tag.
    Surface(Source),
    /// Show a remote Immich album: its id and name.
    Immich(String, String),
}

/// The page that is up, so its row is the highlighted one and the folders are not.
#[derive(Clone, Copy, Default)]
pub struct Active<'a> {
    pub people: Option<Selection>,
    /// The album, auto album, tag or place page showing, if one is.
    pub surface: Option<&'a Source>,
    /// The remote album page showing, by id.
    pub immich: Option<&'a str>,
}

/// Builders for the pane's right-click menus.
pub struct Menus<'a> {
    /// A folder row's menu, by folder path.
    pub folder: &'a dyn Fn(&str, &Library) -> Vec<Entry>,
    /// An album row's menu.
    pub album: &'a dyn Fn(AlbumKey) -> Vec<Entry>,
}

struct RootEntry {
    id: i64,
    path: String,
    name: String,
    online: bool,
    tree: RootTree,
}

#[derive(Clone, Copy)]
enum Row {
    Root(usize),
    Node { root: usize, node: usize, depth: usize },
    /// Sidebar scanning: under an expanded root whose folder tree is still empty.
    Scanning,
    Year(i32),
    Flat(usize),
    /// The flat date sort's divider over the folders with no dated photo.
    NoYear,
    /// The Date view: a year with its photo count and its first group, a month, the "No date"
    /// heading, and a folder's photos with no date.
    DateYear { year: i32, count: usize, first: usize },
    DateMonth(usize),
    NoDate { count: usize, first: usize },
    Undated(usize),
}

/// The "No date" heading's key in the expansion set.
const NO_DATE: &str = "nodate";

/// A year's key in the expansion set.
fn year_key(year: i32) -> String {
    format!("year:{year}")
}

#[derive(PartialEq)]
struct RowsKey {
    structure: usize,
    expand: usize,
    view: FolderView,
}

pub struct Sidebar {
    pub albums: AlbumsSection,
    tags: TagsSection,
    immich: ImmichSection,
    people: PeopleSection,
    places: PlacesSection,
    /// A People page is showing, so no folder is highlighted.
    folders_dim: bool,
    folders_open: bool,
    expanded: HashSet<String>,
    collapsed_roots: HashSet<i64>,
    /// The highlighted folder's absolute path: the last click, or the topmost section on screen.
    selected_path: Option<String>,
    /// The highlighted group of the Date view.
    selected_date: Option<GroupKey>,
    roots: Vec<RootEntry>,
    rows: Vec<Row>,
    key: Option<RowsKey>,
    /// Bumped whenever `expanded` or `collapsed_roots` changes, so the row list is rebuilt.
    expand_version: usize,
    scroll_to_selected: bool,
    offset_y: f32,
    /// Time spent building trees and rows last time, for the status bar.
    pub built_in: std::time::Duration,
    /// Commands picked from a folder row's right-click menu, with that row's path; the app runs them.
    pub commands: Vec<(Command, String)>,
}

impl Default for Sidebar {
    fn default() -> Self {
        Sidebar {
            albums: AlbumsSection::default(),
            tags: TagsSection::default(),
            immich: ImmichSection::default(),
            people: PeopleSection::default(),
            places: PlacesSection::default(),
            folders_dim: false,
            folders_open: true,
            expanded: HashSet::new(),
            collapsed_roots: HashSet::new(),
            selected_path: None,
            selected_date: None,
            roots: Vec::new(),
            rows: Vec::new(),
            key: None,
            expand_version: 0,
            scroll_to_selected: false,
            offset_y: 0.0,
            built_in: Default::default(),
            commands: Vec::new(),
        }
    }
}

impl Sidebar {
    /// Take the open/closed state saved by the last run.
    pub fn apply_saved(&mut self, st: &UiState) {
        self.albums.set_open(!st.collapsed_sections.contains("albums"));
        self.tags.set_open(!st.collapsed_sections.contains("tags"));
        self.immich.set_open(!st.collapsed_sections.contains("immich"));
        self.people.set_open(!st.collapsed_sections.contains("people"));
        self.places.set_open(!st.collapsed_sections.contains("places"));
        self.folders_open = !st.collapsed_sections.contains("folders");
        self.people.set_sort_pref(st.people_sort);
        self.expanded = st.expanded_nodes.iter().cloned().collect();
        self.collapsed_roots = st.collapsed_roots.iter().copied().collect();
        self.expand_version += 1;
    }

    /// Put the state worth keeping into `st`.
    pub fn write_to(&self, st: &mut UiState) {
        st.collapsed_sections = [
            ("albums", self.albums.is_open()),
            ("folders", self.folders_open),
            ("immich", self.immich.is_open()),
            ("people", self.people.is_open()),
            ("places", self.places.is_open()),
            ("tags", self.tags.is_open()),
        ]
            .into_iter()
            .filter(|(_, open)| !open)
            .map(|(name, _)| name.to_owned())
            .collect();
        st.people_sort = self.people.sort_pref();
        st.expanded_nodes = self.expanded.iter().cloned().collect();
        st.collapsed_roots = self.collapsed_roots.iter().copied().collect();
    }

    pub fn highlighted(&self) -> Option<&str> {
        self.selected_path.as_deref()
    }

    pub fn highlighted_date(&self) -> Option<GroupKey> {
        self.selected_date
    }

    /// The Date view's `sync_to`: highlight the group, open what holds it and bring it into view.
    pub fn sync_to_date(&mut self, key: GroupKey) {
        self.selected_date = Some(key);
        self.scroll_to_selected = true;
        self.open_date(key);
    }

    fn open_date(&mut self, key: GroupKey) {
        let parent = match key {
            GroupKey::Month(year, _) => year_key(year),
            GroupKey::Undated(_) => NO_DATE.to_owned(),
            GroupKey::Folder(_) => return,
        };
        if self.expanded.insert(parent) {
            self.expand_version += 1;
        }
    }

    /// The grid scrolled to the section at `path`: highlight it, open its ancestors
    /// in the tree, and bring its row into view.
    pub fn sync_to(&mut self, lib: &Library, path: &str) {
        self.ensure_built(lib);
        self.selected_path = Some(path.to_owned());
        self.scroll_to_selected = true;
        if lib.view != FolderView::Tree {
            return;
        }
        let mut changed = false;
        for r in &self.roots {
            let (add, remove) = tree::open_ancestors(&r.tree, r.id, path);
            let inside = qicasa_core::pathkey::strip_root(path, &r.path).is_some();
            if inside {
                changed |= self.collapsed_roots.remove(&r.id);
            }
            for k in remove {
                changed |= self.expanded.remove(&k);
            }
            for k in add {
                changed |= self.expanded.insert(k);
            }
        }
        if changed {
            self.expand_version += 1;
        }
    }

    fn ensure_built(&mut self, lib: &Library) {
        let key = RowsKey { structure: lib.structure_version, expand: self.expand_version, view: lib.view };
        if self.key.as_ref() == Some(&key) {
            return;
        }
        let started = Instant::now();
        // The Date view shows no folder tree, and leaving it always changes the structure version.
        if lib.view != FolderView::Date && self.key.as_ref().is_none_or(|k| k.structure != key.structure) {
            self.roots = lib
                .roots_in_order()
                .into_iter()
                .map(|r| {
                    let folders: Vec<&_> = lib.folders.iter().filter(|f| f.root_id == r.id && (lib.show_hidden || !f.hidden)).collect();
                    let name = qicasa_core::pathkey::key_name(&r.path).to_owned();
                    RootEntry { id: r.id, path: r.path.clone(), name, online: r.online, tree: tree::build_tree(&folders, &r.path) }
                })
                .collect();
        }
        self.rows.clear();
        match lib.view {
            FolderView::Tree => {
                for (ri, root) in self.roots.iter().enumerate() {
                    self.rows.push(Row::Root(ri));
                    if self.collapsed_roots.contains(&root.id) {
                        continue;
                    }
                    if root.tree.top.is_empty() {
                        self.rows.push(Row::Scanning);
                        continue;
                    }
                    let mut stack: Vec<(usize, usize)> = root.tree.top.iter().rev().map(|&n| (n, 0)).collect();
                    while let Some((n, depth)) = stack.pop() {
                        self.rows.push(Row::Node { root: ri, node: n, depth });
                        let node = &root.tree.nodes[n];
                        let key = tree::node_key(root.id, node, depth);
                        if !node.children.is_empty() && tree::is_expanded(&key, depth, &self.expanded) {
                            stack.extend(node.children.iter().rev().map(|&c| (c, depth + 1)));
                        }
                    }
                }
            }
            FolderView::Flat => {
                let mut last_year = None;
                let mut undated = false;
                for (i, s) in lib.sections.iter().enumerate() {
                    // Year dividers belong to the date sort only.
                    if lib.flat_sort == FlatSort::Date {
                        if s.row.date.is_none() && !undated {
                            self.rows.push(Row::NoYear);
                            undated = true;
                        }
                        if let Some(y) = s.row.date.and_then(crate::order::taken_year) {
                            if last_year != Some(y) {
                                self.rows.push(Row::Year(y));
                                last_year = Some(y);
                            }
                        }
                    }
                    self.rows.push(Row::Flat(i));
                }
            }
            FolderView::Date => {
                let year_of = |k: GroupKey| if let GroupKey::Month(y, _) = k { Some(y) } else { None };
                let mut first = 0;
                // One run per year, then one of everything with no date.
                for run in lib.date_groups().chunk_by(|a, b| year_of(a.key) == year_of(b.key)) {
                    let count = run.iter().map(|g| g.photos.len()).sum();
                    let groups = first..first + run.len();
                    match year_of(run[0].key) {
                        Some(year) => {
                            self.rows.push(Row::DateYear { year, count, first });
                            if self.expanded.contains(&year_key(year)) {
                                self.rows.extend(groups.clone().map(Row::DateMonth));
                            }
                        }
                        None => {
                            self.rows.push(Row::NoDate { count, first });
                            if self.expanded.contains(NO_DATE) {
                                self.rows.extend(groups.clone().map(Row::Undated));
                            }
                        }
                    }
                    first = groups.end;
                }
            }
        }
        self.key = Some(key);
        self.built_in = started.elapsed();
    }

    /// Draw the pane: the Albums, People, Tags and Places collections, then Folders. `active` is
    /// the People or album page showing, if one is. `menus` builds the folder and album rows'
    /// right-click menus.
    pub fn show(&mut self, ui: &mut egui::Ui, lib: &mut Library, immich: &mut Immich, active: Active, places: &[PlaceCount], menus: Menus) -> Option<Action> {
        let mut action = self.albums.show(ui, lib, active.surface, menus.album).map(Action::Surface);
        if let Some(sel) = self.people.show(ui, lib, active.people) {
            action = Some(Action::People(sel));
        }
        if let Some(src) = self.tags.show(ui, lib, active.surface) {
            action = Some(Action::Surface(src));
        }
        if let Some(src) = self.places.show(ui, places, active.surface) {
            action = Some(Action::Surface(src));
        }
        if let Some((id, name)) = self.immich.show(ui, immich, active.immich) {
            action = Some(Action::Immich(id, name));
        }
        self.folders_dim = active.people.is_some() || active.surface.is_some() || active.immich.is_some();
        self.show_folders(ui, lib, menus.folder).or(action)
    }

    /// The Folders collection, or Dates in the Date view. Returns what the user clicked, if anything.
    fn show_folders(&mut self, ui: &mut egui::Ui, lib: &mut Library, folder_menu: &dyn Fn(&str, &Library) -> Vec<Entry>) -> Option<Action> {
        self.ensure_built(lib);
        self.collection_header(ui, lib);
        // The header may have changed the view, and the rows index into the old one's groups.
        self.ensure_built(lib);
        if !self.folders_open {
            return None;
        }
        if lib.view == FolderView::Flat {
            self.sort_row(ui, lib);
        } else if lib.view == FolderView::Date {
            self.date_row(ui, lib);
            // The rows may have changed order under it.
            self.ensure_built(lib);
        }
        if self.rows.is_empty() {
            let msg = match lib.view {
                FolderView::Tree => "No watched folders yet.",
                FolderView::Flat => "No folders yet.",
                FolderView::Date => "No photos yet.",
            };
            ui.label(egui::RichText::new(msg).size(12.0).color(TEXT_MUTED));
            return None;
        }

        let selected_row = if lib.view == FolderView::Date {
            self.selected_date.and_then(|key| self.rows.iter().position(|r| matches!(*r, Row::DateMonth(g) | Row::Undated(g) if lib.group_key(g) == Some(key))))
        } else {
            self.selected_path.as_deref().and_then(|p| self.rows.iter().position(|r| self.row_path(lib, *r).is_some_and(|rp| rp == p)))
        };
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        // Bring the highlighted row into view: scroll only as far as it takes ("nearest").
        if std::mem::take(&mut self.scroll_to_selected) {
            if let Some(i) = selected_row {
                let (top, bottom) = (i as f32 * TREE_ROW_H, (i + 1) as f32 * TREE_ROW_H);
                let h = ui.available_height();
                if top < self.offset_y {
                    area = area.vertical_scroll_offset(top);
                } else if bottom > self.offset_y + h {
                    area = area.vertical_scroll_offset(bottom - h);
                }
            }
        }

        let mut goto = None;
        let mut goto_date = None;
        let mut toggled_date: Option<String> = None;
        let mut picked: Vec<(Command, String)> = Vec::new();
        let mut toggled_node: Option<(String, usize)> = None;
        let mut toggled_root: Option<i64> = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        let out = area.show_rows(ui, TREE_ROW_H, self.rows.len(), |ui, range| {
            for i in range {
                match self.rows[i] {
                    Row::DateYear { first, .. } | Row::NoDate { first, .. } => {
                        let (name, key, count) = match self.rows[i] {
                            Row::DateYear { year, count, .. } => (year.to_string(), year_key(year), count),
                            Row::NoDate { count, .. } => ("No date".to_owned(), NO_DATE.to_owned(), count),
                            _ => continue,
                        };
                        let open = self.expanded.contains(&key);
                        let (clicked, caret_clicked, _) = tree_row(ui, TREE_ROW_PAD, false, Some(open), &name, count as i64, &name);
                        if caret_clicked {
                            toggled_date = Some(key);
                        } else if clicked {
                            goto_date = lib.group_key(first);
                        }
                    }
                    Row::DateMonth(g) | Row::Undated(g) => {
                        let Some(key) = lib.group_key(g) else { continue };
                        let selected = !self.folders_dim && self.selected_date == Some(key);
                        let pad = TREE_ROW_PAD + TREE_CARET_W + 2.0 + TREE_INDENT;
                        let count = lib.group_len(g) as i64;
                        let clicked = match key {
                            GroupKey::Month(year, month) => label_row(ui, pad, selected, month_name(month), count, &crate::dates::month_title(year, month)).clicked(),
                            GroupKey::Undated(id) | GroupKey::Folder(id) => {
                                let Some(s) = lib.section_index(id).map(|i| &lib.sections[i]) else { continue };
                                let resp = label_row(ui, pad, selected, s.name(), count, &s.row.path);
                                folder_context(&resp, &s.row.path, folder_menu, lib, &mut picked);
                                resp.clicked()
                            }
                        };
                        if clicked {
                            goto_date = Some(key);
                        }
                    }
                    Row::Year(_) | Row::NoYear => {
                        let text = if let Row::Year(y) = self.rows[i] { y.to_string() } else { "No date".to_owned() };
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_H), Sense::hover());
                        let galley = ui.painter().layout_no_wrap(text, small_heading_font(), TEXT_MUTED);
                        ui.painter().galley(egui::pos2(rect.left() + 10.0, rect.bottom() - 3.0 - galley.size().y), galley, TEXT_MUTED);
                    }
                    Row::Scanning => {
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_H), Sense::hover());
                        let mut job = egui::text::LayoutJob::default();
                        job.append("Scanning\u{2026}", 0.0, egui::TextFormat { font_id: egui::FontId::proportional(11.0), color: TEXT_MUTED, italics: true, ..Default::default() });
                        let galley = ui.painter().layout_job(job);
                        ui.painter().galley(egui::pos2(rect.left() + 20.0, rect.center().y - galley.size().y / 2.0), galley, TEXT_MUTED);
                    }
                    Row::Flat(si) => {
                        let s = &lib.sections[si];
                        let selected = !self.folders_dim && self.selected_path.as_deref() == Some(s.row.path.as_str());
                        let resp = label_row(ui, TREE_ROW_PAD, selected, s.name(), s.len() as i64, &s.row.path);
                        folder_context(&resp, &s.row.path, folder_menu, lib, &mut picked);
                        if resp.clicked() {
                            goto = Some(Goto { path: s.row.path.clone(), folder_id: Some(s.row.folder_id), same: false });
                        }
                    }
                    Row::Root(ri) => {
                        let root = &self.roots[ri];
                        let collapsed = self.collapsed_roots.contains(&root.id);
                        let selected = !self.folders_dim && self.selected_path.as_deref() == Some(trim_key(&root.path));
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_H), Sense::click());
                        let painter = ui.painter();
                        painter.rect_filled(rect, 0.0, BG_HEADER);
                        painter.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, BORDER));
                        let caret = Rect::from_min_size(rect.left_top() + Vec2::new(6.0, 0.0), Vec2::new(16.0, rect.height()));
                        let caret_resp = ui.interact(caret, ui.scope_id().with(("root-caret", root.id)), Sense::click());
                        paint_caret(ui.painter(), caret.center(), !collapsed, tree_caret_fg(caret_resp.hovered()), 5.0);
                        let name_rect = Rect::from_min_max(egui::pos2(caret.right() + 4.0, rect.top() + 1.0), egui::pos2(rect.right() - 16.0, rect.bottom() - 2.0));
                        if let Some(bg) = tree_row_bg(selected, resp.hovered() && !caret_resp.hovered()) {
                            ui.painter().rect_filled(name_rect, 0.0, bg);
                        }
                        let colour = if root.online { TEXT } else { TEXT_MUTED };
                        let clip = ui.painter().with_clip_rect(name_rect);
                        let name = clip.text(name_rect.left_center() + Vec2::new(4.0, 0.0), egui::Align2::LEFT_CENTER, &root.name, egui::FontId::proportional(12.0), colour);
                        if !root.online {
                            clip.text(egui::pos2(name.right() + 6.0, name_rect.center().y), egui::Align2::LEFT_CENTER, "OFFLINE", egui::FontId::proportional(9.0), ERROR);
                        }
                        if caret_resp.clicked() {
                            toggled_root = Some(root.id);
                        } else if resp.clicked() {
                            let norm = trim_key(&root.path).to_owned();
                            let folder_id = lib.folders.iter().find(|f| f.root_id == root.id && f.path == norm).map(|f| f.id);
                            goto = Some(Goto { path: norm, folder_id, same: false });
                        }
                        folder_context(&resp, trim_key(&root.path), folder_menu, lib, &mut picked);
                        resp.on_hover_text(&root.path);
                    }
                    Row::Node { root, node, depth } => {
                        let r = &self.roots[root];
                        let n = &r.tree.nodes[node];
                        let key = tree::node_key(r.id, n, depth);
                        let open = tree::is_expanded(&key, depth, &self.expanded);
                        let selected = !self.folders_dim && self.selected_path.as_deref() == Some(n.abs_path.as_str());
                        let pad = TREE_ROW_PAD + depth as f32 * TREE_INDENT;
                        // A folder shows its own photo count; one with none of its own shows nothing.
                        let count = n.folder_id.and_then(|id| lib.section_index(id)).map_or(n.file_count, |si| lib.sections[si].len() as i64);
                        let has_children = !n.children.is_empty();
                        let (clicked, caret_clicked, resp) = tree_row(ui, pad, selected, has_children.then_some(open), &n.segment, count, &n.abs_path);
                        folder_context(&resp, &n.abs_path, folder_menu, lib, &mut picked);
                        if caret_clicked {
                            toggled_node = Some((key, depth));
                        } else if clicked {
                            goto = Some(Goto { path: n.abs_path.clone(), folder_id: n.folder_id, same: false });
                        }
                    }
                }
            }
        });
        self.offset_y = out.state.clamped_offset().y;
        self.commands.extend(picked);

        if let Some((key, depth)) = toggled_node {
            tree::toggle(&key, depth, &mut self.expanded);
            self.expand_version += 1;
        }
        if let Some(id) = toggled_root {
            if !self.collapsed_roots.remove(&id) {
                self.collapsed_roots.insert(id);
            }
            self.expand_version += 1;
        }
        if let Some(g) = goto.as_mut() {
            g.same = self.selected_path.as_deref() == Some(g.path.as_str());
            self.selected_path = Some(g.path.clone());
        }
        if let Some(key) = toggled_date {
            if !self.expanded.remove(&key) {
                self.expanded.insert(key);
            }
            self.expand_version += 1;
        }
        if let Some(key) = goto_date {
            let same = self.selected_date == Some(key);
            self.selected_date = Some(key);
            self.open_date(key);
            return Some(Action::Date { key, same });
        }
        goto.map(Action::Goto)
    }

    /// The absolute path a row stands for, for finding the highlighted one.
    fn row_path<'a>(&'a self, lib: &'a Library, row: Row) -> Option<&'a str> {
        match row {
            Row::Root(ri) => Some(trim_key(&self.roots[ri].path)),
            Row::Node { root, node, .. } => Some(self.roots[root].tree.nodes[node].abs_path.as_str()),
            Row::Flat(si) => Some(lib.sections[si].row.path.as_str()),
            Row::Year(_) | Row::NoYear | Row::Scanning | Row::DateYear { .. } | Row::DateMonth(_) | Row::NoDate { .. } | Row::Undated(_) => None,
        }
    }

    /// Sidebar collection header: caret, FOLDERS or DATES (count), and the view toggle.
    fn collection_header(&mut self, ui: &mut egui::Ui, lib: &mut Library) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let (title, count) = match lib.view {
                FolderView::Tree => ("Folders", lib.roots.len()),
                FolderView::Flat => ("Folders", lib.sections.len()),
                FolderView::Date => ("Dates", lib.date_groups().iter().filter(|g| matches!(g.key, GroupKey::Month(..))).count()),
            };
            if collection_toggle(ui, title, count, self.folders_open) {
                self.folders_open = !self.folders_open;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let mut view = lib.view;
                // Right to left, so the first drawn is the last read.
                if view_button(ui, ViewIcon::Date, lib.view == FolderView::Date, "Date view").clicked() {
                    view = FolderView::Date;
                }
                if view_button(ui, ViewIcon::Flat, lib.view == FolderView::Flat, "Flat folder view").clicked() {
                    view = FolderView::Flat;
                }
                if view_button(ui, ViewIcon::Tree, lib.view == FolderView::Tree, "Tree view").clicked() {
                    view = FolderView::Tree;
                }
                if view != lib.view {
                    lib.set_order(view, lib.flat_sort, lib.reverse);
                }
            });
        });
        ui.add_space(2.0);
    }

    /// The Date view's row: which month comes first, day or month headings, and the reverse button.
    fn date_row(&mut self, ui: &mut egui::Ui, lib: &mut Library) {
        let mut order: DateOrder = lib.date_order;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let label = |oldest: bool| if oldest { "Oldest first" } else { "Newest first" };
            let small = |t: &str| egui::RichText::new(t).size(11.0).color(TEXT_DIM);
            egui::ComboBox::from_id_salt("date-order")
                .width((ui.available_width() - 124.0).max(60.0))
                .selected_text(small(label(order.oldest_first)))
                .show_ui(ui, |ui| {
                    for oldest in [false, true] {
                        ui.selectable_value(&mut order.oldest_first, oldest, label(oldest));
                    }
                })
                .response
                .on_hover_text("Which month comes first");
            ui.selectable_value(&mut order.by_day, true, small("Day")).on_hover_text("Group by day");
            ui.selectable_value(&mut order.by_day, false, small("Month")).on_hover_text("Group by month");
            if view_button(ui, ViewIcon::Reverse, order.reverse, "Reverse the photos in each month").clicked() {
                order.reverse = !order.reverse;
            }
        });
        lib.set_date_order(order);
        ui.add_space(2.0);
    }

    /// Sidebar flat sort row: the sort dropdown and the reverse button, flat view only.
    fn sort_row(&mut self, ui: &mut egui::Ui, lib: &mut Library) {
        ui.horizontal(|ui| {
            let mut sort = lib.flat_sort;
            let mut reverse = lib.reverse;
            ui.spacing_mut().item_spacing.x = 4.0;
            egui::ComboBox::from_id_salt("flat-sort")
                .width(ui.available_width() - 34.0)
                .selected_text(egui::RichText::new(sort.label()).size(11.0).color(TEXT_DIM))
                .show_ui(ui, |ui| {
                    for s in FlatSort::ALL {
                        ui.selectable_value(&mut sort, s, s.label());
                    }
                });
            if view_button(ui, ViewIcon::Reverse, reverse, "Reverse sort").clicked() {
                reverse = !reverse;
            }
            if (sort, reverse) != (lib.flat_sort, lib.reverse) {
                lib.set_order(lib.view, sort, reverse);
            }
        });
        ui.add_space(2.0);
    }
}

fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The title button of a collection header: caret, TITLE (count). True when clicked, to open or shut it.
pub fn collection_toggle(ui: &mut egui::Ui, title: &str, count: usize, open: bool) -> bool {
    collection_toggle_opt(ui, title, Some(count), open)
}

/// `collection_toggle` with no count when it is not known (the Immich header while the server
/// has not answered or cannot be reached).
pub fn collection_toggle_opt(ui: &mut egui::Ui, title: &str, count: Option<usize>, open: bool) -> bool {
    let label = match count {
        Some(n) => format!("{} ({})", title.to_uppercase(), thousands(n)),
        None => title.to_uppercase(),
    };
    let galley = ui.painter().layout_no_wrap(label, small_heading_font(), TEXT_MUTED);
    let size = Vec2::new(galley.size().x + 24.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 0.0, BG_HOVER);
    }
    paint_caret(ui.painter(), egui::pos2(rect.left() + 9.0, rect.center().y), open, TEXT_MUTED, 4.0);
    ui.painter().galley(egui::pos2(rect.left() + 18.0, rect.center().y - galley.size().y / 2.0), galley, TEXT_MUTED);
    resp.on_hover_text(if open { format!("Hide {title}") } else { format!("Show {title}") }).clicked()
}

/// A filled triangle: pointing down when open, right when closed.
pub(crate) fn paint_caret(painter: &egui::Painter, c: egui::Pos2, open: bool, colour: Color32, r: f32) {
    let pts = if open {
        vec![c + Vec2::new(-r, -r * 0.6), c + Vec2::new(r, -r * 0.6), c + Vec2::new(0.0, r * 0.8)]
    } else {
        vec![c + Vec2::new(-r * 0.6, -r), c + Vec2::new(-r * 0.6, r), c + Vec2::new(r * 0.8, 0.0)]
    };
    painter.add(Shape::convex_polygon(pts, colour, Stroke::NONE));
}

/// A folder row's right-click menu (`useFolderContextMenu`): what it picks goes to `picked`.
fn folder_context(resp: &egui::Response, path: &str, menu: &dyn Fn(&str, &Library) -> Vec<Entry>, lib: &Library, picked: &mut Vec<(Command, String)>) {
    resp.context_menu(|ui| {
        if let Some(cmd) = crate::menu_ui::show(ui, &menu(path, lib)) {
            picked.push((cmd, path.to_owned()));
        }
    });
}

/// One folder row of the tree: caret, name, count at the right edge.
/// Returns (label clicked, caret clicked, the row's response).
fn tree_row(ui: &mut egui::Ui, pad: f32, selected: bool, caret: Option<bool>, name: &str, count: i64, path: &str) -> (bool, bool, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_H), Sense::click());
    let caret_rect = Rect::from_min_size(rect.left_top() + Vec2::new(pad, 0.0), Vec2::new(TREE_CARET_W, rect.height()));
    let caret_resp = caret.map(|_| ui.interact(caret_rect, ui.scope_id().with(("caret", path)), Sense::click()));
    let caret_hovered = caret_resp.as_ref().is_some_and(|r| r.hovered());
    let label_left = caret_rect.right() + 2.0;
    paint_label(ui, rect, label_left, selected, resp.hovered() && !caret_hovered, name, count);
    if let Some(open) = caret {
        paint_caret(ui.painter(), caret_rect.center(), open, tree_caret_fg(caret_hovered), 3.0);
    }
    let caret_clicked = caret_resp.is_some_and(|r| r.clicked());
    let resp = resp.on_hover_text(path);
    (resp.clicked() && !caret_clicked, caret_clicked, resp)
}

/// A flat-view row: the same look as a tree leaf, without the caret.
fn label_row(ui: &mut egui::Ui, left_pad: f32, selected: bool, name: &str, count: i64, path: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_H), Sense::click());
    paint_label(ui, rect, rect.left() + left_pad, selected, resp.hovered(), name, count);
    resp.on_hover_text(path)
}

/// Tree label button: name clipped on the left, the count flush right. The
/// selected row is filled edge to edge; hover fills the label button only.
fn paint_label(ui: &egui::Ui, row: Rect, label_left: f32, selected: bool, hovered: bool, name: &str, count: i64) {
    let painter = ui.painter();
    let button = Rect::from_min_max(egui::pos2(label_left, row.top() + 2.0), egui::pos2(row.right() - 14.0, row.bottom() - 2.0));
    if selected {
        painter.rect_filled(row, 0.0, BG_SELECTED);
    } else if let Some(bg) = tree_row_bg(false, hovered) {
        painter.rect_filled(button, 0.0, bg);
    }
    let fg = if hovered && !selected { TEXT } else { tree_label_fg(selected) };
    let mut right = button.right() - 4.0;
    if count > 0 {
        let g = painter.layout_no_wrap(format!("({})", thousands(count as usize)), folder_count_font(), TEXT_MUTED);
        let w = g.size().x;
        painter.galley(egui::pos2(right - w, button.center().y - g.size().y / 2.0), g, TEXT_MUTED);
        right -= w + 7.0;
    }
    let clip = painter.with_clip_rect(Rect::from_min_max(button.left_top(), egui::pos2(right.max(button.left()), button.bottom())));
    clip.text(egui::pos2(button.left() + 2.0, button.center().y), egui::Align2::LEFT_CENTER, name, tree_label_font(), fg);
}

#[derive(Clone, Copy)]
enum ViewIcon {
    Tree,
    Flat,
    Date,
    Reverse,
}

/// A view toggle button with its glyph drawn as lines (the Unicode glyphs are not in every font).
fn view_button(ui: &mut egui::Ui, icon: ViewIcon, active: bool, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 20.0), Sense::click());
    let (bg, fg) = sidebar_view_btn_colors(active, resp.hovered());
    let painter = ui.painter();
    if let Some(bg) = bg {
        painter.rect_filled(rect, 0.0, bg);
    }
    let stroke = Stroke::new(1.0, fg);
    let c = rect.center();
    let at = |x: f32, y: f32| egui::pos2(c.x + x, c.y + y);
    match icon {
        ViewIcon::Tree => {
            painter.rect_stroke(Rect::from_min_max(at(-4.5, -4.5), at(4.5, 4.5)), 0.0, stroke, egui::StrokeKind::Middle);
            painter.line_segment([at(-2.5, 0.0), at(2.5, 0.0)], stroke);
        }
        ViewIcon::Flat => {
            for y in [-4.0, 0.0, 4.0] {
                painter.line_segment([at(-5.0, y), at(5.0, y)], stroke);
            }
        }
        ViewIcon::Date => {
            // A calendar page: a frame, its heading bar and two binding rings.
            painter.rect_stroke(Rect::from_min_max(at(-5.0, -4.0), at(5.0, 5.0)), 0.0, stroke, egui::StrokeKind::Middle);
            painter.line_segment([at(-5.0, -1.0), at(5.0, -1.0)], stroke);
            for x in [-2.5, 2.5] {
                painter.line_segment([at(x, -6.0), at(x, -4.0)], stroke);
            }
        }
        ViewIcon::Reverse => {
            // Two arrows side by side: one up, one down.
            painter.line_segment([at(-3.0, 5.0), at(-3.0, -5.0)], stroke);
            painter.line(vec![at(-5.5, -2.5), at(-3.0, -5.5), at(-0.5, -2.5)], stroke);
            painter.line_segment([at(3.0, -5.0), at(3.0, 5.0)], stroke);
            painter.line(vec![at(0.5, 2.5), at(3.0, 5.5), at(5.5, 2.5)], stroke);
        }
    }
    resp.on_hover_text(tip)
}
