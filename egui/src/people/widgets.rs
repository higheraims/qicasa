//! Drawing for the People page: buttons, the name box with its suggestion list, and the
//! face tile.

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Id, Key, Margin, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, Vec2};
use qicasa_core::faces::db::{FaceRow, PersonRow};

use crate::style::*;
use crate::thumbs::{face_key, Job, Textures};

/// Tile edge and the cell pitch of a face grid (`FACE_TILE_SIZE`, `FACE_CELL_SIZE`).
pub const TILE: f32 = 96.0;
pub const CELL: f32 = 106.0;

#[derive(Clone, Copy, PartialEq)]
pub enum Btn {
    /// The base `button` rule.
    Plain,
    /// Confirm all.
    Accent,
    /// Filter.
    Orange,
    /// Ignore cluster.
    Warning,
    /// Accept a suggestion.
    Accept,
    /// Reject a suggestion.
    Reject,
    /// A tab.
    Tab,
    /// Expand and back buttons: text only.
    Link,
}

pub const BTN_H: f32 = 28.0;

/// A button with the colours of `kind`; `on` is the filled "pressed" state of a toggle.
pub fn button(ui: &mut Ui, label: &str, kind: Btn, on: bool, enabled: bool) -> Response {
    let font = FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, TEXT);
    let pad = if kind == Btn::Link { 0.0 } else { 12.0 };
    let size = Vec2::new(galley.size().x + pad * 2.0 + 2.0, BTN_H);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    paint_button(ui, rect, label, kind, on, enabled && resp.hovered());
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Width `button` will take, for laying a row out before drawing it.
pub fn button_width(ui: &Ui, label: &str, kind: Btn) -> f32 {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(12.0), TEXT);
    galley.size().x + if kind == Btn::Link { 0.0 } else { 24.0 } + 2.0
}

pub fn paint_button(ui: &Ui, rect: Rect, label: &str, kind: Btn, on: bool, hovered: bool) {
    let hot = hovered || on;
    // (fill, border, text, underline)
    let (fill, border, text, underline) = match kind {
        Btn::Plain => if hot { (ACCENT, ACCENT, TEXT_ON_ACCENT, false) } else { (BG_HOVER, BORDER_LIGHT, TEXT, false) },
        Btn::Accent => if hot { (ACCENT, ACCENT, TEXT_ON_ACCENT, false) } else { (Color32::TRANSPARENT, ACCENT, ACCENT_LIGHT, false) },
        Btn::Orange => if hot { (ORANGE, ORANGE, Color32::WHITE, false) } else { (Color32::TRANSPARENT, ORANGE, ORANGE, false) },
        Btn::Warning => if hot { (WARNING, WARNING, BG_HEADER, false) } else { (Color32::TRANSPARENT, WARNING, WARNING, false) },
        Btn::Accept => if hovered { (ORANGE.gamma_multiply(1.1), ORANGE, Color32::WHITE, false) } else { (ORANGE, ORANGE, Color32::WHITE, false) },
        Btn::Reject => if hovered { (Color32::TRANSPARENT, TEXT, TEXT, false) } else { (Color32::TRANSPARENT, BORDER, TEXT_MUTED, false) },
        Btn::Tab => if hot { (ACCENT, ACCENT, TEXT_ON_ACCENT, false) } else { (Color32::TRANSPARENT, BORDER, TEXT_DIM, false) },
        Btn::Link => (Color32::TRANSPARENT, Color32::TRANSPARENT, ACCENT_LIGHT, hovered),
    };
    let painter = ui.painter();
    if kind != Btn::Link {
        painter.rect(rect, CornerRadius::same(3), fill, Stroke::new(1.0, border), StrokeKind::Inside);
    }
    let text_pos = rect.center();
    let t = painter.text(text_pos, Align2::CENTER_CENTER, label, FontId::proportional(12.0), text);
    if underline {
        painter.hline(t.x_range(), t.bottom(), Stroke::new(1.0, text));
    }
}

/// What a name box asked for this frame.
pub enum NameEvent {
    Idle,
    /// Enter, with the text trimmed (possibly empty).
    Submit(String),
    /// Escape, or the box lost the focus when it cancels on that.
    Cancel,
}

pub struct NameOpts<'a> {
    pub hint: &'a str,
    pub font: f32,
    pub border: Color32,
    /// Take the focus when first drawn (a rename box).
    pub focus_on_open: bool,
    /// Losing the focus cancels (a rename box).
    pub blur_cancels: bool,
}

