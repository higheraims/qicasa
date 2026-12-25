//! The undecorated window's chrome: title bar, window buttons, edge resize.

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Stroke};

use crate::style::*;

/// Once the compositor takes over a move or resize it keeps the button
/// release, so egui would think the button is still down and swallow the
/// next press. Supply the release ourselves on the frame after a hand-off.
pub fn release_after_handoff(handed_off: &mut bool, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
    if std::mem::take(handed_off) {
        if let Some(pos) = ctx.input(|i| i.pointer.latest_pos()) {
            let release = egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() };
            raw_input.events.insert(0, release);
        }
    }
}

/// The app-drawn title bar (the window is undecorated):
/// wordmark, the menu bar (drawn by `menus`), the search box (`search`, drawn right to left
/// beside the window buttons), drag to move, double-click to maximize, and minimize /
/// maximize-restore / close. Returns true if it started a window move.
pub fn title_bar(ui: &mut egui::Ui, menus: impl FnOnce(&mut egui::Ui), search: impl FnOnce(&mut egui::Ui)) -> bool {
    let ctx = ui.ctx().clone();
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let bar = ui.max_rect();
    // Registered first so the buttons, added later, sit on top and take their own clicks.
    let drag = ui.interact(bar, ui.scope_id().with("drag"), Sense::click_and_drag());
    if drag.double_clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    }
    let moving = !drag.double_clicked() && drag.drag_started_by(egui::PointerButton::Primary);
    if moving {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }

    ui.horizontal_centered(|ui| {
        let mut logo = egui::text::LayoutJob::default();
        let font = egui::FontId::new(18.0, egui::FontFamily::Name(WORDMARK.into()));
        logo.append("q", 0.0, egui::TextFormat::simple(font.clone(), ACCENT_LIGHT));
        logo.append("icasa", 0.0, egui::TextFormat::simple(font, TEXT));
        ui.label(logo);
        ui.add_space(8.0);
        menus(ui);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if window_button(ui, WindowGlyph::Close).clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            let glyph = if maximized { WindowGlyph::Restore } else { WindowGlyph::Maximize };
            if window_button(ui, glyph).clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }
            if window_button(ui, WindowGlyph::Minimize).clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            search(ui);
        });
    });
    moving
}

#[derive(Clone, Copy, PartialEq)]
enum WindowGlyph {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// A 28x22 window button with its glyph drawn as lines.
fn window_button(ui: &mut egui::Ui, glyph: WindowGlyph) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 22.0), Sense::click());
    let hovered = resp.hovered();
    let (bg, fg) = match (hovered, glyph == WindowGlyph::Close) {
        (true, true) => (ERROR, Color32::WHITE),
        (true, false) => (BG_HOVER, TEXT),
        (false, _) => (Color32::TRANSPARENT, TEXT_MUTED),
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), bg);
    let stroke = Stroke::new(1.0, fg);
    let c = rect.center();
    let at = |x: f32, y: f32| egui::pos2(c.x + x, c.y + y);
    match glyph {
        WindowGlyph::Minimize => {
            painter.line_segment([at(-5.0, 0.5), at(5.0, 0.5)], stroke);
        }
        WindowGlyph::Maximize => {
            painter.rect_stroke(Rect::from_min_max(at(-4.5, -4.5), at(4.5, 4.5)), CornerRadius::ZERO, stroke, egui::StrokeKind::Middle);
        }
        WindowGlyph::Restore => {
            painter.rect_stroke(Rect::from_min_max(at(-4.5, -2.5), at(2.5, 4.5)), CornerRadius::ZERO, stroke, egui::StrokeKind::Middle);
            painter.line(vec![at(-2.5, -2.5), at(-2.5, -4.5), at(4.5, -4.5), at(4.5, 2.5), at(2.5, 2.5)], stroke);
        }
        WindowGlyph::Close => {
            painter.line_segment([at(-4.5, -4.5), at(4.5, 4.5)], stroke);
            painter.line_segment([at(-4.5, 4.5), at(4.5, -4.5)], stroke);
        }
    }
    resp
}

/// Resize from the window edges. An undecorated window on Wayland gets no
/// compositor resize border, so the app starts the resize.
/// Returns true if it started one.
pub fn resize_edges(ctx: &egui::Context) -> bool {
    // A maximized or full-screen window has no edges to drag.
    if ctx.input(|i| i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false)) {
        return false;
    }
    const EDGE: f32 = 5.0;
    let screen = ctx.content_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else { return false };
    let (n, s) = (pos.y - screen.top() < EDGE, screen.bottom() - pos.y < EDGE);
    let (w, e) = (pos.x - screen.left() < EDGE, screen.right() - pos.x < EDGE);
    use egui::{CursorIcon as C, ResizeDirection as D};
    let (dir, cursor) = match (n, s, w, e) {
        (true, _, true, _) => (D::NorthWest, C::ResizeNorthWest),
        (true, _, _, true) => (D::NorthEast, C::ResizeNorthEast),
        (_, true, true, _) => (D::SouthWest, C::ResizeSouthWest),
        (_, true, _, true) => (D::SouthEast, C::ResizeSouthEast),
        (true, ..) => (D::North, C::ResizeNorth),
        (_, true, ..) => (D::South, C::ResizeSouth),
        (.., true, _) => (D::West, C::ResizeWest),
        (.., true) => (D::East, C::ResizeEast),
        _ => return false,
    };
    ctx.set_cursor_icon(cursor);
    let pressed = ctx.input(|i| i.pointer.primary_pressed());
    if pressed {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
    }
    pressed
}
