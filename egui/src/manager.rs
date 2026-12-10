//! Tools > Folder Manager: a tree of the watched folders on the left; on the right
//! the scan rule of the selected folder (Scan Always, Remove from qicasa, Detect
//! faces) and the list of watched roots. Nothing reaches core until OK: a removal, an ignore or a faces change is
//! staged here, and Cancel, Escape or a click outside leave everything as it was.
//!
//! An "Add Folder..." button sits under the root list (Picasa's own dialog had one).
//! It adds at once, as File > Add Folder to qicasa does.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Align2, Color32, Id, Rect, RichText, Sense, Stroke, Vec2};
use qicasa_core::api;
use qicasa_core::db::{FolderRow, RootRow};

use crate::modal::{self, Outcome, Spec};
use crate::ops::Env;
use crate::photo_dialogs::{actions, btn, label};
use crate::sidebar::paint_caret;
use crate::style::*;
use crate::tree::{self, RootTree};

/// Picasa's "Confirm Remove Watched Folder" wording, shared with Folder > Remove from qicasa.
pub const REMOVE_TITLE: &str = "Confirm Remove Watched Folder";
pub const REMOVE_TEXT: &str = "If you remove a watched folder, new items that you add to that folder on disk will not be automatically added to qicasa. Are you sure you want to do this?\n\nThe photos and their sidecars stay on disk; nothing is deleted.";
const NO_FACES_TITLE: &str = "Turn Off Face Detection";
const NO_FACES_TEXT: &str = "The face pass will skip this folder and its subfolders. Faces already found in these photos will be deleted, including any names given to them, unless the same photo is also kept in a folder that still has face detection.\n\nThe photos themselves are not changed.";

const WIDTH: f32 = 640.0;
const TREE_MAX_H: f32 = 320.0;

pub enum Event {
    Open,
    Close,
    /// OK applied the staged changes: read the library again.
    Applied,
    /// The Add Folder button: open the picker.
    AddFolder,
}

/// The library as the dialog needs it, read from the app each frame.
pub struct View<'a> {
    pub roots: &'a [RootRow],
    pub folders: &'a [FolderRow],
    pub structure_version: usize,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Sel {
    path: String,
    is_root: bool,
    root_id: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Watched,
    Removed,
}

/// What OK would send to core, only where the staged value differs from what core has.
#[derive(Debug, PartialEq, Eq, Default)]
struct Plan {
    remove_roots: Vec<i64>,
    ignore: Vec<(String, bool)>,
    /// (path, faces enabled)
    faces: Vec<(String, bool)>,
}

/// The scan rules as loaded, and the changes staged on top of them (`ignoreOverlay`,
/// `noFacesOverlay`, `removedRoots`).
#[derive(Default)]
struct Rules {
    loaded_ignored: HashSet<String>,
    loaded_no_faces: HashSet<String>,
    removed_roots: HashSet<i64>,
    ignore_overlay: HashMap<String, bool>,
    faces_overlay: HashMap<String, bool>,
}

impl Rules {
    fn ignored(&self, path: &str) -> bool {
        self.ignore_overlay.get(path).copied().unwrap_or_else(|| self.loaded_ignored.contains(path))
    }

    fn no_faces(&self, path: &str) -> bool {
        self.faces_overlay.get(path).copied().unwrap_or_else(|| self.loaded_no_faces.contains(path))
    }

    /// A folder under one with face detection off is off too, and its own box cannot turn it back on.
    fn faces_off_above(&self, path: &str) -> bool {
        self.loaded_no_faces.iter().chain(self.faces_overlay.keys()).any(|p| qicasa_core::pathkey::strip_root(path, p).is_some_and(|rest| !rest.is_empty()) && self.no_faces(p))
    }

    fn faces_off(&self, path: &str) -> bool {
        self.no_faces(path) || self.faces_off_above(path)
    }

    fn state(&self, sel: &Sel) -> State {
        let removed = if sel.is_root { self.removed_roots.contains(&sel.root_id) } else { self.ignored(&sel.path) };
        if removed { State::Removed } else { State::Watched }
    }

