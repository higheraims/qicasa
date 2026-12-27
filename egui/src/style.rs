//! Palette, fonts and egui visuals, matching the app's dark look.

use std::path::PathBuf;

use eframe::egui::{self, Color32, Stroke};

// The app's palette.
pub const BG_MAIN: Color32 = Color32::from_rgb(0x1e, 0x1e, 0x1e);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(0x25, 0x25, 0x26);
pub const BG_HEADER: Color32 = Color32::from_rgb(0x2d, 0x2d, 0x2d);
pub const BG_CELL: Color32 = Color32::from_rgb(0x2a, 0x2a, 0x2a);
pub const BG_SELECTED: Color32 = Color32::from_rgb(0x09, 0x47, 0x71);
pub const SELECT_BORDER: Color32 = Color32::from_rgb(0x37, 0x94, 0xff);
pub const TEXT: Color32 = Color32::from_rgb(0xd4, 0xd4, 0xd4);
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x9d, 0x9d, 0x9d);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x6e, 0x6e, 0x6e);
pub const ACCENT: Color32 = Color32::from_rgb(0x00, 0x7a, 0xcc);
pub const ACCENT_LIGHT: Color32 = Color32::from_rgb(0x4f, 0xc3, 0xf7);
pub const BG_HOVER: Color32 = Color32::from_rgb(0x3a, 0x3a, 0x3a);
pub const BORDER: Color32 = Color32::from_rgb(0x3c, 0x3c, 0x3c);
pub const ERROR: Color32 = Color32::from_rgb(0xf4, 0x47, 0x47);
pub const SUCCESS: Color32 = Color32::from_rgb(0x4e, 0xc9, 0xb0);
pub const WARNING: Color32 = Color32::from_rgb(0xdc, 0xdc, 0xaa);
pub const BORDER_LIGHT: Color32 = Color32::from_rgb(0x55, 0x55, 0x55);
/// The suggestion orange: suggestion badge, people filter button and suggested face tile.
pub const ORANGE: Color32 = Color32::from_rgb(0xe8, 0x82, 0x0c);

/// Font family for the wordmark: Noto Sans Bold, pinned.
pub const WORDMARK: &str = "wordmark";

/// Use the system's default sans-serif font. The font stack falls through to
/// `sans-serif`, so ask fontconfig what that is (on Windows and macOS, take the
/// system UI font from its fixed path); egui's own fonts stay behind it as
/// fallbacks for symbols the system font lacks.
fn load_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut add = |name: &str, pattern: &str| -> bool {
        let Some(data) = font_file(pattern).and_then(|path| std::fs::read(path).ok()) else {
            eprintln!("[egui] no font for {pattern}, keeping egui's default");
            return false;
        };
        fonts.font_data.insert(name.to_owned(), egui::FontData::from_owned(data).into());
        true
    };
    let body = add("system-sans", "sans-serif");
    let bold = add("noto-sans-bold", "Noto Sans:bold");
    if body {
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "system-sans".to_owned());
    }
    // Segoe UI has no stars (U+2605, U+2606), and neither have egui's own fonts. On
    // Linux the system sans-serif usually does. Segoe UI Symbol on Windows, and Arial
    // Unicode on macOS, go last, so they only fill gaps.
    #[cfg(any(windows, target_os = "macos"))]
    if add("symbols", "symbols") {
        fonts.families.entry(egui::FontFamily::Proportional).or_default().push("symbols".to_owned());
    }
    let mut wordmark = fonts.families.get(&egui::FontFamily::Proportional).cloned().unwrap_or_default();
    if bold {
        wordmark.insert(0, "noto-sans-bold".to_owned());
    }
    fonts.families.insert(egui::FontFamily::Name(WORDMARK.into()), wordmark);
    ctx.set_fonts(fonts);
}

