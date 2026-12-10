//! The edit tools' arithmetic: crop presets and
//! aspect-locked resizing, the straighten preview's scale, the retouch brush's
//! size and the text outline colour. No drawing here, so it can be tested.

/// Normalised crop rect, the shape `crop_file` takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CropRect {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

impl CropRect {
    pub const DEFAULT: CropRect = CropRect { l: 0.1, t: 0.1, r: 0.9, b: 0.9 };

    pub fn width(&self) -> f32 {
        self.r - self.l
    }

    pub fn height(&self) -> f32 {
        self.b - self.t
    }
}

/// `CROP_MIN_SIZE`.
pub const CROP_MIN_SIZE: f32 = 0.03;

/// Which part of the crop rect a drag holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragMode {
    Move,
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

impl DragMode {
    fn has_e(self) -> bool {
        matches!(self, DragMode::E | DragMode::NE | DragMode::SE)
    }
    fn has_w(self) -> bool {
        matches!(self, DragMode::W | DragMode::NW | DragMode::SW)
    }
    fn has_n(self) -> bool {
        matches!(self, DragMode::N | DragMode::NE | DragMode::NW)
    }
    fn has_s(self) -> bool {
        matches!(self, DragMode::S | DragMode::SE | DragMode::SW)
    }
}

/// `min(max(v, min), max)`, which does not panic when `min > max`.
pub fn clamp(v: f32, min: f32, max: f32) -> f32 {
    v.max(min).min(max)
}

/// Picasa's crop dropdown. The ratio is landscape width / height; `None` for
/// the two presets that are not a fixed number.
pub const CROP_PRESETS: [(&str, &str, Option<f32>); 13] = [
    ("manual", "Manual", None),
    ("current", "Current ratio", None),
    ("5x8", "5x8", Some(8.0 / 5.0)),
    ("9x13", "9x13", Some(13.0 / 9.0)),
    ("10x15", "10x15", Some(15.0 / 10.0)),
    ("13x18", "13x18", Some(18.0 / 13.0)),
    ("20x25", "20x25", Some(25.0 / 20.0)),
    ("a4", "A4", Some(297.0 / 210.0)),
    ("square", "Square", Some(1.0)),
    ("4:3", "4:3", Some(4.0 / 3.0)),
    ("16:10", "16:10", Some(16.0 / 10.0)),
    ("16:9", "16:9", Some(16.0 / 9.0)),
    ("5:3", "5:3", Some(5.0 / 3.0)),
];

/// Pixel aspect (w / h) a preset asks for on an image of `image_aspect`, or
/// `None` for Manual and unknown ids. `rotate` flips to portrait.
pub fn preset_aspect(id: &str, rotate: bool, image_aspect: Option<f32>) -> Option<f32> {
    let (_, _, ratio) = CROP_PRESETS.iter().find(|p| p.0 == id)?;
    if id == "manual" {
        return None;
    }
    let base = if id == "current" { image_aspect } else { *ratio }?;
    if base <= 0.0 {
        return None;
    }
    Some(if rotate { 1.0 / base } else { base })
}

/// Largest rect of normalised aspect `na` (w / h in normalised units) that fits
/// inside `rect`, centred on the rect's centre.
pub fn fit_rect_to_aspect(rect: CropRect, na: f32) -> CropRect {
    let cw = rect.width();
    let ch = rect.height();
    let mut w = cw;
    let mut h = w / na;
    if h > ch {
        h = ch;
        w = h * na;
    }
    let cx = (rect.l + rect.r) / 2.0;
    let cy = (rect.t + rect.b) / 2.0;
    CropRect { l: cx - w / 2.0, t: cy - h / 2.0, r: cx + w / 2.0, b: cy + h / 2.0 }
}