    fn plan(&self) -> Plan {
        let mut remove_roots: Vec<i64> = self.removed_roots.iter().copied().collect();
        remove_roots.sort_unstable();
        let mut ignore: Vec<(String, bool)> = self.ignore_overlay.iter().filter(|(p, v)| **v != self.loaded_ignored.contains(*p)).map(|(p, v)| (p.clone(), *v)).collect();
        ignore.sort();
        let mut faces: Vec<(String, bool)> = self.faces_overlay.iter().filter(|(p, off)| **off != self.loaded_no_faces.contains(*p)).map(|(p, off)| (p.clone(), !*off)).collect();
        faces.sort();
        Plan { remove_roots, ignore, faces }
    }
}

/// A question asked over the dialog, and what a Yes stages.
enum Confirm {
    Remove(Sel),
    NoFaces(String),
}

/// The ignored folders and the folders with face detection off, as core lists them.
type ScanRules = (Vec<String>, Vec<String>);

pub struct FolderManager {
    rules: Rules,
    load: Option<Receiver<Result<ScanRules, String>>>,
    load_error: Option<String>,
    selection: Option<Sel>,
    collapsed: HashSet<String>,
    confirm: Option<Confirm>,
    applying: Option<Receiver<Result<(), String>>>,
    apply_error: Option<String>,
    /// Roots sorted by path and their trees, rebuilt when the library's structure changes.
    sorted: Vec<RootRow>,
    trees: Vec<RootTree>,
    built_for: Option<(usize, usize)>,
}

/// `normRootPath`.
fn norm_root(path: &str) -> String {
    let p = path.replace('\\', "/");
    qicasa_core::pathkey::trim_key(&p).to_owned()
}

fn root_name(path: &str) -> String {
    qicasa_core::pathkey::key_name(path).to_owned()
}

impl FolderManager {
    pub fn new(env: &Env) -> Self {
        let load = env.spawn(|state, _| Ok((api::library::list_ignored_folders(state), api::library::list_no_face_folders(state))));
        FolderManager {
            rules: Rules::default(),
            load: Some(load),
            load_error: None,
            selection: None,
            collapsed: HashSet::new(),
            confirm: None,
            applying: None,
            apply_error: None,
            sorted: Vec::new(),
            trees: Vec::new(),
            built_for: None,
        }
    }

    fn rebuild(&mut self, view: &View) {
        let key = (view.structure_version, view.roots.len());
        if self.built_for == Some(key) {
            return;
        }
        self.built_for = Some(key);
        let mut sorted = view.roots.to_vec();
        sorted.sort_by_key(|r| r.path.to_lowercase());
        self.trees = sorted
            .iter()
            .map(|r| {
                let mine: Vec<&FolderRow> = view.folders.iter().filter(|f| f.root_id == r.id).collect();
                tree::build_tree(&mine, &r.path)
            })
            .collect();
        self.sorted = sorted;
        // Land on the first root, as Picasa's dialog opened with a folder highlighted.
        if self.selection.as_ref().is_none_or(|s| !self.sorted.iter().any(|r| r.id == s.root_id)) {
            self.selection = self.sorted.first().map(|r| Sel { path: norm_root(&r.path), is_root: true, root_id: r.id });
        }
    }

    fn poll(&mut self, ctx: &egui::Context) -> Option<Event> {
        if let Some(rx) = &self.load {
            match rx.try_recv() {
                Ok(Ok((ignored, no_faces))) => {
                    self.rules.loaded_ignored = ignored.into_iter().collect();
                    self.rules.loaded_no_faces = no_faces.into_iter().collect();
                    self.load = None;
                }
                Ok(Err(e)) => {
                    self.load_error = Some(e);
                    self.load = None;
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(30)),
                Err(TryRecvError::Disconnected) => self.load = None,
            }
        }
        if let Some(rx) = &self.applying {
            match rx.try_recv() {
                Ok(Ok(())) => return Some(Event::Applied),
                Ok(Err(e)) => {
                    self.apply_error = Some(e);
                    self.applying = None;
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(30)),
                Err(TryRecvError::Disconnected) => {
                    self.apply_error = Some("Applying the changes did not finish.".to_owned());
                    self.applying = None;
                }
            }
        }
        None
    }