/// The font file for `pattern`: fontconfig's pick on Linux, a stock font from
/// `%WINDIR%\Fonts` on Windows (Segoe UI for the sans-serif body, bold for the wordmark,
/// Segoe UI Symbol for `symbols`), or one from `/System/Library/Fonts` on macOS.
#[cfg(windows)]
fn font_file(pattern: &str) -> Option<PathBuf> {
    let file = match pattern {
        "symbols" => "seguisym.ttf",
        p if p.ends_with(":bold") => "segoeuib.ttf",
        _ => "segoeui.ttf",
    };
    let dir = std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot"))?;
    let path = PathBuf::from(dir).join("Fonts").join(file);
    path.is_file().then_some(path)
}

/// macOS ships no fontconfig. The body is San Francisco (SFNS.ttf, macOS 11 and
/// later), a variable font that egui draws at its default instance, Regular. A
/// variable font gives egui no way to pick Bold, so the wordmark takes Arial Bold.
/// Arial stands in for the body on a system without SFNS.ttf.
#[cfg(target_os = "macos")]
fn font_file(pattern: &str) -> Option<PathBuf> {
    let candidates: &[&str] = match pattern {
        "symbols" => &["/System/Library/Fonts/Supplemental/Arial Unicode.ttf"],
        p if p.ends_with(":bold") => &["/System/Library/Fonts/Supplemental/Arial Bold.ttf"],
        _ => &["/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/Supplemental/Arial.ttf"],
    };
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn font_file(pattern: &str) -> Option<PathBuf> {
    fc_match(pattern)
}

/// The font file fontconfig picks for `pattern`.
#[cfg(all(unix, not(target_os = "macos")))]
fn fc_match(pattern: &str) -> Option<PathBuf> {
    let out = std::process::Command::new("fc-match").args(["--format=%{file}", pattern]).output().ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
}

/// The dark visuals with the palette applied.
pub fn visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_SIDEBAR;
    // Menus, tooltips and dialogs draw on the sidebar background with a lighter border.
    visuals.window_fill = BG_SIDEBAR;
    visuals.window_stroke = Stroke::new(1.0, BORDER_LIGHT);
    visuals.menu_corner_radius = egui::CornerRadius::same(3);
    visuals.popup_shadow = egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(100) };
    visuals.extreme_bg_color = BG_MAIN;
    visuals.selection.bg_fill = BG_SELECTED;
    visuals.selection.stroke = Stroke::new(1.0, SELECT_BORDER);
    visuals.override_text_color = Some(TEXT);
    // A `TextEdit` paints its hint in `weak_text_color`, which otherwise derives from the
    // override above (`TEXT` at 60% alpha) and replaces any colour set on the hint itself.
    // A hint is muted text colour, so set it once here.
    visuals.weak_text_color = Some(TEXT_MUTED);
    visuals
}

pub fn apply_style(ctx: &egui::Context) {
    ctx.set_visuals(visuals());
    load_fonts(ctx);
    // The base font is 13px; Small is 2px under Body.
    use egui::{FontFamily::{Monospace, Proportional}, FontId, TextStyle};
    ctx.global_style_mut(|style| {
        style.spacing.menu_margin = egui::Margin::symmetric(0, 4);
        style.text_styles = [
            (TextStyle::Heading, FontId::new(18.0, Proportional)),
            (TextStyle::Body, FontId::new(13.0, Proportional)),
            (TextStyle::Monospace, FontId::new(13.0, Monospace)),
            (TextStyle::Button, FontId::new(13.0, Proportional)),
            (TextStyle::Small, FontId::new(11.0, Proportional)),
        ]
        .into();
    });
}

// ── Helpers ────────────────────────────────────────────────────────────

pub const TEXT_ON_ACCENT: Color32 = Color32::WHITE;
/// Star badge colour.
pub const STAR: Color32 = Color32::from_rgb(0xf5, 0xc5, 0x18);

