//! The selection tray: a bar above the status bar while anything is selected, with a
//! thumbnail for as many selected photos as fit, "N selected, M held", and the buttons
//! that hold (pin) or release the selection, clear it, and add it to an album. Held
//! photos carry a green frame and a pin.

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, RectAlign, Sense, Stroke, Ui, Vec2};
use qicasa_core::types::FileRow;

use crate::commands::{Command, Entry};
use crate::selection::Held;
use crate::style::*;
use crate::thumbs::{Job, Textures};

/// The strip's height: 48px thumbnails, 4px padding either side, the 1px top border.
pub const HEIGHT: f32 = 57.0;

const THUMB: f32 = 48.0;
/// A thumbnail and the gap after it.
const STEP: f32 = THUMB + 4.0;
const BUTTON: f32 = 28.0;
/// `#3f9d2a`, the held frame and the pressed pin button.
const HELD_GREEN: Color32 = Color32::from_rgb(0x3f, 0x9d, 0x2a);

/// What the user did in the tray this frame.
pub enum Event {
    /// The pin button: hold the selection, or release it when it is all held.
    ToggleHold,
    /// The clear button: empty the selection and the tray.
    Clear,
    /// A command picked from the add-to-album menu.
    Menu(Command),
}

pub struct Input<'a> {
    /// The rows of what is selected, in the order they are shown; some may not resolve yet.
    pub rows: &'a [FileRow],
    /// How many photos are selected (not how many rows resolved).
    pub selected: usize,
    pub held: &'a Held,
    /// Every selected photo is held, so the pin button is pressed.
    pub all_held: bool,
    /// The add-to-album menu: one entry per album, then "New album...".
    pub albums: &'a [Entry],
}

/// "N selected" and, while photos are held, ", M held".
pub fn count_text(selected: usize, held: usize) -> String {
    if held > 0 { format!("{selected} selected, {held} held") } else { format!("{selected} selected") }
}

/// The "+N" after the thumbnails when more are selected than are shown.
pub fn more_text(selected: usize, shown: usize) -> Option<String> {
    (selected > shown).then(|| format!("+{}", selected - shown))
}

/// How many thumbnails to draw in a strip `width` wide. When they do not all fit, room is left
/// for a "+N" label `label_width` wide after the last one.
pub fn thumbs_that_fit(width: f32, selected: usize, label_width: f32) -> usize {
    let fit = |w: f32| ((w + 4.0) / STEP).floor().max(0.0) as usize;
    if fit(width) >= selected { selected } else { fit(width - label_width - 2.0) }
}

/// The part of a texture that fills a square without distorting it (`object-fit: cover`).
pub fn cover_uv(width: f32, height: f32) -> Rect {
    let (mut u, mut v) = (0.0, 0.0);
    if width > height {
        u = (1.0 - height / width) / 2.0;
    } else if height > width {
        v = (1.0 - width / height) / 2.0;
    }
    Rect::from_min_max(egui::pos2(u, v), egui::pos2(1.0 - u, 1.0 - v))
}