/// Aspect-locked resize of `start` by a drag of (dx, dy) normalised units on
/// the handle `mode`. The opposite corner or edge stays fixed; an edge drag
/// grows the perpendicular axis about the rect's centre.
pub fn resize_with_aspect(start: CropRect, mode: DragMode, dx: f32, dy: f32, na: f32) -> CropRect {
    let CropRect { l, t, r, b } = start;
    let (has_e, has_w, has_n, has_s) = (mode.has_e(), mode.has_w(), mode.has_n(), mode.has_s());
    let horiz = has_e || has_w;
    let vert = has_n || has_s;
    let mut w = if has_e {
        r + dx - l
    } else if has_w {
        r - (l + dx)
    } else {
        r - l
    };
    let mut h = if has_s {
        b + dy - t
    } else if has_n {
        b - (t + dy)
    } else {
        b - t
    };
    if horiz && vert {
        w = w.max(h * na);
    } else if horiz {
        w = w.max(0.0);
    } else {
        h = h.max(0.0);
    }
    if horiz {
        h = w / na;
    } else {
        w = h * na;
    }
    let min_w = CROP_MIN_SIZE.max(CROP_MIN_SIZE * na);
    if w < min_w {
        w = min_w;
        h = w / na;
    }
    let cx = (l + r) / 2.0;
    let cy = (t + b) / 2.0;
    let max_w = if has_e {
        1.0 - l
    } else if has_w {
        r
    } else {
        2.0 * cx.min(1.0 - cx)
    };
    let max_h = if has_s {
        1.0 - t
    } else if has_n {
        b
    } else {
        2.0 * cy.min(1.0 - cy)
    };
    let scale = 1.0f32.min(max_w / w).min(max_h / h);
    w *= scale;
    h *= scale;
    let x = if has_e {
        l
    } else if has_w {
        r - w
    } else {
        cx - w / 2.0
    };
    let y = if has_s {
        t
    } else if has_n {
        b - h
    } else {
        cy - h / 2.0
    };
    CropRect { l: x, t: y, r: x + w, b: y + h }
}

/// The crop rect after dragging `mode` by (`dx`, `dy`) normalised units from
/// `start` (CropOverlay's `onMove`). `aspect` is the preset's normalised w / h
/// (pixel aspect divided by the image's), `None` for a freeform drag.
pub fn drag_crop(start: CropRect, mode: DragMode, dx: f32, dy: f32, aspect: Option<f32>) -> CropRect {
    let CropRect { l, t, r, b } = start;
    if mode == DragMode::Move {
        let w = r - l;
        let h = b - t;
        let nl = clamp(l + dx, 0.0, 1.0 - w);
        let nt = clamp(t + dy, 0.0, 1.0 - h);
        return CropRect { l: nl, t: nt, r: nl + w, b: nt + h };
    }
    if let Some(na) = aspect {
        return resize_with_aspect(start, mode, dx, dy, na);
    }
    let mut next = start;
    if mode.has_w() {
        next.l = clamp(l + dx, 0.0, r - CROP_MIN_SIZE);
    }
    if mode.has_e() {
        next.r = clamp(r + dx, l + CROP_MIN_SIZE, 1.0);
    }
    if mode.has_n() {
        next.t = clamp(t + dy, 0.0, b - CROP_MIN_SIZE);
    }
    if mode.has_s() {
        next.b = clamp(b + dy, t + CROP_MIN_SIZE, 1.0);
    }
    next
}

/// Scale the straighten preview needs so a rotated photo still fills its frame
/// (`straightenPreviewStyle`). Only the aspect of `w` to `h` matters.
pub fn straighten_scale(angle: f32, w: f32, h: f32) -> f32 {
    if angle == 0.0 || w <= 0.0 || h <= 0.0 {
        return 1.0;
    }
    let theta = angle.abs().to_radians();
    let (sin_a, cos_a) = theta.sin_cos();
    let s = (w / (w * cos_a + h * sin_a)).min(h / (w * sin_a + h * cos_a));
    1.0 / s
}

/// Retouch brush radius limits.
pub const RETOUCH_R_MIN: f32 = 0.01;
pub const RETOUCH_R_MAX: f32 = 0.15;