/// Folder tree row height: 2px padding either side of a 12px label button.
pub const TREE_ROW_H: f32 = 22.0;
/// Folder tree row left padding at depth 0, and the extra indent per level.
pub const TREE_ROW_PAD: f32 = 8.0;
pub const TREE_INDENT: f32 = 14.0;
/// Tree caret button width.
pub const TREE_CARET_W: f32 = 14.0;

/// Tree label button font (12px).
pub fn tree_label_font() -> egui::FontId {
    egui::FontId::proportional(12.0)
}

/// Tree label button colour: secondary text colour, on-accent text colour when selected.
pub fn tree_label_fg(selected: bool) -> Color32 {
    if selected { TEXT_ON_ACCENT } else { TEXT_DIM }
}

/// A selected row is filled edge to edge; hover fills the label only.
pub fn tree_row_bg(selected: bool, hovered: bool) -> Option<Color32> {
    if selected {
        Some(BG_SELECTED)
    } else if hovered {
        Some(BG_HOVER)
    } else {
        None
    }
}

/// Tree caret button colour: muted text colour, primary text colour on hover.
pub fn tree_caret_fg(hovered: bool) -> Color32 {
    if hovered { TEXT } else { TEXT_MUTED }
}

/// Folder count: 10px, muted text colour.
pub fn folder_count_font() -> egui::FontId {
    egui::FontId::proportional(10.0)
}

/// Flat-view year heading and sidebar title: 11px, muted text colour.
pub fn small_heading_font() -> egui::FontId {
    egui::FontId::proportional(11.0)
}

/// Sidebar view button: muted, primary text colour on hover background, selected background when active.
pub fn sidebar_view_btn_colors(active: bool, hovered: bool) -> (Option<Color32>, Color32) {
    if active {
        (Some(BG_SELECTED), TEXT_ON_ACCENT)
    } else if hovered {
        (Some(BG_HOVER), TEXT)
    } else {
        (None, TEXT_MUTED)
    }
}

/// Thumbnail frame: cell background square, 1px border colour, 3px radius. Selected: accent
/// border plus a 2px accent outline. Hover: a 2px light accent outline.
pub fn paint_thumb_img_wrap(painter: &egui::Painter, rect: egui::Rect, selected: bool, hovered: bool) {
    let radius = egui::CornerRadius::same(3);
    painter.rect_filled(rect, radius, BG_CELL);
    if hovered || selected {
        let colour = if selected { ACCENT } else { ACCENT_LIGHT };
        painter.rect_stroke(rect.expand(1.0), radius, Stroke::new(2.0, colour), egui::StrokeKind::Middle);
    }
    painter.rect_stroke(rect, radius, Stroke::new(1.0, if selected { ACCENT } else { BORDER }), egui::StrokeKind::Inside);
}

/// Star badge: 13px star, 4px from the bottom right, with a dark shadow.
pub fn paint_thumb_star_badge(painter: &egui::Painter, wrap: egui::Rect) {
    let font = egui::FontId::proportional(13.0);
    let at = wrap.right_bottom() - egui::vec2(4.0, 4.0);
    painter.text(at + egui::vec2(0.0, 1.0), egui::Align2::RIGHT_BOTTOM, "\u{2605}", font.clone(), Color32::from_black_alpha(200));
    painter.text(at, egui::Align2::RIGHT_BOTTOM, "\u{2605}", font, STAR);
}

/// Hidden badge: an eye with a slash, 14px, 4px from the top left.
pub fn paint_thumb_hidden_badge(painter: &egui::Painter, wrap: egui::Rect) {
    let c = wrap.left_top() + egui::vec2(4.0 + 7.0, 4.0 + 7.0);
    let shade = Stroke::new(3.0, Color32::from_black_alpha(160));
    let line = Stroke::new(1.5, Color32::from_rgb(0xe8, 0xe8, 0xe8));
    let eye = |centre: egui::Pos2, k: f32| -> Vec<egui::Pos2> { (0..=16).map(|i| {
        let t = i as f32 / 16.0 * 2.0 - 1.0;
        centre + egui::vec2(t * 6.0 * k, -(1.0 - t * t) * 3.5 * k)
    }).collect() };
    let lower = |centre: egui::Pos2| -> Vec<egui::Pos2> { eye(centre, 1.0).into_iter().map(|p| egui::pos2(p.x, 2.0 * centre.y - p.y)).collect() };
    for stroke in [shade, line] {
        painter.line(eye(c, 1.0), stroke);
        painter.line(lower(c), stroke);
        painter.line_segment([c + egui::vec2(-6.5, -6.0), c + egui::vec2(6.5, 6.0)], stroke);
    }
}