    /// OK: send the staged changes to core on a thread, in order, stopping at the first error.
    fn apply(&mut self, env: &Env) {
        if self.applying.is_some() {
            return;
        }
        self.apply_error = None;
        let plan = self.rules.plan();
        self.applying = Some(env.spawn(move |state, em| {
            for id in plan.remove_roots {
                api::library::remove_root(state, id)?;
            }
            for (path, ignored) in plan.ignore {
                api::library::set_folder_ignored(state, em, path, ignored)?;
            }
            for (path, enabled) in plan.faces {
                api::library::set_folder_faces(state, em, path, enabled)?;
            }
            Ok(())
        }));
    }

    fn choose_removed(&mut self) {
        let Some(sel) = self.selection.clone() else { return };
        if self.rules.state(&sel) == State::Removed {
            return;
        }
        self.confirm = Some(Confirm::Remove(sel));
    }

    fn choose_watched(&mut self) {
        let Some(sel) = self.selection.clone() else { return };
        if self.rules.state(&sel) == State::Watched {
            return;
        }
        // A root staged for removal has not been removed yet: just drop it from the staged set.
        if sel.is_root {
            self.rules.removed_roots.remove(&sel.root_id);
        } else {
            self.rules.ignore_overlay.insert(sel.path, false);
        }
    }

    fn toggle_faces(&mut self) {
        let Some(sel) = self.selection.clone() else { return };
        if self.rules.no_faces(&sel.path) {
            self.rules.faces_overlay.insert(sel.path, false);
        } else {
            self.confirm = Some(Confirm::NoFaces(sel.path));
        }
    }

