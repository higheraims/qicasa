//! The cards of the People page's lists: an unnamed cluster, a suggestion, a manual face.
//! Each is a bordered box on the header background, a header row and a strip
//! of preview tiles, in a fixed-height row so the list can window.

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, Align2, CornerRadius, FontFamily, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2};
use qicasa_core::api::faces::{ClusterPreviewRow, SuggestionRow};
use qicasa_core::faces::db::FaceRow;

use super::grid::tile_events;
use super::widgets::*;
use super::{Cx, Ev, ManualItem};
use crate::style::*;
use crate::thumbs::face_key;

/// Cluster row: 20 px either side, 10 below.
pub fn card_rect(row: Rect) -> Rect {
    Rect::from_min_max(egui::pos2(row.left() + 20.0, row.top()), egui::pos2(row.right() - 20.0, row.bottom() - 10.0))
}

/// The card outline; a row whose page is still in flight is the same outline, faded.
fn paint_card(ui: &Ui, rect: Rect, fade: bool, hovered: bool) {
    let a = if fade { 0.4 } else { 1.0 };
    let fill = if hovered { BG_HOVER } else { BG_HEADER };
    ui.painter().rect(rect, CornerRadius::same(6), fill.gamma_multiply(a), Stroke::new(1.0, BORDER.gamma_multiply(a)), StrokeKind::Inside);
}

pub fn loading_card(ui: &Ui, row: Rect) {
    paint_card(ui, card_rect(row), true, false);
}

/// x of each item laid out like `justify-content: space-between` across `inner`.
fn space_between(inner: Rect, widths: &[f32]) -> Vec<f32> {
    let used: f32 = widths.iter().sum();
    let gap = if widths.len() > 1 { ((inner.width() - used) / (widths.len() as f32 - 1.0)).max(8.0) } else { 0.0 };
    let mut x = inner.left();
    widths
        .iter()
        .map(|w| {
            let at = x;
            x += w + gap;
            at
        })
        .collect()
}

fn text_width(ui: &Ui, text: &str, font: FontId) -> f32 {
    ui.painter().layout_no_wrap(text.to_owned(), font, TEXT).size().x
}

/// The "Name this person" field and its Name button, at `pos`. The text is the card's own,
/// kept in `names` under `key`. Returns the name when it was submitted.
fn name_form(ui: &mut Ui, id: Id, pos: Pos2, text: &mut String, cx: &Cx) -> Option<String> {
    let rect = Rect::from_min_size(pos, Vec2::new(160.0, BTN_H));
    let opts = NameOpts { hint: "Name this person", font: 12.0, border: BORDER, focus_on_open: false, blur_cancels: false };
    let mut out = None;
    match name_input(ui, id, rect, text, cx.people, &opts) {
        NameEvent::Submit(name) if !name.is_empty() => out = Some(name),
        _ => {}
    }
    let enabled = !text.trim().is_empty();
    if button_at(ui, id.with("btn"), Pos2::new(rect.right() + 6.0, rect.top()), "Name", Btn::Plain, false, enabled).clicked() {
        out = Some(text.trim().to_owned());
    }
    if out.is_some() {
        text.clear();
    }
    out
}

pub fn form_width(ui: &Ui) -> f32 {
    160.0 + 6.0 + button_width(ui, "Name", Btn::Plain)
}

/// The preview strip: one line of tiles, scrolled sideways, and the
/// "+N" tile standing for the faces there is no room for.
pub fn strip(ui: &mut Ui, rect: Rect, cluster: i64, faces: &[FaceRow], total: i64, cx: &mut Cx) {
    let ids: Vec<i64> = faces.iter().map(|f| f.id).collect();
    let hidden = total - faces.len() as i64;
    let n = faces.len() + usize::from(hidden > 0);
    let content_w = (n as f32 * CELL - 10.0).max(0.0);
    ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
        egui::ScrollArea::horizontal().id_salt(("strip", cluster)).auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let (content, _) = ui.allocate_exact_size(Vec2::new(content_w, TILE), Sense::hover());
            for (i, face) in faces.iter().enumerate() {
                let r = Rect::from_min_size(egui::pos2(content.left() + i as f32 * CELL, content.top()), Vec2::splat(TILE));
                if !ui.is_rect_visible(r) {
                    continue;
                }
                let out = face_tile(ui, r, face, Controls { keep: false, move_to: true, remove: true }, cx.tex, cx.frame, &mut cx.visible);
                tile_events(face, out, &ids, Some(cluster), false, cx);
            }
            if hidden > 0 {
                let r = Rect::from_min_size(egui::pos2(content.left() + faces.len() as f32 * CELL, content.top()), Vec2::splat(TILE));
                let resp = ui.interact(r, ui.scope_id().with(("more", cluster)), Sense::click());
                let fill = if resp.hovered() { BG_HOVER } else { BG_HEADER };
                ui.painter().rect(r, CornerRadius::same(3), fill, Stroke::new(1.0, BORDER), StrokeKind::Inside);
                let colour = if resp.hovered() { TEXT } else { TEXT_DIM };
                ui.painter().text(r.center(), Align2::CENTER_CENTER, format!("+{}", thousands(hidden)), FontId::proportional(13.0), colour);
                if resp.on_hover_text("Show every face in this cluster").clicked() {
                    cx.events.push(Ev::Focus(cluster));
                }
            }
        });
    });
}