/// Unsupported thumbnail: a red-tinted frame with the warning icon and its label.
pub fn paint_unsupported_cell(painter: &egui::Painter, wrap: egui::Rect, hovered: bool) {
    let radius = egui::CornerRadius::same(3);
    painter.rect_filled(wrap, radius, Color32::from_rgba_unmultiplied(244, 71, 71, 15));
    if hovered {
        painter.rect_stroke(wrap.expand(1.0), radius, Stroke::new(2.0, ACCENT_LIGHT), egui::StrokeKind::Middle);
    }
    painter.rect_stroke(wrap, radius, Stroke::new(1.0, Color32::from_rgba_unmultiplied(244, 71, 71, 89)), egui::StrokeKind::Inside);
    // Placeholder: icon (24px) and label (10px) in a column, 4px apart, centred.
    let c = wrap.center();
    paint_warning_icon(painter, c + egui::vec2(0.0, -8.0), 24.0, WARNING);
    painter.text(c + egui::vec2(0.0, 14.0), egui::Align2::CENTER_CENTER, "UNSUPPORTED", egui::FontId::proportional(10.0), WARNING);
}

/// The warning sign (U+26A0): a triangle with an exclamation mark, `size` wide.
pub fn paint_warning_icon(painter: &egui::Painter, centre: egui::Pos2, size: f32, colour: Color32) {
    let h = size * 0.86;
    let (top, left, right) = (centre + egui::vec2(0.0, -h / 2.0), centre + egui::vec2(-size / 2.0, h / 2.0), centre + egui::vec2(size / 2.0, h / 2.0));
    painter.add(egui::Shape::convex_polygon(vec![top, right, left], colour, Stroke::NONE));
    let mark = Color32::from_rgb(0x1e, 0x1e, 0x1e);
    let k = size / 24.0;
    painter.line_segment([centre + egui::vec2(0.0, -4.5 * k), centre + egui::vec2(0.0, 2.5 * k)], Stroke::new(2.0 * k, mark));
    painter.circle_filled(centre + egui::vec2(0.0, 6.0 * k), 1.2 * k, mark);
}

/// The hourglass (U+231B) that stands in for a thumbnail that has not arrived: 24px at 40%.
pub fn paint_hourglass(painter: &egui::Painter, centre: egui::Pos2) {
    let colour = TEXT.gamma_multiply(0.4);
    let (w, h) = (13.0, 20.0);
    let stroke = Stroke::new(1.6, colour);
    let (l, r, t, b) = (centre.x - w / 2.0, centre.x + w / 2.0, centre.y - h / 2.0, centre.y + h / 2.0);
    painter.line_segment([egui::pos2(l - 1.5, t), egui::pos2(r + 1.5, t)], stroke);
    painter.line_segment([egui::pos2(l - 1.5, b), egui::pos2(r + 1.5, b)], stroke);
    // Two bulbs meeting at the neck.
    painter.line(vec![egui::pos2(l, t), egui::pos2(centre.x, centre.y), egui::pos2(l, b)], stroke);
    painter.line(vec![egui::pos2(r, t), egui::pos2(centre.x, centre.y), egui::pos2(r, b)], stroke);
    // Sand: a heap in the lower bulb.
    painter.add(egui::Shape::convex_polygon(vec![egui::pos2(centre.x - 3.5, b - 0.8), egui::pos2(centre.x + 3.5, b - 0.8), egui::pos2(centre.x, b - 6.0)], colour, Stroke::NONE));
}