const SUGGESTIONS: usize = 6;
const SUGGESTION_H: f32 = 24.0;

/// The named people whose name contains what was typed; an exact match is not offered again.
fn matches<'a>(people: &'a [PersonRow], typed: &str) -> Vec<&'a str> {
    let typed = typed.trim().to_lowercase();
    if typed.is_empty() {
        return Vec::new();
    }
    people
        .iter()
        .filter_map(|p| p.name.as_deref())
        .filter(|n| {
            let n = n.to_lowercase();
            n != typed && n.contains(&typed)
        })
        .take(SUGGESTIONS)
        .collect()
}

/// A one-line name box over `rect` with the existing names offered as you type (like an
/// HTML datalist). The list is drawn on top and hit-tested by hand,
/// since a click on it would otherwise take the focus off the box before it registered.
pub fn name_input(ui: &mut Ui, id: Id, rect: Rect, text: &mut String, people: &[PersonRow], o: &NameOpts) -> NameEvent {
    let items_id = id.with("suggestions");
    let focused_id = id.with("had-focus");
    let items: Vec<(Rect, String)> = ui.data(|d| d.get_temp(items_id)).unwrap_or_default();
    let (pressed, pointer) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.latest_pos()));
    let mut keep_focus = false;
    if let (true, Some(p)) = (pressed, pointer) {
        if let Some((_, name)) = items.iter().find(|(r, _)| r.contains(p)) {
            *text = name.clone();
            keep_focus = true;
        }
    }

    ui.painter().rect(rect, CornerRadius::same(3), BG_HEADER, Stroke::new(1.0, o.border), StrokeKind::Inside);
    // In a child ui of its own: `put` would move the parent's cursor to the box.
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    let resp = child.add_sized(
        rect.size(),
        egui::TextEdit::singleline(text)
            .id(id)
            .frame(egui::Frame::NONE)
            .margin(Margin::symmetric(8, 4))
            .align(egui::Align2::LEFT_CENTER)
            .font(FontId::proportional(o.font))
            .text_color(TEXT)
            .hint_text(egui::RichText::new(o.hint).color(TEXT_MUTED)),
    );
    let mut had: bool = ui.data(|d| d.get_temp(focused_id)).unwrap_or(false);
    if (o.focus_on_open && !had && !resp.has_focus()) || keep_focus {
        resp.request_focus();
        if o.focus_on_open && !had {
            // A rename box opens with the old name selected.
            let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            let end = egui::text::CCursor::new(text.chars().count());
            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)));
            state.store(ui.ctx(), id);
        }
    }
    had |= resp.has_focus();
    ui.data_mut(|d| d.insert_temp(focused_id, had));

    let shown: Vec<String> = if resp.has_focus() || keep_focus { matches(people, text).into_iter().map(str::to_owned).collect() } else { Vec::new() };
    let mut new_items = Vec::new();
    if !shown.is_empty() {
        let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, id.with("layer")));
        for (n, name) in shown.iter().enumerate() {
            let item = Rect::from_min_size(rect.left_bottom() + Vec2::new(0.0, 2.0 + n as f32 * SUGGESTION_H), Vec2::new(rect.width().max(160.0), SUGGESTION_H));
            let hovered = pointer.is_some_and(|p| item.contains(p));
            painter.rect(item, CornerRadius::ZERO, if hovered { BG_HOVER } else { BG_HEADER }, Stroke::new(1.0, BORDER), StrokeKind::Inside);
            painter.text(item.left_center() + Vec2::new(8.0, 0.0), Align2::LEFT_CENTER, name, FontId::proportional(12.0), TEXT);
            new_items.push((item, name.clone()));
        }
    }
    ui.data_mut(|d| d.insert_temp(items_id, new_items));

    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    let escape = ui.input(|i| i.key_pressed(Key::Escape));
    if resp.lost_focus() && enter {
        resp.request_focus();
        return NameEvent::Submit(text.trim().to_owned());
    }
    if escape && (resp.has_focus() || resp.lost_focus()) {
        return NameEvent::Cancel;
    }
    if o.blur_cancels && had && !resp.has_focus() && !keep_focus {
        return NameEvent::Cancel;
    }
    NameEvent::Idle
}

/// Which of a tile's three buttons it offers (`TileControls`).
#[derive(Clone, Copy, Default)]
pub struct Controls {
    pub keep: bool,
    pub move_to: bool,
    pub remove: bool,
}