/// "Show all N" when the strip is a preview, "Open" when it holds every face.
fn expand_label(c: &ClusterPreviewRow) -> String {
    if c.face_count > c.faces.len() as i64 {
        format!("Show all {}", thousands(c.face_count))
    } else {
        "Open".to_owned()
    }
}

/// One unnamed cluster: count, name form, Show all, Ignore all, and its strip.
pub fn cluster_card(ui: &mut Ui, row: Rect, c: &ClusterPreviewRow, names: &mut HashMap<i64, String>, cx: &mut Cx) {
    let card = card_rect(row);
    paint_card(ui, card, false, false);
    let inner = card.shrink2(Vec2::new(15.0, 13.0));
    let cy = inner.top() + BTN_H / 2.0;
    let count = plural(c.face_count, "face");
    let expand = expand_label(c);
    let widths = [text_width(ui, &count, FontId::proportional(12.0)), form_width(ui), button_width(ui, &expand, Btn::Link), button_width(ui, "Ignore all", Btn::Warning)];
    let xs = space_between(inner, &widths);
    ui.painter().text(egui::pos2(xs[0], cy), Align2::LEFT_CENTER, count, FontId::proportional(12.0), TEXT_MUTED);
    let text = names.entry(c.id).or_default();
    if let Some(name) = name_form(ui, ui.scope_id().with(("name", c.id)), egui::pos2(xs[1], inner.top()), text, cx) {
        cx.events.push(Ev::Name { cluster: c.id, name, close_focus: false });
    }
    let id = ui.scope_id().with(("card", c.id));
    if button_at(ui, id.with("expand"), egui::pos2(xs[2], inner.top()), &expand, Btn::Link, false, true).on_hover_text("Check every face in this cluster before you name it").clicked() {
        cx.events.push(Ev::Focus(c.id));
    }
    if button_at(ui, id.with("ignore"), egui::pos2(xs[3], inner.top()), "Ignore all", Btn::Warning, false, true).on_hover_text("Ignore every face in this cluster").clicked() {
        cx.events.push(Ev::IgnoreCluster(c.id));
    }
    let strip_rect = Rect::from_min_max(egui::pos2(inner.left(), inner.top() + BTN_H + 10.0), inner.right_bottom());
    strip(ui, strip_rect, c.id, &c.faces, c.face_count, cx);
}

/// "Is this Name?": avatar, text, Accept, Reject, Show all, and the cluster's strip.
pub fn suggestion_card(ui: &mut Ui, row: Rect, s: &SuggestionRow, busy: &HashSet<i64>, cx: &mut Cx) {
    let card = card_rect(row);
    paint_card(ui, card, false, false);
    let inner = card.shrink2(Vec2::new(15.0, 13.0));
    let c = &s.cluster;
    let name = s.person.name.clone().unwrap_or_default();
    // Header: the avatar and text on the left (40 px tall, taller than a button), the actions on the right.
    let head_h = 40.0;
    let cy = inner.top() + head_h / 2.0;
    paint_avatar(ui.painter(), cx.tex, s.person.cover_face_id, egui::pos2(inner.left() + 20.0, cy), 20.0, cx.frame, &mut cx.visible);
    let bold = FontId::new(13.0, FontFamily::Name(crate::style::WORDMARK.into()));
    let mut job = egui::text::LayoutJob::default();
    let fmt = |font: FontId| egui::text::TextFormat { font_id: font, color: TEXT, ..Default::default() };
    job.append("Is this ", 0.0, fmt(FontId::proportional(13.0)));
    job.append(&name, 0.0, fmt(bold));
    job.append("?", 0.0, fmt(FontId::proportional(13.0)));
    let galley = ui.painter().layout_job(job);
    let tx = inner.left() + 50.0;
    ui.painter().galley(egui::pos2(tx, cy - 2.0 - galley.size().y), galley, TEXT);
    let meta = format!("{} \u{b7} {}% match", plural(c.face_count, "face"), (s.similarity * 100.0).round() as i64);
    ui.painter().text(egui::pos2(tx, cy + 2.0), Align2::LEFT_TOP, meta, FontId::proportional(12.0), TEXT_MUTED);

    let expand = expand_label(&ClusterPreviewRow { id: c.id, face_count: c.face_count, faces: c.faces.clone() });
    let (wa, wr, we) = (button_width(ui, "Accept", Btn::Accept), button_width(ui, "Reject", Btn::Reject), button_width(ui, &expand, Btn::Link));
    let mut x = inner.right() - (wa + wr + we + 16.0);
    let id = ui.scope_id().with(("sugg", c.id));
    let by = cy - BTN_H / 2.0;
    let working = busy.contains(&c.id);
    if button_at(ui, id.with("accept"), egui::pos2(x, by), "Accept", Btn::Accept, false, !working).on_hover_text(format!("Merge these faces into {name}")).clicked() {
        cx.events.push(Ev::Decide { accept: true, cluster: c.id, person: s.person.id });
    }
    x += wa + 8.0;
    if button_at(ui, id.with("reject"), egui::pos2(x, by), "Reject", Btn::Reject, false, !working).on_hover_text("Not this person").clicked() {
        cx.events.push(Ev::Decide { accept: false, cluster: c.id, person: s.person.id });
    }
    x += wr + 8.0;
    if button_at(ui, id.with("expand"), egui::pos2(x, by), &expand, Btn::Link, false, true).on_hover_text("Check every face in this cluster").clicked() {
        cx.events.push(Ev::Focus(c.id));
    }
    let strip_rect = Rect::from_min_max(egui::pos2(inner.left(), inner.top() + head_h + 10.0), inner.right_bottom());
    strip(ui, strip_rect, c.id, &c.faces, c.face_count, cx);
}

