//! The People collection of the sidebar: the
//! named people with their face counts, then Suggestions, Manual faces and Unnamed People
//! when they have anything in them. Click selects; right-click renames or deletes; dragging
//! one person onto another merges them, after a confirmation.

use eframe::egui::{self, Align2, CornerRadius, FontId, Id, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};
use qicasa_core::faces::db::PersonRow;

use super::widgets::*;
use super::{ops, Selection};
use crate::library::Library;
use crate::sidebar::collection_toggle;
use crate::uistate::PeopleSort;
use crate::style::*;

/// Sidebar album row: 3 px above and below an 18 px line.
const ROW_H: f32 = 24.0;
/// The list takes at most this share of the pane before it scrolls.
const MAX_SHARE: f32 = 0.45;

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    First,
    Last,
}

enum Confirm {
    Delete(i64),
    Merge { source: i64, target: i64 },
}

#[derive(Clone, Copy)]
enum Row {
    Person(usize),
    Suggestions,
    Manual,
    Unnamed,
}

pub struct PeopleSection {
    open: bool,
    sort: Sort,
    renaming: Option<(i64, String)>,
    confirm: Option<Confirm>,
}

impl Default for PeopleSection {
    fn default() -> Self {
        PeopleSection { open: true, sort: Sort::First, renaming: None, confirm: None }
    }
}

/// Everything after the last space is the surname, what comes before it breaks ties; a
/// one-word name sorts on the word itself (`lastNameKey`).
fn last_name_key(name: &str) -> (String, String) {
    let t = name.trim();
    match t.rfind(' ') {
        Some(at) => (t[at + 1..].to_lowercase(), t[..at].to_lowercase()),
        None => (t.to_lowercase(), String::new()),
    }
}

fn sorted(people: &[PersonRow], sort: Sort) -> Vec<&PersonRow> {
    let mut named: Vec<&PersonRow> = people.iter().filter(|p| p.name.is_some()).collect();
    named.sort_by(|a, b| {
        let (an, bn) = (a.name.as_deref().unwrap_or(""), b.name.as_deref().unwrap_or(""));
        match sort {
            Sort::First => an.to_lowercase().cmp(&bn.to_lowercase()),
            Sort::Last => last_name_key(an).cmp(&last_name_key(bn)),
        }
    });
    named
}

/// `suggestionBadgeTitle`: what is waiting on a person's page.
fn badge_title(p: &PersonRow) -> String {
    let mut parts = Vec::new();
    if p.suggested_count > 0 {
        parts.push(plural(p.suggested_count, "suggested face"));
    }
    if p.queued_count > 0 {
        parts.push(plural(p.queued_count, "suggested group"));
    }
    parts.join(", ")
}

impl PeopleSection {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    pub fn sort_pref(&self) -> PeopleSort {
        if self.sort == Sort::Last { PeopleSort::Last } else { PeopleSort::First }
    }

    pub fn set_sort_pref(&mut self, sort: PeopleSort) {
        self.sort = if sort == PeopleSort::Last { Sort::Last } else { Sort::First };
    }