/// Draw the tray into `ui` (a bottom panel `HEIGHT` tall). Returns what was pressed and the
/// decode jobs for thumbnails that are not loaded yet; the app queues those after the page's own.
pub fn show(ui: &mut Ui, input: &Input, tex: &mut Textures, frame: u64) -> (Vec<Event>, Vec<Job>) {
    let mut events = Vec::new();
    let mut jobs = Vec::new();
    let full = ui.max_rect();
    let painter = ui.painter().clone();
    painter.hline(full.x_range(), full.top() + 0.5, Stroke::new(1.0, BORDER));
    let mid = full.top() + 0.5 + (full.height() - 1.0) / 2.0;

    // The buttons, flush right with a 10px margin, 4px apart.
    let button = |i: usize| Rect::from_center_size(egui::pos2(full.right() - 10.0 - BUTTON / 2.0 - (2 - i) as f32 * (BUTTON + 4.0), mid), Vec2::splat(BUTTON));
    let (pin, clear, album) = (button(0), button(1), button(2));
    let pin_resp = tray_button(ui, "tray-pin", pin, input.all_held, if input.all_held { "Release held items" } else { "Hold selected items" }, paint_pushpin_icon);
    let clear_resp = tray_button(ui, "tray-clear", clear, false, "Clear items from the selection", paint_clear_icon);
    let album_resp = tray_button(ui, "tray-album", album, false, "Add selected items to an album", paint_album_icon);
    if pin_resp.clicked() {
        events.push(Event::ToggleHold);
    }
    if clear_resp.clicked() {
        events.push(Event::Clear);
    }
    if let Some(out) = egui::Popup::menu(&album_resp).align(RectAlign::TOP_START).show(|ui| crate::menu_ui::show(ui, input.albums)) {
        if let Some(cmd) = out.inner {
            events.push(Event::Menu(cmd));
        }
    }

    // The count sits left of the buttons, 10px off them.
    let count = painter.layout_no_wrap(count_text(input.selected, input.held.len()), FontId::proportional(12.0), TEXT_DIM);
    let count_left = pin.left() - 10.0 - count.size().x;
    painter.galley(egui::pos2(count_left, mid - count.size().y / 2.0), count, TEXT_DIM);

    // The strip takes the rest; what does not fit is cut off.
    let strip = Rect::from_min_max(egui::pos2(full.left() + 10.0, full.top() + 1.0), egui::pos2(count_left - 10.0, full.bottom()));
    let clipped = painter.with_clip_rect(strip);
    let label_width = painter.layout_no_wrap(format!("+{}", input.selected), FontId::proportional(12.0), TEXT_DIM).size().x;
    let shown = thumbs_that_fit(strip.width(), input.selected, label_width).min(input.rows.len());
    let mut x = strip.left();
    for f in input.rows.iter().take(shown) {
        let rect = Rect::from_min_size(egui::pos2(x, mid - THUMB / 2.0), Vec2::splat(THUMB));
        x += STEP;
        let held = input.held.contains(f.id);
        paint_thumb(&clipped, rect, f, held, tex, frame, &mut jobs);
        // `title={f.name}`
        if strip.contains(rect.center()) {
            ui.interact(rect.intersect(strip), ui.scope_id().with(("tray-thumb", f.id)), Sense::hover()).on_hover_text(&f.name);
        }
    }
    if let Some(more) = more_text(input.selected, shown) {
        clipped.text(egui::pos2(x + 2.0, mid), Align2::LEFT_CENTER, more, FontId::proportional(12.0), TEXT_DIM);
    }
    (events, jobs)
}

/// One 48px thumbnail: the picture covering the square, a 1px frame (green when held) and a
/// pin in the corner of a held one.
fn paint_thumb(painter: &egui::Painter, rect: Rect, f: &FileRow, held: bool, tex: &mut Textures, frame: u64, jobs: &mut Vec<Job>) {
    let radius = CornerRadius::same(2);
    painter.rect_filled(rect, radius, BG_CELL);
    let inner = rect.shrink(1.0);
    if let Some(t) = tex.get_mut(f.id) {
        t.last_drawn = frame;
        let size = t.texture.size_vec2();
        painter.image(t.texture.id(), inner, cover_uv(size.x, size.y), Color32::WHITE);
    } else if !tex.failed(f.id) && crate::grid::selectable(f) {
        jobs.push(tex.job_for(f));
    }
    painter.rect_stroke(rect, radius, Stroke::new(1.0, if held { HELD_GREEN } else { BORDER }), egui::StrokeKind::Inside);
    if held {
        // Tray pin: 10px, at the top right.
        paint_pushpin(painter, Rect::from_min_size(egui::pos2(rect.right() - 1.0 - 10.0, rect.top()), Vec2::splat(10.0)));
    }
}