/// One manual face: its crop, who it is, which photo; click opens the photo.
pub fn manual_row(ui: &mut Ui, row: Rect, item: &ManualItem, siblings: &dyn Fn() -> Vec<i64>, cx: &mut Cx) {
    let card = card_rect(row);
    // A row whose photo has left the library still holds its slot but has nothing to open.
    let openable = item.face.file_id.is_some();
    let resp = ui.interact(card, ui.scope_id().with(("manual", item.face.id)), Sense::click());
    paint_card(ui, card, false, openable && resp.hovered());
    let key = face_key(item.face.id);
    let thumb = Rect::from_min_size(egui::pos2(card.left() + 15.0, card.center().y - 28.0), Vec2::splat(56.0));
    ui.painter().rect_filled(thumb, CornerRadius::same(6), BG_CELL);
    if !paint_cover(&ui.painter().with_clip_rect(thumb), cx.tex, key, thumb, cx.frame) && !cx.tex.failed(key) {
        cx.visible.push(cx.tex.face_job(item.face.id));
    }
    let tx = thumb.right() + 12.0;
    let name = item.face.person_name.clone().unwrap_or_else(|| "Unnamed".to_owned());
    let bold = FontId::new(13.0, FontFamily::Name(crate::style::WORDMARK.into()));
    ui.painter().text(egui::pos2(tx, card.center().y - 2.0), Align2::LEFT_BOTTOM, name, bold, TEXT);
    let meta = if item.face.file_id.is_none() { "photo no longer in the library".to_owned() } else { item.file_name.clone().unwrap_or_default() };
    let clip = ui.painter().with_clip_rect(Rect::from_min_max(egui::pos2(tx, card.top()), egui::pos2(card.right() - 14.0, card.bottom())));
    clip.text(egui::pos2(tx, card.center().y + 2.0), Align2::LEFT_TOP, meta, FontId::proportional(12.0), TEXT_MUTED);
    if openable {
        ui.ctx().set_cursor_icon(if resp.hovered() { egui::CursorIcon::PointingHand } else { egui::CursorIcon::Default });
        if resp.clicked() {
            cx.events.push(Ev::Open { face: item.face.clone(), siblings: siblings(), cluster: None });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_between_puts_first_left_and_last_right() {
        let inner = Rect::from_min_size(egui::pos2(10.0, 0.0), Vec2::new(400.0, 30.0));
        let xs = space_between(inner, &[50.0, 100.0, 50.0]);
        assert_eq!(xs[0], 10.0);
        // The last item ends at the right edge: 10 + 400 = 410.
        assert!((xs[2] + 50.0 - 410.0).abs() < 0.01);
        // Equal gaps between neighbours.
        let (g1, g2) = (xs[1] - (xs[0] + 50.0), xs[2] - (xs[1] + 100.0));
        assert!((g1 - g2).abs() < 0.01);
    }

    #[test]
    fn space_between_keeps_a_gap_when_the_row_is_too_narrow() {
        let inner = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(100.0, 30.0));
        let xs = space_between(inner, &[60.0, 60.0]);
        assert_eq!(xs[1] - (xs[0] + 60.0), 8.0);
    }
}