/// The play glyph over a video's thumbnail: a dark disc with a white
/// triangle, centred on the picture and sized to it so it reads at every
/// thumbnail size.
pub fn paint_video_play(painter: &egui::Painter, picture: egui::Rect) {
    let d = (picture.width().min(picture.height()) * 0.3).clamp(18.0, 48.0);
    let c = picture.center();
    painter.circle(c, d / 2.0, Color32::from_black_alpha(150), Stroke::new(1.5, Color32::from_white_alpha(220)));
    // The triangle's centroid sits a little right of the disc's centre, so it looks centred.
    let (w, h) = (d * 0.36, d * 0.42);
    let left = c.x - w * 0.38;
    let points = vec![egui::pos2(left, c.y - h / 2.0), egui::pos2(left + w, c.y), egui::pos2(left, c.y + h / 2.0)];
    painter.add(egui::Shape::convex_polygon(points, Color32::WHITE, Stroke::NONE));
}

/// A video's length in the bottom left corner of its cell: "0:42", "12:05",
/// "1:02:03", white on a dark pill.
pub fn paint_video_duration(painter: &egui::Painter, wrap: egui::Rect, ms: i64) {
    let font = egui::FontId::proportional(11.0);
    let galley = painter.layout_no_wrap(format_duration(ms), font, Color32::WHITE);
    let pill = egui::Rect::from_min_size(egui::pos2(wrap.left() + 4.0, wrap.bottom() - 4.0 - galley.size().y - 2.0), galley.size() + egui::vec2(8.0, 2.0));
    painter.rect_filled(pill, 3.0, Color32::from_black_alpha(170));
    painter.galley(pill.min + egui::vec2(4.0, 1.0), galley, Color32::WHITE);
}

/// "m:ss", or "h:mm:ss" from an hour up. Rounded to the nearest second, so a
/// 400 ms clip says "0:00" rather than nothing.
pub fn format_duration(ms: i64) -> String {
    let s = (ms.max(0) + 500) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// How big the location pin badge is, and where the three corner badges of a cell sit.
const LOCATION_PIN: f32 = 12.0;
const STAR_BADGE: f32 = 13.0;
const HIDDEN_BADGE: f32 = 14.0;

/// The rectangles of a cell's corner badges, for drawing and for the tooltip that names them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Badges {
    pub hidden: Option<egui::Rect>,
    pub star: Option<egui::Rect>,
    pub pin: Option<egui::Rect>,
}

pub fn badge_rects(wrap: egui::Rect, hidden: bool, starred: bool, located: bool) -> Badges {
    let at = |right_from: f32, size: f32| egui::Rect::from_min_size(egui::pos2(wrap.right() - right_from - size, wrap.bottom() - 4.0 - size), egui::vec2(size, size));
    Badges {
        hidden: hidden.then(|| egui::Rect::from_min_size(wrap.left_top() + egui::vec2(4.0, 4.0), egui::vec2(HIDDEN_BADGE, HIDDEN_BADGE))),
        star: starred.then(|| at(4.0, STAR_BADGE)),
        // With a star badge present, the location badge sits 20px from the right instead of 4px.
        pin: located.then(|| at(if starred { 20.0 } else { 4.0 }, LOCATION_PIN)),
    }
}

/// The hover text of a photo cell: the file name (`title`), or what the badge under the pointer
/// is called. An unsupported file says so instead of its name.
pub fn cell_tooltip(name: &str, unsupported: bool, badges: &Badges, pointer: Option<egui::Pos2>) -> String {
    if let Some(p) = pointer {
        for (rect, text) in [(badges.hidden, "Hidden"), (badges.star, "Starred"), (badges.pin, "Has location")] {
            if rect.is_some_and(|r| r.contains(p)) {
                return text.to_owned();
            }
        }
    }
    if unsupported { "Unsupported format".to_owned() } else { name.to_owned() }
}

