//! The Immich collection of the sidebar: the server's albums
//! by name with their asset counts. A server that cannot be reached shows one OFFLINE badge in
//! the header instead of a list, with the full error in its tooltip; a click retries.
//! With no server URL saved the section is absent.

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Sense, Stroke, Ui, Vec2};

use super::{sorted, Albums, Immich};
use crate::albums::sidebar::{paint_row, Icon, Look};
use crate::sidebar::collection_toggle_opt;
use crate::style::*;

/// Sidebar album row: 3 px above and below an 18 px line.
const ROW_H: f32 = 24.0;
/// A list takes at most this share of the pane before it scrolls.
const MAX_SHARE: f32 = 0.45;

pub struct ImmichSection {
    open: bool,
}

impl Default for ImmichSection {
    fn default() -> Self {
        ImmichSection { open: true }
    }
}

/// What the offline badge's tooltip says.
pub fn offline_tip(error: &str) -> String {
    format!("Cannot reach the Immich server. Click to retry.\n\n{error}")
}

impl ImmichSection {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// Draw the collection. Returns the album the user picked, as (id, name).
    pub fn show(&mut self, ui: &mut Ui, immich: &mut Immich, active: Option<&str>) -> Option<(String, String)> {
        if !immich.configured() {
            return None;
        }
        let failed = match &immich.albums {
            Albums::Failed(e) => Some(e.clone()),
            _ => None,
        };
        let count = match &immich.albums {
            Albums::Ready(list) => Some(list.len()),
            _ => None,
        };
        let mut retry = false;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if collection_toggle_opt(ui, "Immich", count, self.open) {
                self.open = !self.open;
            }
            if let Some(error) = &failed {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    retry = offline_badge(ui, &offline_tip(error)).clicked();
                });
            }
        });
        ui.add_space(2.0);
        let mut picked = None;
        if self.open && failed.is_none() {
            picked = self.list(ui, immich, active);
        }
        ui.add_space(4.0);
        let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);
        if retry {
            immich.refresh();
        }
        picked
    }

    fn list(&self, ui: &mut Ui, immich: &Immich, active: Option<&str>) -> Option<(String, String)> {
        let albums = sorted(immich.list());
        let note = match &immich.albums {
            Albums::Loading => Some("Loading\u{2026}"),
            _ if albums.is_empty() => Some("No remote albums."),
            _ => None,
        };
        let rows = if note.is_some() { 1 } else { albums.len() };
        let height = (rows as f32 * ROW_H + 4.0).min(ui.available_height() * MAX_SHARE).max(ROW_H);
        let mut picked = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().id_salt("immich-list").max_height(height).auto_shrink([false, true]).show_rows(ui, ROW_H, rows, |ui, range| {
            for i in range {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                if let Some(text) = note {
                    ui.painter().text(rect.left_center() + Vec2::new(12.0, 0.0), Align2::LEFT_CENTER, text, FontId::proportional(12.0), TEXT_MUTED);
                    continue;
                }
                let a = albums[i];
                let selected = active == Some(a.id.as_str());
                let count = (a.asset_count > 0).then_some(a.asset_count as i64);
                paint_row(ui, rect, Look { hovered: resp.hovered(), selected }, Icon::Cloud, &a.album_name, count);
                if resp.on_hover_text(&a.album_name).clicked() {
                    picked = Some((a.id.clone(), a.album_name.clone()));
                }
            }
        });
        picked
    }
}

/// Offline badge: a small red OFFLINE button.
fn offline_badge(ui: &mut Ui, tip: &str) -> egui::Response {
    let galley = ui.painter().layout_no_wrap("OFFLINE".to_owned(), FontId::proportional(9.0), ERROR);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(10.0, 4.0), Sense::click());
    let (fill, line) = if resp.hovered() { (89, 153) } else { (51, 102) };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(3),
        Color32::from_rgba_unmultiplied(244, 71, 71, fill),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(244, 71, 71, line)),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, ERROR);
    resp.on_hover_text(tip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offline_tip_names_the_error_under_the_prompt() {
        assert_eq!(offline_tip("connecting to x: refused"), "Cannot reach the Immich server. Click to retry.\n\nconnecting to x: refused");
    }
}