    /// Draw the collection. Returns a page the user picked.
    pub fn show(&mut self, ui: &mut Ui, lib: &mut Library, active: Option<Selection>) -> Option<Selection> {
        let named = sorted(&lib.people, self.sort);
        let (unnamed, suggestions, manual) = (lib.unnamed.face_total, lib.suggestion_total, lib.manual.total);
        if named.is_empty() && unnamed == 0 && suggestions == 0 && manual == 0 {
            return None;
        }
        let mut rows: Vec<Row> = (0..named.len()).map(Row::Person).collect();
        if suggestions > 0 {
            rows.push(Row::Suggestions);
        }
        if manual > 0 {
            rows.push(Row::Manual);
        }
        if unnamed > 0 {
            rows.push(Row::Unnamed);
        }
        let mut picked = None;
        ui.add_space(4.0);
        // The header counts rows, not faces, as Picasa's "People (1)" does.
        if collection_toggle(ui, "People", rows.len(), self.open) {
            self.open = !self.open;
        }
        ui.add_space(2.0);
        if !self.open {
            return None;
        }
        if named.len() > 1 {
            let mut sort = self.sort;
            egui::ComboBox::from_id_salt("people-sort")
                .width(ui.available_width() - 4.0)
                .selected_text(egui::RichText::new(if sort == Sort::First { "First name" } else { "Last name" }).size(11.0).color(TEXT_DIM))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut sort, Sort::First, "First name");
                    ui.selectable_value(&mut sort, Sort::Last, "Last name");
                });
            self.sort = sort;
            ui.add_space(2.0);
        }

        let mut rename_to = None;
        let mut merge_ask = None;
        let mut start_rename = None;
        let mut ask_delete = None;
        let height = (rows.len() as f32 * ROW_H + 4.0).min(ui.available_height() * MAX_SHARE).max(ROW_H);
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().id_salt("people-list").max_height(height).auto_shrink([false, true]).show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for i in range {
                match rows[i] {
                    Row::Person(n) => {
                        let p = named[n];
                        let name = p.name.clone().unwrap_or_default();
                        if let Some((id, text)) = self.renaming.as_mut().filter(|(id, _)| *id == p.id) {
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::hover());
                            let opts = NameOpts { hint: "", font: 12.0, border: ACCENT, focus_on_open: true, blur_cancels: true };
                            let id = *id;
                            match name_input(ui, Id::unique(("people-rename", id)), rect.shrink2(Vec2::new(8.0, 1.0)), text, &lib.people, &opts) {
                                NameEvent::Submit(new) => {
                                    if !new.is_empty() && new != name {
                                        rename_to = Some((id, new));
                                    }
                                    self.renaming = None;
                                }
                                NameEvent::Cancel => self.renaming = None,
                                NameEvent::Idle => {}
                            }
                            continue;
                        }
                        let selected = active == Some(Selection::Person(p.id));
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click_and_drag());
                        if resp.drag_started() {
                            resp.dnd_set_drag_payload(p.id);
                        }
                        let target = resp.dnd_hover_payload::<i64>().is_some_and(|src| *src != p.id);
                        paint_row(ui, rect, Look { hovered: resp.hovered(), selected, drop_target: target }, &name, (p.face_count > 0).then_some(p.face_count), (p.suggested_count > 0 || p.queued_count > 0).then_some(false));
                        if let Some(src) = resp.dnd_release_payload::<i64>() {
                            if *src != p.id {
                                merge_ask = Some((*src, p.id));
                            }
                        }
                        if resp.clicked() {
                            picked = Some(Selection::Person(p.id));
                        }
                        let tip = if p.suggested_count > 0 || p.queued_count > 0 { format!("{name}\n{}", badge_title(p)) } else { name.clone() };
                        resp.clone().on_hover_text(tip);
                        resp.context_menu(|ui| {
                            if crate::menu_ui::plain(ui, "Rename\u{2026}") {
                                start_rename = Some((p.id, name.clone()));
                                ui.close();
                            }
                            if crate::menu_ui::plain(ui, "Delete person\u{2026}") {
                                ask_delete = Some(p.id);
                                ui.close();
                            }
                        });
                    }
                    Row::Suggestions => {
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                        paint_row(ui, rect, Look { hovered: resp.hovered(), selected: active == Some(Selection::Suggestions), drop_target: false }, "Suggestions", Some(suggestions), Some(true));
                        if resp.on_hover_text("Suggestions").clicked() {
                            picked = Some(Selection::Suggestions);
                        }
                    }
                    Row::Manual => {
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                        paint_row(ui, rect, Look { hovered: resp.hovered(), selected: active == Some(Selection::Manual), drop_target: false }, "Manual faces", Some(manual), None);
                        if resp.on_hover_text("Manual faces").clicked() {
                            picked = Some(Selection::Manual);
                        }
                    }
                    Row::Unnamed => {
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                        paint_row(ui, rect, Look { hovered: resp.hovered(), selected: active == Some(Selection::Unnamed), drop_target: false }, "Unnamed People", Some(unnamed), None);
                        if resp.on_hover_text("Unnamed People").clicked() {
                            picked = Some(Selection::Unnamed);
                        }
                    }
                }
            }
        });
        ui.add_space(4.0);
        let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);

        if let Some(r) = start_rename {
            self.renaming = Some(r);
        }
        if let Some(id) = ask_delete {
            self.confirm = Some(Confirm::Delete(id));
        }
        if let Some((source, target)) = merge_ask {
            self.confirm = Some(Confirm::Merge { source, target });
        }
        if let Some((id, name)) = rename_to {
            ops::rename(lib, id, name);
        }
        if let Some(sel) = self.confirm_dialog(ui.ctx(), lib, active) {
            picked = Some(sel);
        }
        picked
    }

    /// The confirmation dialogs.
    fn confirm_dialog(&mut self, ctx: &egui::Context, lib: &Library, active: Option<Selection>) -> Option<Selection> {
        let person = |id: i64| lib.people.iter().find(|p| p.id == id);
        let (title, message) = match self.confirm.as_ref()? {
            Confirm::Delete(id) => {
                let Some(p) = person(*id) else {
                    self.confirm = None;
                    return None;
                };
                ("Delete person", format!("Delete {}? Their {} go back to Unnamed people.", p.name.as_deref().unwrap_or(""), plural(p.face_count, "face")))
            }
            Confirm::Merge { source, target } => {
                let (Some(s), Some(t)) = (person(*source), person(*target)) else {
                    self.confirm = None;
                    return None;
                };
                (
                    "Merge people",
                    format!("Merge {} ({}) into {} ({})?", s.name.as_deref().unwrap_or(""), plural(s.face_count, "face"), t.name.as_deref().unwrap_or(""), plural(t.face_count, "face")),
                )
            }
        };
        let spec = crate::modal::Spec { title, width: 340.0, buttons: &crate::modal::OK_CANCEL, enter: Some(0) };
        let answer = match crate::modal::show(ctx, Id::unique("people-confirm"), &spec, |ui| {
            ui.label(message);
        }) {
            crate::modal::Outcome::Button(0) => Some(true),
            crate::modal::Outcome::Open => None,
            _ => Some(false),
        };
        let confirm = match answer {
            Some(true) => self.confirm.take(),
            Some(false) => {
                self.confirm = None;
                None
            }
            None => None,
        };
        match confirm? {
            Confirm::Delete(id) => {
                ops::delete_person(lib, id);
                // The page showing the person has nothing left to show.
                (active == Some(Selection::Person(id))).then_some(Selection::Unnamed)
            }
            Confirm::Merge { source, target } => {
                ops::merge_people(lib, source, target);
                (active == Some(Selection::Person(source))).then_some(Selection::Person(target))
            }
        }
    }
}