/// Location badge: Material's location pin, 12px, light grey with a dark shadow.
pub fn paint_thumb_location_badge(painter: &egui::Painter, rect: egui::Rect) {
    // The viewBox is 24 wide; the head is a circle of radius 7 at (12, 9) and the tip at (12, 22).
    let k = rect.width() / 24.0;
    let at = |x: f32, y: f32| rect.min + egui::vec2(x * k, y * k);
    let (head, r, tip) = (at(12.0, 9.0), 7.0 * k, at(12.0, 22.0));
    let shape = |grow: f32| -> Vec<egui::Pos2> {
        // The arc runs round the far side of the head; the tangents from the tip close it.
        let half = (r / (tip.y - head.y)).acos();
        let mut pts = vec![egui::pos2(tip.x, tip.y + grow)];
        for i in 0..=18 {
            let a = half + (std::f32::consts::TAU - 2.0 * half) * i as f32 / 18.0;
            pts.push(head + egui::vec2(-a.sin(), a.cos()) * (r + grow));
        }
        pts
    };
    painter.add(egui::Shape::convex_polygon(shape(1.2 * k), Color32::from_black_alpha(110), Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(shape(0.0), Color32::from_rgb(0xe8, 0xe8, 0xe8), Stroke::NONE));
    painter.circle_filled(head, 2.5 * k, Color32::from_black_alpha(190));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_durations_read_as_a_clock() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(400), "0:00");
        assert_eq!(format_duration(42_499), "0:42");
        assert_eq!(format_duration(42_500), "0:43");
        assert_eq!(format_duration(725_000), "12:05");
        assert_eq!(format_duration(3_723_000), "1:02:03");
    }

    #[test]
    fn hint_and_weak_text_are_the_muted_colour_not_the_body_colour() {
        let v = visuals();
        assert_eq!(v.weak_text_color(), TEXT_MUTED);
        assert_eq!(v.text_color(), TEXT);
        assert_ne!(v.weak_text_color(), v.text_color());
    }

    #[test]
    fn corner_badges_sit_in_their_corners() {
        let wrap = egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(176.0, 176.0));
        let b = badge_rects(wrap, true, true, true);
        assert_eq!(b.hidden.unwrap().min, egui::pos2(104.0, 204.0));
        assert_eq!(b.star.unwrap().max, egui::pos2(272.0, 372.0));
        // The pin moves 16px left of its usual place when a star takes the corner.
        let alone = badge_rects(wrap, false, false, true).pin.unwrap();
        let beside = b.pin.unwrap();
        assert_eq!(alone.max.x - beside.max.x, 16.0);
        assert_eq!(badge_rects(wrap, false, false, false), Badges { hidden: None, star: None, pin: None });
    }

    #[test]
    fn the_tooltip_names_the_badge_under_the_pointer_else_the_file() {
        let wrap = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(176.0, 176.0));
        let b = badge_rects(wrap, true, true, true);
        let over = |r: egui::Rect| Some(r.center());
        assert_eq!(cell_tooltip("a.jpg", false, &b, None), "a.jpg");
        assert_eq!(cell_tooltip("a.jpg", false, &b, Some(egui::pos2(90.0, 90.0))), "a.jpg");
        assert_eq!(cell_tooltip("a.jpg", false, &b, over(b.hidden.unwrap())), "Hidden");
        assert_eq!(cell_tooltip("a.jpg", false, &b, over(b.star.unwrap())), "Starred");
        assert_eq!(cell_tooltip("a.jpg", false, &b, over(b.pin.unwrap())), "Has location");
        let none = badge_rects(wrap, false, false, false);
        assert_eq!(cell_tooltip("raw.cr2", true, &none, Some(egui::pos2(90.0, 90.0))), "Unsupported format");
    }
}
