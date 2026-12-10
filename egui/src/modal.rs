//! The one dialog helper: a dimmed backdrop, a titled card in the look of
//! the settings dialog, a body the caller draws, and a row of buttons. It owns
//! the keyboard while it is up: Escape or a click outside dismisses it, Enter
//! presses the default button (unless a text box has the focus).
//!
//! The app asks `keyboard_taken` before it hands keys to the grid, the viewer or
//! the shortcut table, so a key meant for the dialog never reaches what is under
//! it. Call `show` every frame while the dialog is open.

use eframe::egui::{self, Color32, CornerRadius, Id, Key, Modifiers, Sense, Stroke, Vec2};

use crate::style::*;

pub struct Button {
    pub label: &'static str,
    /// Drawn in the accent colour: the answer that does the work.
    pub primary: bool,
}

pub struct Spec<'a> {
    pub title: &'a str,
    pub width: f32,
    pub buttons: &'a [Button],
    /// The button Enter presses; `None` leaves Enter alone.
    pub enter: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Open,
    /// The button at this index was pressed (or Enter, for the default one).
    Button(usize),
    /// Escape, the close box, or a click outside.
    Dismissed,
}

/// Yes and No, for the question dialogs: Enter is Yes.
pub const YES_NO: [Button; 2] = [Button { label: "Yes", primary: true }, Button { label: "No", primary: false }];

/// OK and Cancel, the pair the confirm dialogs use: Enter is OK.
pub const OK_CANCEL: [Button; 2] = [Button { label: "OK", primary: true }, Button { label: "Cancel", primary: false }];

/// Show the dialog for this frame. `id` must stay the same while it is open.
pub fn show(ctx: &egui::Context, id: Id, spec: &Spec, body: impl FnOnce(&mut egui::Ui)) -> Outcome {
    let frame = egui::Frame::new().fill(BG_SIDEBAR).stroke(Stroke::new(1.0, BORDER_LIGHT)).corner_radius(CornerRadius::same(4)).shadow(egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(100) });
    let mut pressed = None;
    let mut close_box = false;
    let modal = egui::Modal::new(id).backdrop_color(Color32::from_black_alpha(128)).frame(frame).show(ctx, |ui| {
        ui.set_width(spec.width);
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
        // Settings header: title left, close box right, a line under.
        let header = egui::Rect::from_min_size(ui.cursor().min, Vec2::new(spec.width, 38.0));
        ui.allocate_rect(header, Sense::hover());
        ui.painter().text(header.left_center() + Vec2::new(12.0, 0.0), egui::Align2::LEFT_CENTER, spec.title, egui::FontId::proportional(13.0), TEXT);
        let close = egui::Rect::from_center_size(header.right_center() - Vec2::new(22.0, 0.0), Vec2::new(24.0, 24.0));
        let resp = ui.interact(close, id.with("close"), Sense::click());
        let fg = if resp.hovered() { TEXT } else { TEXT_MUTED };
        let (c, s) = (close.center(), Stroke::new(1.2, fg));
        ui.painter().line_segment([c + Vec2::new(-4.5, -4.5), c + Vec2::new(4.5, 4.5)], s);
        ui.painter().line_segment([c + Vec2::new(-4.5, 4.5), c + Vec2::new(4.5, -4.5)], s);
        close_box = resp.on_hover_text("Close").clicked();
        ui.painter().hline(header.x_range(), header.bottom(), Stroke::new(1.0, BORDER));

        egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
            ui.set_width(spec.width - 24.0);
            body(ui);
            if !spec.buttons.is_empty() {
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Right to left, so the first button ends up on the left of the last.
                    for (i, b) in spec.buttons.iter().enumerate().rev() {
                        let mut button = egui::Button::new(egui::RichText::new(b.label).size(12.0).color(if b.primary { TEXT_ON_ACCENT } else { TEXT }));
                        button = button.min_size(Vec2::new(64.0, 24.0));
                        if b.primary {
                            button = button.fill(ACCENT);
                        }
                        if ui.add(button).clicked() {
                            pressed = Some(i);
                        }
                    }
                });
            }
        });
    });
    if let Some(i) = pressed {
        return Outcome::Button(i);
    }
    if let Some(i) = spec.enter {
        if !ctx.egui_wants_keyboard_input() && ctx.input_mut(|inp| inp.consume_key(Modifiers::NONE, Key::Enter)) {
            return Outcome::Button(i);
        }
    }
    if close_box || modal.should_close() {
        return Outcome::Dismissed;
    }
    Outcome::Open
}

/// True while a menu or a dialog has the keyboard. A popup takes Escape first, and a
/// dialog takes everything, so nothing else should act on keys that frame. A dialog
/// counts from the frame after it is first shown, until the frame after it is gone.
pub fn keyboard_taken(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx) || ctx.memory(|m| m.top_modal_layer().is_some())
}