/// Width and height, as fractions of the photo's, of the circle for a brush
/// radius `r` (a fraction of the long edge) on a photo of `aspect` (w / h).
pub fn brush_box(r: f32, aspect: f32) -> (f32, f32) {
    (2.0 * r * 1.0f32.max(1.0 / aspect), 2.0 * r * 1.0f32.max(aspect))
}

/// Text size limits (fractions of the photo's height).
pub const TEXT_SIZE_MIN: f32 = 0.02;
pub const TEXT_SIZE_MAX: f32 = 0.3;

/// Outline colour for a text colour: black round light text, white round dark.
pub fn outline_for(c: [u8; 3]) -> [u8; 3] {
    let lum = 0.2126 * f32::from(c[0]) + 0.7152 * f32::from(c[1]) + 0.0722 * f32::from(c[2]);
    if lum > 128.0 {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    fn rect(l: f32, t: f32, r: f32, b: f32) -> CropRect {
        CropRect { l, t, r, b }
    }

    #[test]
    fn manual_and_unknown_presets_have_no_aspect() {
        assert_eq!(preset_aspect("manual", false, Some(1.5)), None);
        assert_eq!(preset_aspect("nope", false, Some(1.5)), None);
        assert_eq!(preset_aspect("current", false, None), None);
    }

    #[test]
    fn presets_are_landscape_and_rotate_flips_them() {
        assert!(close(preset_aspect("10x15", false, None).unwrap(), 1.5));
        assert!(close(preset_aspect("10x15", true, None).unwrap(), 1.0 / 1.5));
        assert!(close(preset_aspect("square", true, None).unwrap(), 1.0));
        assert!(close(preset_aspect("current", false, Some(4.0 / 3.0)).unwrap(), 4.0 / 3.0));
        assert!(close(preset_aspect("current", true, Some(4.0 / 3.0)).unwrap(), 0.75));
        assert!(close(preset_aspect("a4", false, None).unwrap(), 297.0 / 210.0));
    }

    #[test]
    fn every_listed_preset_but_the_two_open_ones_has_a_ratio() {
        for (id, _, ratio) in CROP_PRESETS {
            assert_eq!(ratio.is_none(), id == "manual" || id == "current", "{id}");
        }
    }

    #[test]
    fn fitting_a_wide_aspect_keeps_the_width_and_centres() {
        let out = fit_rect_to_aspect(rect(0.1, 0.1, 0.9, 0.9), 2.0);
        assert!(close(out.width(), 0.8) && close(out.height(), 0.4));
        assert!(close((out.l + out.r) / 2.0, 0.5) && close((out.t + out.b) / 2.0, 0.5));
    }

    #[test]
    fn fitting_a_tall_aspect_keeps_the_height() {
        let out = fit_rect_to_aspect(rect(0.0, 0.0, 1.0, 0.5), 0.5);
        assert!(close(out.height(), 0.5) && close(out.width(), 0.25));
        assert!(close(out.l, 0.375));
    }

    #[test]
    fn freeform_corner_drag_moves_two_edges_and_clamps() {
        let s = rect(0.2, 0.2, 0.6, 0.6);
        let out = drag_crop(s, DragMode::SE, 0.1, -0.1, None);
        assert!(close(out.r, 0.7) && close(out.b, 0.5) && close(out.l, 0.2) && close(out.t, 0.2));
        // Past the image edge.
        let out = drag_crop(s, DragMode::SE, 2.0, 2.0, None);
        assert_eq!(out, rect(0.2, 0.2, 1.0, 1.0));
        // Past the opposite edge: stops at the minimum size.
        let out = drag_crop(s, DragMode::W, 5.0, 0.0, None);
        assert!(close(out.l, 0.6 - CROP_MIN_SIZE));
        let out = drag_crop(s, DragMode::N, -5.0, -5.0, None);
        assert!(close(out.t, 0.0) && close(out.b, 0.6));
    }

    #[test]
    fn moving_keeps_the_size_and_stays_inside() {
        let s = rect(0.2, 0.2, 0.6, 0.5);
        let out = drag_crop(s, DragMode::Move, 0.1, 0.1, None);
        assert!(close(out.l, 0.3) && close(out.width(), 0.4) && close(out.height(), 0.3));
        let out = drag_crop(s, DragMode::Move, 5.0, -5.0, None);
        assert!(close(out.r, 1.0) && close(out.t, 0.0) && close(out.height(), 0.3));
    }

    #[test]
    fn locked_corner_drag_keeps_the_ratio_and_the_far_corner() {
        let s = rect(0.2, 0.2, 0.6, 0.4);
        let na = 2.0;
        let out = resize_with_aspect(s, DragMode::SE, 0.2, 0.0, na);
        assert!(close(out.l, 0.2) && close(out.t, 0.2));
        assert!(close(out.width() / out.height(), na));
        assert!(out.width() > s.width());
    }

    #[test]
    fn locked_north_west_drag_keeps_the_south_east_corner() {
        let s = rect(0.3, 0.3, 0.7, 0.7);
        let out = resize_with_aspect(s, DragMode::NW, -0.1, -0.1, 1.0);
        assert!(close(out.r, 0.7) && close(out.b, 0.7));
        assert!(close(out.width(), out.height()));
        assert!(out.l < 0.3);
    }

    #[test]
    fn locked_edge_drag_grows_the_other_axis_about_the_centre() {
        let s = rect(0.3, 0.3, 0.5, 0.5);
        let out = resize_with_aspect(s, DragMode::E, 0.2, 0.0, 1.0);
        assert!(close(out.l, 0.3) && close(out.width(), 0.4) && close(out.height(), 0.4));
        assert!(close((out.t + out.b) / 2.0, 0.4));
    }

    #[test]
    fn locked_resize_never_leaves_the_image_or_the_minimum() {
        let s = rect(0.2, 0.2, 0.8, 0.8);
        let out = resize_with_aspect(s, DragMode::SE, 5.0, 5.0, 1.5);
        assert!(out.r <= 1.0 + 1e-5 && out.b <= 1.0 + 1e-5);
        assert!(close(out.width() / out.height(), 1.5));
        let out = resize_with_aspect(s, DragMode::SE, -5.0, -5.0, 1.0);
        assert!(close(out.width(), CROP_MIN_SIZE));
    }

    #[test]
    fn straightening_scales_up_and_is_symmetric() {
        assert_eq!(straighten_scale(0.0, 400.0, 300.0), 1.0);
        let up = straighten_scale(5.0, 400.0, 300.0);
        assert!(up > 1.0);
        assert!(close(up, straighten_scale(-5.0, 400.0, 300.0)));
        assert!(straighten_scale(10.0, 400.0, 300.0) > up);
        // Only the aspect counts.
        assert!(close(straighten_scale(7.0, 400.0, 300.0), straighten_scale(7.0, 800.0, 600.0)));
        // A square at 15 degrees: 1 / (cos + sin).
        let t = 15.0f32.to_radians();
        assert!(close(straighten_scale(15.0, 100.0, 100.0), t.cos() + t.sin()));
    }

    #[test]
    fn the_brush_is_a_circle_on_any_aspect() {
        // Landscape: the long edge is the width.
        let (w, h) = brush_box(0.05, 2.0);
        assert!(close(w, 0.1) && close(h, 0.2));
        assert!(close(w * 2.0, h * 1.0));
        // Portrait: the long edge is the height.
        let (w, h) = brush_box(0.05, 0.5);
        assert!(close(w, 0.2) && close(h, 0.1));
        let (w, h) = brush_box(0.05, 1.0);
        assert!(close(w, 0.1) && close(h, 0.1));
    }

    #[test]
    fn outline_is_black_round_light_text_and_white_round_dark() {
        assert_eq!(outline_for([255, 255, 255]), [0, 0, 0]);
        assert_eq!(outline_for([0, 0, 0]), [255, 255, 255]);
        assert_eq!(outline_for([255, 160, 64]), [0, 0, 0]);
        assert_eq!(outline_for([20, 40, 200]), [255, 255, 255]);
    }
}
