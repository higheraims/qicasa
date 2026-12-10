//! The "move to another person" popover: the named
//! people, a filter box once there are more than a handful, and "New person".

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Key, Pos2, Sense, Stroke, StrokeKind, Vec2};
use qicasa_core::faces::db::PersonRow;

use crate::style::*;

/// The filter box appears above this many names (`MOVE_PICKER_FILTER_THRESHOLD`).
const FILTER_THRESHOLD: usize = 8;
const ITEM_H: f32 = 26.0;
const LIST_MAX_H: f32 = 260.0;

pub struct Picker {
    pub face: i64,
    pub at: Pos2,
    /// The face's current person is not offered.
    pub exclude: Option<i64>,
    filter: String,
}

impl Picker {
    pub fn new(face: i64, at: Pos2, exclude: Option<i64>) -> Self {
        Picker { face, at, exclude, filter: String::new() }
    }
}

pub enum Outcome {
    Open,
    Close,
    /// A person, or `None` for "New person".
    Chose(Option<i64>),
}

pub fn show(ctx: &egui::Context, pick: &mut Picker, people: &[PersonRow]) -> Outcome {
    let mut named: Vec<&PersonRow> = people.iter().filter(|p| p.name.is_some() && Some(p.id) != pick.exclude).collect();
    named.sort_by_key(|p| p.name.as_deref().unwrap_or("").to_lowercase());
    let filtering = named.len() > FILTER_THRESHOLD;
    let q = pick.filter.trim().to_lowercase();
    let shown: Vec<&PersonRow> = named.iter().copied().filter(|p| q.is_empty() || p.name.as_deref().unwrap_or("").to_lowercase().contains(&q)).collect();

    let mut chose = None;
    let area = egui::Area::new(egui::Id::unique("people-move-picker")).order(egui::Order::Foreground).fixed_pos(pick.at).show(ctx, |ui| {
        egui::Frame::new()
            .fill(BG_SIDEBAR)
            .stroke(Stroke::new(1.0, BORDER_LIGHT))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(egui::Margin::same(6))
            .shadow(egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(102) })
            .show(ui, |ui| {
                ui.set_min_width(168.0);
                ui.set_max_width(228.0);
                ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
                if filtering {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut pick.filter)
                            .hint_text(egui::RichText::new("Filter people\u{2026}").color(TEXT_MUTED))
                            .font(FontId::proportional(12.0))
                            .desired_width(f32::INFINITY),
                    );
                    if !resp.has_focus() && pick.filter.is_empty() {
                        resp.request_focus();
                    }
                    ui.add_space(4.0);
                }
                egui::ScrollArea::vertical().max_height(LIST_MAX_H).auto_shrink([true, true]).show(ui, |ui| {
                    for p in &shown {
                        if item(ui, p.name.as_deref().unwrap_or("")) {
                            chose = Some(Some(p.id));
                        }
                    }
                    if item(ui, "New person") {
                        chose = Some(None);
                    }
                });
            });
    });
    if let Some(c) = chose {
        return Outcome::Chose(c);
    }
    let (pressed, at, escape) = ctx.input(|i| (i.pointer.any_pressed(), i.pointer.interact_pos(), i.key_pressed(Key::Escape)));
    if escape || (pressed && at.is_some_and(|p| !area.response.rect.contains(p))) {
        return Outcome::Close;
    }
    Outcome::Open
}

/// Context menu item: 12 px, hover fills hover background.
fn item(ui: &mut egui::Ui, label: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ITEM_H), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, BG_HOVER);
    }
    ui.painter().text(rect.left_center() + Vec2::new(8.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(12.0), TEXT);
    let _ = StrokeKind::Inside;
    resp.clicked()
}