/// Tray button: 28px square, 1px border, a light fill on hover; green when active.
fn tray_button(ui: &mut Ui, id: &str, rect: Rect, active: bool, tip: &str, icon: fn(&egui::Painter, Rect)) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(id), Sense::click()).on_hover_text(tip);
    let radius = CornerRadius::same(3);
    let painter = ui.painter();
    if active {
        painter.rect_filled(rect, radius, Color32::from_rgba_unmultiplied(63, 157, 42, 64));
    } else if resp.hovered() {
        painter.rect_filled(rect, radius, Color32::from_white_alpha(20));
    }
    painter.rect_stroke(rect, radius, Stroke::new(1.0, if active { HELD_GREEN } else { BORDER }), egui::StrokeKind::Inside);
    icon(painter, rect);
    resp
}

fn paint_pushpin_icon(painter: &egui::Painter, rect: Rect) {
    paint_pushpin(painter, Rect::from_center_size(rect.center(), Vec2::splat(15.0)));
}

/// U+2B58, a heavy circle.
fn paint_clear_icon(painter: &egui::Painter, rect: Rect) {
    painter.circle_stroke(rect.center(), 5.0, Stroke::new(1.8, TEXT));
}

/// U+25A4, a square with horizontal lines.
fn paint_album_icon(painter: &egui::Painter, rect: Rect) {
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(12.0));
    painter.rect_stroke(sq, CornerRadius::ZERO, Stroke::new(1.3, TEXT), egui::StrokeKind::Inside);
    for dy in [-2.7, 0.0, 2.7] {
        painter.hline(sq.shrink2(Vec2::new(2.0, 0.0)).x_range(), sq.center().y + dy, Stroke::new(1.0, TEXT));
    }
}

/// The pushpin (U+1F4CC): a red head on a short barrel, the needle slanting down to the left.
fn paint_pushpin(painter: &egui::Painter, rect: Rect) {
    let s = rect.width();
    let at = |x: f32, y: f32| -> Pos2 { rect.min + Vec2::new(x * s, y * s) };
    let red = Color32::from_rgb(0xdd, 0x2e, 0x44);
    painter.line_segment([at(0.52, 0.55), at(0.12, 0.95)], Stroke::new((s * 0.09).max(1.0), Color32::from_rgb(0xaa, 0xb8, 0xc2)));
    painter.line_segment([at(0.62, 0.42), at(0.48, 0.56)], Stroke::new(s * 0.26, red));
    painter.line_segment([at(0.66, 0.2), at(0.8, 0.34)], Stroke::new(s * 0.14, Color32::from_rgb(0xbb, 0x1a, 0x34)));
    painter.line_segment([at(0.55, 0.1), at(0.9, 0.45)], Stroke::new(s * 0.2, red));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_names_the_held_photos_only_while_there_are_some() {
        assert_eq!(count_text(3, 0), "3 selected");
        assert_eq!(count_text(5, 2), "5 selected, 2 held");
    }

    #[test]
    fn the_strip_shows_twelve_thumbnails_and_counts_the_rest() {
        assert_eq!(more_text(12, 12), None);
        assert_eq!(more_text(13, 12).as_deref(), Some("+1"));
        assert_eq!(more_text(40, 12).as_deref(), Some("+28"));
    }

    #[test]
    fn cover_crops_the_long_side_and_keeps_the_middle() {
        assert_eq!(cover_uv(100.0, 100.0), Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)));
        let wide = cover_uv(200.0, 100.0);
        assert_eq!((wide.min.x, wide.max.x, wide.min.y, wide.max.y), (0.25, 0.75, 0.0, 1.0));
        let tall = cover_uv(100.0, 400.0);
        assert_eq!((tall.min.y, tall.max.y), (0.375, 0.625));
    }

    #[test]
    fn the_strip_shows_every_thumbnail_that_fits_and_keeps_room_for_the_count() {
        // Ten thumbnails need 10 * 52 - 4 = 516px.
        assert_eq!(thumbs_that_fit(516.0, 10, 20.0), 10);
        assert_eq!(thumbs_that_fit(1000.0, 3, 20.0), 3);
        // 30 selected in 516px: the "+N" label takes its room, so one thumbnail fewer shows.
        assert_eq!(thumbs_that_fit(516.0, 30, 20.0), 9);
        assert_eq!(thumbs_that_fit(10.0, 30, 20.0), 0);
    }
}
