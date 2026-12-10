//! Drawing the page's modes: a person, the unnamed clusters, the suggestion queue,
//! the manual faces, and one cluster on its own.

use std::collections::HashSet;

use eframe::egui::{self, Align2, CornerRadius, FontId, Sense, Ui, Vec2};
use qicasa_core::api::faces::SuggestionRow;
use qicasa_core::faces::db::FaceRow;

use super::cards::{cluster_card, form_width, loading_card, manual_row, suggestion_card};
use super::grid::{face_grid, row_list};
use super::pager::Pager;
use super::widgets::*;
use super::{count_label, empty_message, header, static_title, title_font, Cx, Ev, PeoplePage, Selection, Totals, CARD_ROW, MANUAL_ROW};
use crate::style::*;
use crate::thumbs::face_key;

const NO_SUGGESTIONS: &str = "No suggestions. Name more people, or lower the suggestion threshold in Settings.";

impl PeoplePage {
    pub(super) fn draw(&mut self, ui: &mut Ui, cx: &mut Cx, t: &Totals, notice: Option<&str>) {
        if let Some(msg) = notice {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::ZERO, BG_HEADER);
            ui.painter().text(rect.left_center() + Vec2::new(20.0, 0.0), Align2::LEFT_CENTER, msg, FontId::proportional(12.0), WARNING);
        }
        if let Some(cluster) = self.focus {
            self.draw_focus(ui, cx, cluster);
            return;
        }
        match self.sel {
            Selection::Person(id) => self.draw_person(ui, cx, id),
            Selection::Unnamed => self.draw_unnamed(ui, cx, t),
            Selection::Suggestions => {
                header(ui, |ui| {
                    static_title(ui, "Suggestions");
                    count_label(ui, &format!("{} to review", thousands(t.suggestions)));
                });
                let total = (t.suggestions - self.decided).max(0) as usize;
                queue_list(ui, cx, &mut self.queue_all, &self.busy, total, "queue-all", NO_SUGGESTIONS);
            }
            Selection::Manual => self.draw_manual(ui, cx, t),
        }
    }

    fn draw_person(&mut self, ui: &mut Ui, cx: &mut Cx, id: i64) {
        let Some(person) = cx.people.iter().find(|p| p.id == id).cloned() else {
            empty_message(ui, "This person is no longer in the library.");
            return;
        };
        let queue_shown = self.person.show_queue && person.queued_count > 0;
        let faces = self.person.faces.faces();
        let suggested = faces.map_or(0, |f| f.iter().filter(|f| !f.confirmed).count());
        // The filter switches itself off when nothing is left to confirm, or while a person loads.
        if faces.is_none() || suggested == 0 {
            self.person.only_new = false;
        }
        let filtering = self.person.only_new && suggested > 0;
        let loaded_count = faces.map(|f| f.len() as i64);
        let name = person.name.clone().unwrap_or_default();

        header(ui, |ui| {
            match &mut self.person.editing {
                Some(text) => {
                    let w = (ui.painter().layout_no_wrap(name.clone(), title_font(), TEXT).size().x + 60.0).max(240.0);
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::hover());
                    let opts = NameOpts { hint: "", font: 18.0, border: ACCENT, focus_on_open: true, blur_cancels: true };
                    let mut done = false;
                    match name_input(ui, ui.scope_id().with("title-edit"), rect, text, cx.people, &opts) {
                        NameEvent::Submit(new) => {
                            if !new.is_empty() && new != name {
                                cx.events.push(Ev::Rename(id, new));
                            }
                            done = true;
                        }
                        NameEvent::Cancel => done = true,
                        NameEvent::Idle => {}
                    }
                    if done {
                        self.person.editing = None;
                    }
                }
                None => {
                    let galley = ui.painter().layout_no_wrap(name.clone(), title_font(), TEXT);
                    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(12.0, 4.0), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, CornerRadius::same(3), BG_HOVER);
                    }
                    ui.painter().galley(rect.min + Vec2::new(6.0, 2.0), galley, TEXT);
                    if resp.on_hover_text("Click to rename").clicked() {
                        self.person.editing = Some(name.clone());
                    }
                }
            }
            if let Some(n) = loaded_count {
                count_label(ui, &plural(n, "face"));
            }
            if !queue_shown && suggested > 0 {
                if button(ui, &format!("Only new ({suggested})"), Btn::Orange, filtering, true).on_hover_text("Show only the faces that are not confirmed yet").clicked() {
                    self.person.only_new = !self.person.only_new;
                }
                if button(ui, &format!("Confirm all ({suggested})"), Btn::Accent, false, true).clicked() {
                    let ids = self.person.faces.faces().map(|f| f.iter().filter(|f| !f.confirmed).map(|f| f.id).collect()).unwrap_or_default();
                    cx.events.push(Ev::Confirm(ids));
                }
            }
            if person.queued_count > 0 {
                let label = format!("Suggestions ({})", thousands(person.queued_count));
                if button(ui, &label, Btn::Orange, queue_shown, true).on_hover_text(format!("Groups of unnamed faces that look like {name}")).clicked() {
                    self.person.show_queue = !self.person.show_queue;
                }
            }
        });

        if queue_shown {
            if self.person.queue.as_ref().is_none_or(|(p, _)| *p != id) {
                let pager = Pager::new(&self.ctx, super::suggestion_fetch(&self.state, Some(id)));
                self.person.queue = Some((id, pager));
            }
            let total = (person.queued_count - self.decided).max(0) as usize;
            if let Some((_, pager)) = self.person.queue.as_mut() {
                queue_list(ui, cx, pager, &self.busy, total, ("queue-person", id), "");
            }
            return;
        }
        let Some(faces) = self.person.faces.faces() else { return };
        if faces.is_empty() {
            empty_message(ui, "No faces yet.");
            return;
        }
        let shown: Vec<&FaceRow> = faces.iter().filter(|f| !filtering || !f.confirmed).collect();
        face_grid(ui, ("person", id), &shown, true, |f| Controls { keep: !f.confirmed, move_to: true, remove: !f.confirmed }, cx);
    }

    fn draw_unnamed(&mut self, ui: &mut Ui, cx: &mut Cx, t: &Totals) {
        header(ui, |ui| {
            static_title(ui, "Unnamed People");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if button(ui, &format!("Groups ({})", thousands(t.multi)), Btn::Tab, self.tab == 0, true).clicked() {
                    self.tab = 0;
                }
                if button(ui, &format!("Single faces ({})", thousands(t.single)), Btn::Tab, self.tab == 1, true).clicked() {
                    self.tab = 1;
                }
            });
        });
        let total = (if self.tab == 0 { t.multi } else { t.single }).max(0) as usize;
        if total == 0 {
            empty_message(ui, if self.tab == 0 { "No unnamed groups." } else { "No single unnamed faces." });
            return;
        }
        let pager = &mut self.unnamed[self.tab];
        let names = &mut self.names;
        let range = row_list(ui, ("unnamed", self.tab), total, CARD_ROW, |ui, i, row| match pager.at(i) {
            Some(c) => cluster_card(ui, row, c, names, cx),
            None => loading_card(ui, row),
        });
        pager.want(range.start, range.end + 3, total);
        let ahead = range.end..(range.end + 5).min(total);
        for i in ahead {
            if let Some(c) = pager.at(i) {
                prefetch(cx, c.faces.iter().map(|f| f.id));
            }
        }
    }

    fn draw_manual(&mut self, ui: &mut Ui, cx: &mut Cx, t: &Totals) {
        header(ui, |ui| {
            static_title(ui, "Manual faces");
            count_label(ui, &format!("{} in {} photos", thousands(t.manual), thousands(t.manual_files)));
        });
        ui.painter().text(
            egui::pos2(ui.max_rect().left() + 20.0, ui.cursor().top() + 2.0),
            Align2::LEFT_TOP,
            "Faces with no detection behind them: tags imported from sidecars that no detected face matched, and",
            FontId::proportional(12.0),
            TEXT_MUTED,
        );
        ui.painter().text(
            egui::pos2(ui.max_rect().left() + 20.0, ui.cursor().top() + 18.0),
            Align2::LEFT_TOP,
            "rectangles drawn by hand. Open a photo to see where the face sits.",
            FontId::proportional(12.0),
            TEXT_MUTED,
        );
        ui.add_space(46.0);
        let total = t.manual.max(0) as usize;
        if total == 0 {
            empty_message(ui, "No manual faces.");
            return;
        }
        let pager = &mut self.manual;
        let range = {
            let pager: &Pager<_> = pager;
            row_list(ui, "manual", total, MANUAL_ROW, |ui, i, row| match pager.at(i) {
                // The loaded rows whose photo resolves, in list order, are the viewer's list.
                Some(item) => manual_row(ui, row, item, &|| pager.loaded().filter(|m| m.face.file_id.is_some()).map(|m| m.face.id).collect(), cx),
                None => loading_card(ui, row),
            })
        };
        pager.want(range.start, range.end + 6, total);
        let ahead = range.end..(range.end + 20).min(total);
        for i in ahead {
            if let Some(m) = pager.at(i) {
                prefetch(cx, std::iter::once(m.face.id));
            }
        }
    }

    /// One cluster on its own over the list it came from, with every face in a grid.
    fn draw_focus(&mut self, ui: &mut Ui, cx: &mut Cx, cluster: i64) {
        let faces = self.focus_faces.faces();
        let loaded = faces.map(|f| f.len() as i64);
        header(ui, |ui| {
            if button(ui, "\u{2190} Back", Btn::Link, false, true).on_hover_text("Back to the unnamed list").clicked() {
                cx.events.push(Ev::Back);
            }
            if let Some(n) = loaded {
                count_label(ui, &plural(n, "face"));
            }
            let (rect, _) = ui.allocate_exact_size(Vec2::new(form_width(ui), BTN_H), Sense::hover());
            let text = self.names.entry(i64::MIN).or_default();
            if let Some(name) = focus_name_form(ui, rect.min, text, cx) {
                cx.events.push(Ev::Name { cluster, name, close_focus: true });
            }
            if faces.is_some_and(|f| !f.is_empty()) && button(ui, "Ignore all", Btn::Warning, false, true).on_hover_text("Ignore every face in this cluster").clicked() {
                let ids = faces.map(|f| f.iter().map(|f| f.id).collect()).unwrap_or_default();
                cx.events.push(Ev::IgnoreFocused(ids));
            }
        });
        let Some(faces) = faces else { return };
        if faces.is_empty() {
            empty_message(ui, "This cluster is empty.");
            return;
        }
        let all: Vec<&FaceRow> = faces.iter().collect();
        face_grid(ui, ("focus", cluster), &all, false, |_| Controls { keep: false, move_to: true, remove: true }, cx);
    }
}

