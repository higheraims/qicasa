//! The Places collection of the sidebar: the nearest-city groups with their photo
//! counts. It shows only once some photo has coordinates. A row opens that city's
//! photos as a flat page; the map is the pane beside any page, opened from View >
//! Places (and the status bar's Places button).

use eframe::egui::{self, Align2, CornerRadius, FontId, Rect, Sense, Ui, Vec2};
use qicasa_core::db::PlaceCount;

use super::map::paint_pin;
use crate::albums::Source;
use crate::sidebar::collection_toggle;
use crate::style::*;

/// Sidebar album row: 3 px above and below an 18 px line.
const ROW_H: f32 = 24.0;
const MAX_SHARE: f32 = 0.45;

pub struct PlacesSection {
    open: bool,
}

impl Default for PlacesSection {
    fn default() -> Self {
        PlacesSection { open: true }
    }
}

impl PlacesSection {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// Draw the collection. Returns what the user picked.
    pub fn show(&mut self, ui: &mut Ui, places: &[PlaceCount], active: Option<&Source>) -> Option<Source> {
        if places.is_empty() {
            return None;
        }
        let mut picked = None;
        ui.add_space(4.0);
        if collection_toggle(ui, "Places", places.len(), self.open) {
            self.open = !self.open;
        }
        ui.add_space(2.0);
        if !self.open {
            return None;
        }
        let rows = places.len();
        let height = (rows as f32 * ROW_H + 4.0).min(ui.available_height() * MAX_SHARE).max(ROW_H);
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().id_salt("places-list").max_height(height).auto_shrink([false, true]).show_rows(ui, ROW_H, rows, |ui, range| {
            for i in range {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                let (name, count) = (places[i].place.as_str(), places[i].count);
                let current = matches!(active, Some(Source::Place(p)) if p == name);
                paint_row(ui, rect, current, resp.hovered(), name, count);
                if resp.on_hover_text(name).clicked() {
                    picked = Some(Source::Place(name.to_owned()));
                }
            }
        });
        ui.add_space(4.0);
        let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);
        picked
    }
}

fn paint_row(ui: &Ui, rect: Rect, selected: bool, hovered: bool, name: &str, count: i64) {
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::ZERO, BG_SELECTED);
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::ZERO, BG_HOVER);
    }
    let fg = if selected { TEXT_ON_ACCENT } else if hovered { TEXT } else { TEXT_DIM };
    paint_pin(painter, egui::pos2(rect.left() + 8.0 + 6.0, rect.center().y + 6.0), false, 0.4);
    let count_g = painter.layout_no_wrap(format!("({})", crate::people::widgets::thousands(count)), folder_count_font(), TEXT_MUTED);
    let w = count_g.size().x;
    let right = rect.right() - 10.0;
    painter.galley(egui::pos2(right - w, rect.center().y - count_g.size().y / 2.0), count_g, TEXT_MUTED);
    let clip = painter.with_clip_rect(Rect::from_min_max(egui::pos2(rect.left() + 26.0, rect.top()), egui::pos2((right - w - 6.0).max(rect.left() + 26.0), rect.bottom())));
    clip.text(egui::pos2(rect.left() + 26.0, rect.center().y), Align2::LEFT_CENTER, name, FontId::proportional(12.0), fg);
}