    fn answer(&mut self, yes: bool) {
        let Some(confirm) = self.confirm.take() else { return };
        if !yes {
            return;
        }
        match confirm {
            Confirm::Remove(sel) if sel.is_root => {
                self.rules.removed_roots.insert(sel.root_id);
            }
            Confirm::Remove(sel) => {
                self.rules.ignore_overlay.insert(sel.path, true);
            }
            Confirm::NoFaces(path) => {
                self.rules.faces_overlay.insert(path, true);
            }
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, env: &Env, view: &View) -> Event {
        if let Some(done) = self.poll(ctx) {
            return done;
        }
        self.rebuild(view);
        let (mut ok, mut cancel, mut add) = (false, false, false);
        let spec = Spec { title: "Folder Manager", width: WIDTH, buttons: &[], enter: None };
        let outcome = modal::show(ctx, Id::unique("folder-manager"), &spec, |ui| {
            let gap = 16.0;
            let left_w = ((WIDTH - 24.0 - gap) * 0.55).floor();
            let right_w = WIDTH - 24.0 - gap - left_w;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(Vec2::new(left_w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(left_w);
                    self.tree_pane(ui);
                });
                ui.allocate_ui_with_layout(Vec2::new(right_w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(right_w);
                    self.side_pane(ui, &mut add);
                });
            });
            for e in [&self.load_error, &self.apply_error].into_iter().flatten() {
                ui.label(RichText::new(e).size(11.0).color(ERROR));
            }
            let applying = self.applying.is_some();
            let ok_label = if applying { "Applying\u{2026}" } else { "OK" };
            match actions(ui, &[btn(ok_label, true, !applying), btn("Cancel", false, !applying)]) {
                Some(0) => ok = true,
                Some(_) => cancel = true,
                None => {}
            }
        });
        let mut asked = None;
        if let Some(confirm) = &self.confirm {
            let (title, text) = match confirm {
                Confirm::Remove(_) => (REMOVE_TITLE, REMOVE_TEXT),
                Confirm::NoFaces(_) => (NO_FACES_TITLE, NO_FACES_TEXT),
            };
            let spec = Spec { title, width: 340.0, buttons: &modal::YES_NO, enter: Some(0) };
            match modal::show(ctx, Id::unique("folder-manager-confirm"), &spec, |ui| {
                ui.label(text);
            }) {
                Outcome::Button(0) => asked = Some(true),
                Outcome::Open => {}
                _ => asked = Some(false),
            }
        }
        if let Some(yes) = asked {
            self.answer(yes);
            return Event::Open;
        }
        if add {
            return Event::AddFolder;
        }
        if ok {
            self.apply(env);
        }
        // Escape or a click outside while a question is up answers the question, not the dialog.
        if (cancel || outcome == Outcome::Dismissed) && self.applying.is_none() && self.confirm.is_none() {
            return Event::Close;
        }
        Event::Open
    }

    // ── The left pane: the folder list ──────────────────────────────────────

    fn tree_pane(&mut self, ui: &mut egui::Ui) {
        label(ui, "Folder List");
        let rows = self.visible_rows();
        egui::Frame::new().stroke(Stroke::new(1.0, BORDER)).corner_radius(2).inner_margin(egui::Margin::symmetric(0, 4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Rows touch, so the scroll area's row arithmetic and the drawing agree.
            ui.spacing_mut().item_spacing.y = 0.0;
            if rows.is_empty() {
                ui.add_space(2.0);
                ui.label(RichText::new("No watched folders yet.").size(11.0).color(TEXT_MUTED));
                ui.add_space(2.0);
                return;
            }
            let mut clicked = None;
            let mut toggled = None;
            // As tall as the open rows, up to the cap (`max-height: 320px`).
            let height = (rows.len() as f32 * TREE_ROW_H).min(TREE_MAX_H);
            egui::ScrollArea::vertical().min_scrolled_height(height).max_height(height).auto_shrink([false, false]).show_rows(ui, TREE_ROW_H, rows.len(), |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for row in &rows[range] {
                    let selected = self.selection.as_ref().is_some_and(|s| s.path == row.sel.path && s.is_root == row.sel.is_root && s.root_id == row.sel.root_id);
                    let marks = Marks { removed: if row.sel.is_root { self.rules.removed_roots.contains(&row.sel.root_id) } else { self.rules.ignored(&row.sel.path) }, no_faces: self.rules.no_faces(&row.sel.path) };
                    let (select, caret) = paint_row(ui, row, selected, marks);
                    if select {
                        clicked = Some(row.sel.clone());
                    }
                    if caret {
                        toggled = Some(row.key.clone());
                    }
                }
            });
            if let Some(sel) = clicked {
                self.selection = Some(sel);
            }
            if let Some(key) = toggled {
                if !self.collapsed.remove(&key) {
                    self.collapsed.insert(key);
                }
            }
        });
    }

    /// The rows the open nodes show, in order.
    fn visible_rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (root, tree) in self.sorted.iter().zip(&self.trees) {
            let key = format!("root:{}", root.id);
            let open = !self.collapsed.contains(&key);
            rows.push(Row {
                depth: 0,
                name: root_name(&root.path),
                title: norm_root(&root.path),
                has_children: !tree.top.is_empty(),
                open,
                key,
                sel: Sel { path: norm_root(&root.path), is_root: true, root_id: root.id },
            });
            if open {
                for &t in &tree.top {
                    self.push_node(&mut rows, root.id, tree, t, 1);
                }
            }
        }
        rows
    }

    fn push_node(&self, rows: &mut Vec<Row>, root_id: i64, tree: &RootTree, at: usize, depth: usize) {
        let node = &tree.nodes[at];
        let key = format!("node:{root_id}:{}", node.abs_path);
        let open = !self.collapsed.contains(&key);
        rows.push(Row {
            depth,
            name: node.segment.clone(),
            title: node.abs_path.clone(),
            has_children: !node.children.is_empty(),
            open,
            key,
            sel: Sel { path: node.abs_path.clone(), is_root: false, root_id },
        });
        if open {
            for &c in &node.children {
                self.push_node(rows, root_id, tree, c, depth + 1);
            }
        }
    }

    // ── The right pane: the rule and the watched list ───────────────────────

    fn side_pane(&mut self, ui: &mut egui::Ui, add: &mut bool) {
        ui.spacing_mut().item_spacing.y = 6.0;
        label(ui, "For the current folder");
        let state = self.selection.as_ref().map(|s| self.rules.state(s));
        let none = self.selection.is_none();
        if radio(ui, "Scan Always", state == Some(State::Watched), !none) {
            self.choose_watched();
        }
        if radio(ui, "Remove from qicasa", state == Some(State::Removed), !none) {
            self.choose_removed();
        }
        let above = self.selection.as_ref().is_some_and(|s| self.rules.faces_off_above(&s.path));
        let detect = self.selection.as_ref().is_some_and(|s| !self.rules.faces_off(&s.path));
        let enabled = !none && state != Some(State::Removed) && !above;
        let resp = checkbox(ui, "Detect faces", detect, enabled);
        let resp = if above { resp.on_disabled_hover_text("Face detection is off for a folder above this one.") } else { resp };
        if resp.clicked() {
            self.toggle_faces();
        }

        ui.add_space(10.0);
        label(ui, "Watched Folders");
        let (hdr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 14.0), Sense::hover());
        ui.painter().text(hdr.left_center(), Align2::LEFT_CENTER, "Path", egui::FontId::proportional(10.0), TEXT_MUTED);
        ui.painter().hline(hdr.x_range(), hdr.bottom(), Stroke::new(1.0, BORDER));
        let watched: Vec<String> = self.sorted.iter().filter(|r| !self.rules.removed_roots.contains(&r.id)).map(|r| r.path.clone()).collect();
        egui::ScrollArea::vertical().id_salt("fm-watched").max_height(140.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            if watched.is_empty() {
                ui.label(RichText::new("None.").size(11.0).color(TEXT_MUTED));
            }
            for path in &watched {
                ui.add_space(2.0);
                ui.add(egui::Label::new(RichText::new(path).size(11.0).color(TEXT_DIM)).truncate()).on_hover_text(path);
                ui.add_space(2.0);
            }
        });
        ui.add_space(2.0);
        if ui.add(egui::Button::new(RichText::new("Add Folder\u{2026}").size(11.0).color(TEXT)).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, BORDER))).clicked() {
            *add = true;
        }
    }
}