fn focus_name_form(ui: &mut Ui, pos: egui::Pos2, text: &mut String, cx: &Cx) -> Option<String> {
    let rect = egui::Rect::from_min_size(pos, Vec2::new(160.0, BTN_H));
    let id = ui.scope_id().with("focus-name");
    let opts = NameOpts { hint: "Name this person", font: 12.0, border: BORDER, focus_on_open: false, blur_cancels: false };
    let mut out = None;
    if let NameEvent::Submit(name) = name_input(ui, id, rect, text, cx.people, &opts) {
        if !name.is_empty() {
            out = Some(name);
        }
    }
    let enabled = !text.trim().is_empty();
    if button_at(ui, id.with("btn"), egui::pos2(rect.right() + 6.0, rect.top()), "Name", Btn::Plain, false, enabled).clicked() {
        out = Some(text.trim().to_owned());
    }
    if out.is_some() {
        text.clear();
    }
    out
}

/// Queue the crops behind `ids` for decoding, below what is visible.
fn prefetch(cx: &mut Cx, ids: impl Iterator<Item = i64>) {
    for id in ids {
        let key = face_key(id);
        if !cx.tex.has(key) && !cx.tex.failed(key) {
            cx.prefetch.push(cx.tex.face_job(id));
        }
    }
}

/// The windowed list of suggestion cards, shared by the Suggestions section and a person's page.
fn queue_list(ui: &mut Ui, cx: &mut Cx, pager: &mut Pager<SuggestionRow>, busy: &HashSet<i64>, total: usize, salt: impl std::hash::Hash + std::fmt::Debug, empty: &str) {
    if total == 0 {
        empty_message(ui, empty);
        return;
    }
    let range = row_list(ui, salt, total, CARD_ROW, |ui, i, row| match pager.at(i) {
        Some(s) => suggestion_card(ui, row, s, busy, cx),
        None => loading_card(ui, row),
    });
    pager.want(range.start, range.end + 3, total);
    for i in range.end..(range.end + 5).min(total) {
        if let Some(s) = pager.at(i) {
            prefetch(cx, s.cluster.faces.iter().map(|f| f.id).chain(std::iter::once(s.person.cover_face_id)));
        }
    }
}