/// One sidebar album row: icon, name, count flush right, and the orange "?". `badge` is
/// `Some(true)` for the Suggestions row, where the "?" comes before the count.
/// How a row looks right now.
struct Look {
    hovered: bool,
    selected: bool,
    drop_target: bool,
}

fn paint_row(ui: &Ui, rect: Rect, look: Look, name: &str, count: Option<i64>, badge: Option<bool>) {
    let Look { hovered, selected, drop_target } = look;
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::ZERO, BG_SELECTED);
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::ZERO, BG_HOVER);
    }
    if drop_target {
        painter.rect_stroke(rect, CornerRadius::ZERO, Stroke::new(2.0, ACCENT), StrokeKind::Inside);
    }
    let fg = if selected { TEXT_ON_ACCENT } else if hovered { TEXT } else { TEXT_DIM };
    paint_person_icon(painter, egui::pos2(rect.left() + 8.0 + 6.0, rect.center().y), fg);
    let mut right = rect.right() - 10.0;
    let count_g = count.map(|c| painter.layout_no_wrap(format!("({})", thousands(c)), crate::style::folder_count_font(), TEXT_MUTED));
    // Right to left: the "?" first for a person (count, then badge on its right), the count
    // first for the Suggestions row (badge on its left of the count).
    let paint_count = |right: &mut f32| {
        if let Some(g) = &count_g {
            let w = g.size().x;
            painter.galley(egui::pos2(*right - w, rect.center().y - g.size().y / 2.0), g.clone(), TEXT_MUTED);
            *right -= w + 6.0;
        }
    };
    let paint_badge_at = |right: &mut f32| {
        paint_badge(painter, egui::pos2(*right - 7.0, rect.center().y));
        *right -= 14.0 + 6.0;
    };
    match badge {
        Some(false) => {
            paint_badge_at(&mut right);
            paint_count(&mut right);
        }
        Some(true) => {
            paint_count(&mut right);
            paint_badge_at(&mut right);
        }
        None => paint_count(&mut right),
    }
    let clip = painter.with_clip_rect(Rect::from_min_max(egui::pos2(rect.left() + 26.0, rect.top()), egui::pos2(right.max(rect.left() + 26.0), rect.bottom())));
    clip.text(egui::pos2(rect.left() + 26.0, rect.center().y), Align2::LEFT_CENTER, name, FontId::proportional(12.0), fg);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(id: i64, name: &str) -> PersonRow {
        PersonRow { id, name: Some(name.to_owned()), face_count: 1, suggested_count: 0, queued_count: 0, cover_face_id: 0 }
    }

    fn names(people: &[PersonRow], sort: Sort) -> Vec<String> {
        sorted(people, sort).into_iter().filter_map(|p| p.name.clone()).collect()
    }

    #[test]
    fn first_name_sort_ignores_case() {
        let people = [person(1, "beth Young"), person(2, "Anna Zed"), person(3, "carl Adams")];
        assert_eq!(names(&people, Sort::First), ["Anna Zed", "beth Young", "carl Adams"]);
    }

    #[test]
    fn last_name_sort_uses_what_follows_the_last_space() {
        let people = [person(1, "Anna Zed"), person(2, "Carl Adams"), person(3, "Beth Adams"), person(4, "Cher")];
        // "Cher" sorts on the word itself, between Adams and Zed.
        assert_eq!(names(&people, Sort::Last), ["Beth Adams", "Carl Adams", "Cher", "Anna Zed"]);
    }

    #[test]
    fn unnamed_people_are_not_listed() {
        let mut p = person(1, "x");
        p.name = None;
        assert!(sorted(&[p], Sort::First).is_empty());
    }

    #[test]
    fn badge_title_counts_guesses_and_groups() {
        let mut p = person(1, "a");
        p.suggested_count = 1;
        p.queued_count = 3;
        assert_eq!(badge_title(&p), "1 suggested face, 3 suggested groups");
    }
}