struct Row {
    depth: usize,
    name: String,
    title: String,
    has_children: bool,
    open: bool,
    key: String,
    sel: Sel,
}

#[derive(Clone, Copy)]
struct Marks {
    removed: bool,
    no_faces: bool,
}

/// One tree row: caret, name, a red cross if removed, "no faces" if
/// detection is off. Returns (row clicked, caret clicked).
fn paint_row(ui: &mut egui::Ui, row: &Row, selected: bool, marks: Marks) -> (bool, bool) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_H), Sense::click());
    let pad = TREE_ROW_PAD + row.depth as f32 * TREE_INDENT;
    let caret_rect = Rect::from_min_size(rect.left_top() + Vec2::new(pad, 0.0), Vec2::new(TREE_CARET_W, rect.height()));
    let caret_resp = row.has_children.then(|| ui.interact(caret_rect, ui.scope_id().with(("fm-caret", &row.key)), Sense::click()));
    let caret_hovered = caret_resp.as_ref().is_some_and(|r| r.hovered());
    let painter = ui.painter();
    let hovered = resp.hovered() && !caret_hovered;
    let button = Rect::from_min_max(egui::pos2(caret_rect.right() + 2.0, rect.top() + 2.0), egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0));
    if selected {
        painter.rect_filled(rect, 0.0, BG_SELECTED);
    } else if let Some(bg) = tree_row_bg(false, hovered) {
        painter.rect_filled(button, 0.0, bg);
    }
    let fg = if hovered && !selected { TEXT } else { tree_label_fg(selected) };
    let name = painter.layout_no_wrap(row.name.clone(), tree_label_font(), fg);
    let name_w = name.size().x;
    let clip = painter.with_clip_rect(button);
    clip.galley(egui::pos2(button.left() + 2.0, button.center().y - name.size().y / 2.0), name, fg);
    let mut x = button.left() + 2.0 + name_w;
    if marks.removed {
        let g = clip.text(egui::pos2(x + 4.0, button.center().y), Align2::LEFT_CENTER, "\u{2715}", egui::FontId::proportional(11.0), ERROR);
        x = g.right();
    }
    if marks.no_faces {
        clip.text(egui::pos2(x + 6.0, button.center().y), Align2::LEFT_CENTER, "no faces", folder_count_font(), TEXT_MUTED);
    }
    if let Some(r) = &caret_resp {
        paint_caret(painter, caret_rect.center(), row.open, tree_caret_fg(r.hovered()), 3.0);
    }
    let caret_clicked = caret_resp.is_some_and(|r| r.clicked());
    let resp = resp.on_hover_text(&row.title);
    (resp.clicked() && !caret_clicked, caret_clicked)
}