/// What the user did to a tile this frame.
#[derive(Default)]
pub struct TileOut {
    pub open: bool,
    pub keep: bool,
    pub remove: bool,
    /// Where the move picker opens: the button's bottom left.
    pub move_to: Option<Pos2>,
}

/// Draw the texture for `key` covering `rect` (`object-fit: cover`). False when it is not decoded.
pub fn paint_cover(painter: &egui::Painter, tex: &mut Textures, key: i64, rect: Rect, frame: u64) -> bool {
    let Some(t) = tex.get_mut(key) else { return false };
    t.last_drawn = frame;
    let size = t.texture.size_vec2();
    let scale = (rect.width() / size.x).max(rect.height() / size.y);
    let shown = rect.size() / (size * scale);
    let uv = Rect::from_center_size(egui::pos2(0.5, 0.5), shown);
    painter.image(t.texture.id(), rect, uv, Color32::WHITE);
    true
}

/// A face tile: the crop, the orange outline and "?" for a suggestion, and
/// keep / move / remove on hover. Queues the crop for decoding when it is not there yet.
pub fn face_tile(ui: &Ui, rect: Rect, face: &FaceRow, controls: Controls, tex: &mut Textures, frame: u64, wanted: &mut Vec<Job>) -> TileOut {
    let mut out = TileOut::default();
    // A suggestion only exists on a named person; an unnamed cluster's own faces never carry the "?".
    let suggested = !face.confirmed && face.person_name.is_some();
    let resp = ui.interact(rect, ui.scope_id().with(("face-tile", face.id)), Sense::click());
    if resp.double_clicked() {
        out.open = true;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), BG_CELL);
    let key = face_key(face.id);
    if !paint_cover(painter, tex, key, rect.shrink(1.0), frame) && !tex.failed(key) {
        wanted.push(tex.face_job(face.id));
    }
    let border = if suggested { ORANGE } else { BORDER };
    painter.rect_stroke(rect, CornerRadius::same(3), Stroke::new(1.0, border), StrokeKind::Inside);
    if suggested {
        painter.rect_stroke(rect.shrink(1.0), CornerRadius::same(2), Stroke::new(1.0, ORANGE), StrokeKind::Inside);
        paint_badge(painter, Pos2::new(rect.right() - 4.0 - 7.0, rect.top() + 4.0 + 7.0));
    }
    let hot = ui.rect_contains_pointer(rect);
    let n = [controls.keep, controls.move_to, controls.remove].iter().filter(|b| **b).count();
    if hot && n > 0 {
        let bar = Rect::from_min_max(egui::pos2(rect.left() + 1.0, rect.bottom() - 1.0 - 32.0), rect.right_bottom() - Vec2::splat(1.0));
        painter.rect_filled(bar, CornerRadius::ZERO, Color32::from_black_alpha(158));
        let total = n as f32 * 22.0 + (n as f32 - 1.0) * 4.0;
        let x0 = bar.center().x - total / 2.0;
        let y = bar.center().y;
        let mut slot = 0.0;
        let mut button = |glyph: Glyph, colour: Color32, tip: &str| -> (bool, Pos2) {
            let r = Rect::from_min_size(egui::pos2(x0 + slot, y - 11.0), Vec2::splat(22.0));
            slot += 26.0;
            let resp = ui.interact(r, ui.scope_id().with(("face-btn", face.id, tip)), Sense::click());
            let fill = if resp.hovered() { colour.gamma_multiply(1.2) } else { colour };
            painter.circle_filled(r.center(), 11.0, fill);
            paint_glyph(painter, r.center(), glyph);
            let clicked = resp.clicked();
            resp.on_hover_text(tip);
            (clicked, r.left_bottom())
        };
        if controls.keep && button(Glyph::Check, SUCCESS, "Keep").0 {
            out.keep = true;
        }
        if controls.move_to {
            let (clicked, at) = button(Glyph::Arrow, ACCENT, "Move to another person");
            if clicked {
                out.move_to = Some(at);
            }
        }
        if controls.remove && button(Glyph::Cross, ERROR, "Not this photo").0 {
            out.remove = true;
        }
    }
    resp.on_hover_text("Double-click to open the photo");
    out
}

#[derive(Clone, Copy)]
enum Glyph {
    Check,
    Arrow,
    Cross,
}

