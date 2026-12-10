//! The small informational dialogs, on the shared modal helper: Help > About
//! and Help > Keyboard Shortcuts.

use eframe::egui::{self, Color32, CornerRadius, Id, Key, Modifiers, RichText, Stroke, Vec2};

use crate::commands::{shortcut_rows, Section};
use crate::modal::{self, Outcome, Spec};
use crate::style::*;

/// What the app is called: the crate and the product are both `qicasa`.
const APP_NAME: &str = "qicasa";

/// Help > About. The version, description, authors and repository come from the crate's Cargo
/// metadata at build time; a line with no metadata behind it is left out.
pub fn about(ctx: &egui::Context) -> Outcome {
    let (name, version) = (APP_NAME, env!("CARGO_PKG_VERSION"));
    let spec = Spec { title: &format!("About {name}"), width: 360.0, buttons: &[], enter: Some(0) };
    let icon = app_icon(ctx);
    let outcome = modal::show(ctx, Id::unique("about"), &spec, |ui| {
        ui.horizontal_top(|ui| {
            ui.image((icon.id(), Vec2::splat(ICON_SIZE)));
            ui.add_space(8.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(name).size(14.0).strong().color(TEXT));
                    ui.label(RichText::new(version).size(12.0).color(TEXT_MUTED));
                });
                let description = env!("CARGO_PKG_DESCRIPTION");
                if !description.is_empty() {
                    ui.label(RichText::new(description).size(12.0).color(TEXT_DIM));
                }
                // Cargo joins several authors with ':'.
                for author in env!("CARGO_PKG_AUTHORS").split(':').filter(|a| !a.is_empty()) {
                    ui.add(egui::Label::new(RichText::new(author).size(12.0).color(TEXT_DIM)).selectable(true));
                }
                let repository = env!("CARGO_PKG_REPOSITORY");
                if !repository.is_empty() {
                    ui.add(egui::Label::new(RichText::new(repository).size(12.0).color(TEXT_DIM)).selectable(true));
                }
            });
        });
    });
    // Enter closes About too (it has no button for it to press).
    if outcome == Outcome::Button(0) { Outcome::Dismissed } else { outcome }
}

/// The app icon's size in the About dialog.
const ICON_SIZE: f32 = 64.0;

/// The app icon as a texture, decoded from the PNG the binary embeds the first time it is asked
/// for and kept in the context after that.
fn app_icon(ctx: &egui::Context) -> egui::TextureHandle {
    let id = Id::unique("about-app-icon");
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return tex;
    }
    let rgba = image::load_from_memory(crate::ICON_PNG).expect("the bundled icon is a valid PNG").to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
    let tex = ctx.load_texture("app-icon", image, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    tex
}

/// Help > Keyboard Shortcuts: the key table in three sections. F1 closes it as well as Escape.
pub fn shortcuts(ctx: &egui::Context) -> Outcome {
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1)) {
        return Outcome::Dismissed;
    }
    let spec = Spec { title: "Keyboard shortcuts", width: 480.0, buttons: &[], enter: None };
    let height = (ctx.content_rect().height() * 0.75).max(200.0);
    modal::show(ctx, Id::unique("shortcuts"), &spec, |ui| {
        egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink([false, true]).show(ui, |ui| {
            let rows = shortcut_rows();
            for (section, title) in [(Section::Library, "Library"), (Section::Viewer, "Viewer"), (Section::Everywhere, "Everywhere")] {
                ui.add_space(4.0);
                ui.label(RichText::new(title.to_uppercase()).size(11.0).color(TEXT_MUTED));
                ui.add_space(2.0);
                for (_, keys, action) in rows.iter().filter(|r| r.0 == section) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(208.0, 20.0), egui::Sense::hover());
                        let mut x = rect.left();
                        for (i, k) in keys.split(" / ").enumerate() {
                            if i > 0 {
                                let slash = ui.painter().text(egui::pos2(x + 2.0, rect.center().y), egui::Align2::LEFT_CENTER, "/", egui::FontId::proportional(12.0), TEXT_DIM);
                                x = slash.right() + 6.0;
                            }
                            x = kbd(ui, egui::pos2(x, rect.center().y), k);
                        }
                        ui.label(RichText::new(*action).size(12.0).color(TEXT));
                    });
                }
            }
        });
    })
}

/// A key chip in the shortcuts table: 11 px text in a bordered chip. Returns the chip's right edge.
fn kbd(ui: &egui::Ui, left_center: egui::Pos2, text: &str) -> f32 {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), egui::FontId::proportional(11.0), TEXT_DIM);
    let rect = egui::Rect::from_min_size(egui::pos2(left_center.x, left_center.y - 9.0), Vec2::new(galley.size().x + 10.0, 18.0));
    ui.painter().rect(rect, CornerRadius::same(3), BG_HOVER, Stroke::new(1.0, BORDER_LIGHT), egui::StrokeKind::Inside);
    ui.painter().galley(egui::pos2(rect.left() + 5.0, rect.center().y - galley.size().y / 2.0), galley, Color32::PLACEHOLDER);
    rect.right()
}