/// A radio row, 12 px. True when it was clicked.
fn radio(ui: &mut egui::Ui, text: &str, on: bool, enabled: bool) -> bool {
    let colour = if enabled { TEXT } else { TEXT_MUTED };
    ui.add_enabled(enabled, egui::RadioButton::new(on, RichText::new(text).size(12.0).color(colour))).clicked()
}

/// A checkbox row, 12 px.
fn checkbox(ui: &mut egui::Ui, text: &str, on: bool, enabled: bool) -> egui::Response {
    let colour = if enabled { TEXT } else { TEXT_MUTED };
    let mut value = on;
    ui.add_enabled(enabled, egui::Checkbox::new(&mut value, RichText::new(text).size(12.0).color(colour)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(path: &str, is_root: bool, root_id: i64) -> Sel {
        Sel { path: path.to_owned(), is_root, root_id }
    }

    #[test]
    fn a_root_is_removed_by_id_and_a_subfolder_by_ignore() {
        let mut r = Rules::default();
        r.removed_roots.insert(2);
        r.ignore_overlay.insert("/a/b".into(), true);
        assert_eq!(r.state(&sel("/a", true, 2)), State::Removed);
        assert_eq!(r.state(&sel("/a", true, 1)), State::Watched);
        assert_eq!(r.state(&sel("/a/b", false, 1)), State::Removed);
        assert_eq!(r.state(&sel("/a/c", false, 1)), State::Watched);
    }

    #[test]
    fn staged_values_win_over_loaded_ones() {
        let mut r = Rules::default();
        r.loaded_ignored.insert("/a/x".into());
        assert!(r.ignored("/a/x"));
        r.ignore_overlay.insert("/a/x".into(), false);
        assert!(!r.ignored("/a/x"));
        r.loaded_no_faces.insert("/a".into());
        r.faces_overlay.insert("/a".into(), false);
        assert!(!r.no_faces("/a"));
    }

    #[test]
    fn faces_off_above_blocks_the_folders_below_only() {
        let mut r = Rules::default();
        r.loaded_no_faces.insert("/a/b".into());
        assert!(r.faces_off_above("/a/b/c"));
        assert!(r.faces_off("/a/b/c"));
        // The folder itself is off but not "off above"; a sibling with a common prefix is untouched.
        assert!(!r.faces_off_above("/a/b"));
        assert!(r.faces_off("/a/b"));
        assert!(!r.faces_off("/a/bc"));
        // Turning the parent back on frees the child.
        r.faces_overlay.insert("/a/b".into(), false);
        assert!(!r.faces_off("/a/b/c"));
    }

    #[test]
    fn the_plan_holds_only_what_changed() {
        let mut r = Rules::default();
        r.loaded_ignored.insert("/a/x".into());
        r.loaded_no_faces.insert("/a/n".into());
        r.removed_roots.extend([5, 3]);
        r.ignore_overlay.insert("/a/x".into(), true); // same as loaded: nothing to send
        r.ignore_overlay.insert("/a/y".into(), true);
        r.ignore_overlay.insert("/a/z".into(), false); // already not ignored
        r.faces_overlay.insert("/a/n".into(), false); // turn faces back on
        r.faces_overlay.insert("/a/m".into(), true); // turn faces off
        r.faces_overlay.insert("/a/k".into(), false);
        assert_eq!(
            r.plan(),
            Plan {
                remove_roots: vec![3, 5],
                ignore: vec![("/a/y".into(), true)],
                faces: vec![("/a/m".into(), false), ("/a/n".into(), true)],
            }
        );
    }

    #[test]
    fn root_paths_lose_a_trailing_slash_and_give_a_name() {
        assert_eq!(norm_root("/p/Pictures/"), "/p/Pictures");
        assert_eq!(norm_root("/p/Pictures"), "/p/Pictures");
        assert_eq!(root_name("/p/Pictures/"), "Pictures");
        assert_eq!(root_name("/"), "/");
        assert_eq!(norm_root("C:/"), "C:/");
        assert_eq!(norm_root("C:\\"), "C:/");
        assert_eq!(root_name("C:/"), "C:");
        assert_eq!(root_name("C:/Pictures/"), "Pictures");
        assert_eq!(root_name("//server/share/"), "share");
        assert_eq!(norm_root("//server/share/"), "//server/share");
    }
}