fn paint_glyph(painter: &egui::Painter, c: Pos2, g: Glyph) {
    let s = Stroke::new(1.6, Color32::WHITE);
    let at = |x: f32, y: f32| c + Vec2::new(x, y);
    match g {
        Glyph::Check => {
            painter.line(vec![at(-4.0, 0.5), at(-1.5, 3.0), at(4.0, -3.0)], s);
        }
        Glyph::Cross => {
            painter.line_segment([at(-3.5, -3.5), at(3.5, 3.5)], s);
            painter.line_segment([at(3.5, -3.5), at(-3.5, 3.5)], s);
        }
        Glyph::Arrow => {
            painter.line_segment([at(-4.5, 0.0), at(4.5, 0.0)], s);
            painter.line(vec![at(1.0, -3.5), at(4.5, 0.0), at(1.0, 3.5)], s);
        }
    }
}

/// Suggestion badge: a 14 px orange disc with a white "?".
pub fn paint_badge(painter: &egui::Painter, c: Pos2) {
    painter.circle_filled(c, 7.0, ORANGE);
    painter.text(c + Vec2::new(0.0, 0.5), Align2::CENTER_CENTER, "?", FontId::proportional(10.0), Color32::WHITE);
}

/// A round crop, for the suggestion card's avatar.
pub fn paint_avatar(painter: &egui::Painter, tex: &mut Textures, face_id: i64, c: Pos2, r: f32, frame: u64, wanted: &mut Vec<Job>) {
    let key = face_key(face_id);
    painter.circle_filled(c, r, BG_CELL);
    let Some(t) = tex.get_mut(key) else {
        if !tex.failed(key) {
            wanted.push(tex.face_job(face_id));
        }
        return;
    };
    t.last_drawn = frame;
    // A circle as a triangle fan with the image's coordinates on each vertex.
    let mut mesh = egui::Mesh::with_texture(t.texture.id());
    let n = 32;
    mesh.vertices.push(egui::epaint::Vertex { pos: c, uv: egui::pos2(0.5, 0.5), color: Color32::WHITE });
    for i in 0..=n {
        let a = i as f32 / n as f32 * std::f32::consts::TAU;
        let (s, co) = a.sin_cos();
        mesh.vertices.push(egui::epaint::Vertex { pos: c + Vec2::new(co, s) * r, uv: egui::pos2(0.5 + co * 0.5, 0.5 + s * 0.5), color: Color32::WHITE });
    }
    for i in 1..=n {
        mesh.indices.extend_from_slice(&[0, i as u32, i as u32 + 1]);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// A person's silhouette in 12 px, for the sidebar rows.
pub fn paint_person_icon(painter: &egui::Painter, c: Pos2, colour: Color32) {
    painter.circle_filled(c + Vec2::new(0.0, -2.5), 2.6, colour);
    let pts: Vec<Pos2> = (0..=10)
        .map(|i| {
            let a = std::f32::consts::PI * (1.0 + i as f32 / 10.0);
            c + Vec2::new(a.cos() * 4.6, 5.0 + a.sin() * 4.2)
        })
        .collect();
    painter.add(egui::Shape::convex_polygon(pts, colour, Stroke::NONE));
}

/// 1234567 as "1,234,567".
pub fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 face", "2 faces".
pub fn plural(n: i64, noun: &str) -> String {
    format!("{} {noun}{}", thousands(n), if n == 1 { "" } else { "s" })
}

/// A button at a fixed place (`id` keeps two buttons with one label apart).
pub fn button_at(ui: &mut Ui, id: Id, pos: Pos2, label: &str, kind: Btn, on: bool, enabled: bool) -> Response {
    let w = button_width(ui, label, kind);
    let rect = Rect::from_min_size(pos, Vec2::new(w, BTN_H));
    let resp = ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() });
    paint_button(ui, rect, label, kind, on, enabled && resp.hovered());
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str) -> PersonRow {
        PersonRow { id: 1, name: Some(name.to_owned()), face_count: 1, suggested_count: 0, queued_count: 0, cover_face_id: 0 }
    }

    #[test]
    fn thousands_groups_digits() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(12_681), "12,681");
        assert_eq!(thousands(-1_234_567), "-1,234,567");
    }

    #[test]
    fn plural_follows_the_count() {
        assert_eq!(plural(1, "face"), "1 face");
        assert_eq!(plural(2, "face"), "2 faces");
        assert_eq!(plural(0, "face"), "0 faces");
    }

    #[test]
    fn name_matches_are_contained_text_and_skip_the_exact_name() {
        let people = [person("Anna Smith"), person("Hannah"), person("Bob")];
        assert_eq!(matches(&people, "ann"), ["Anna Smith", "Hannah"]);
        assert_eq!(matches(&people, "bob"), Vec::<&str>::new());
        assert!(matches(&people, "  ").is_empty());
    }
}
