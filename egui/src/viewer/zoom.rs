//! Photo zoom and pan arithmetic.
//!
//! The photo is laid out at its fitted size, centred in the image area (the
//! "wrap"). Zoom scales it about the wrap's top left corner and `pan` moves it,
//! so the photo's top left lands at `wrap.min + pan` and its size is `fit * zoom`.
//! Zoomed content spills past the wrap into the whole image area, and pan is
//! clamped against that area.

use eframe::egui::{Rect, Vec2};

pub const ZOOM_MIN: f32 = 1.0;
pub const ZOOM_MAX: f32 = 8.0;

/// Keyboard zoom step (Up and Down).
pub const KEY_STEP: f32 = 1.25;

/// Size of the photo at zoom 1: its natural size in points, shrunk to fit the
/// area, never enlarged.
pub fn fit_size(natural: Vec2, area: Vec2) -> Vec2 {
    if natural.x <= 0.0 || natural.y <= 0.0 {
        return Vec2::ZERO;
    }
    let scale = (area.x / natural.x).min(area.y / natural.y).min(1.0);
    natural * scale.max(0.0)
}

/// Size of the photo scaled, up or down, until its width or its height meets the
/// area's: the slideshow's fit.
pub fn fit_size_upscaled(natural: Vec2, area: Vec2) -> Vec2 {
    if natural.x <= 0.0 || natural.y <= 0.0 {
        return Vec2::ZERO;
    }
    let scale = (area.x / natural.x).min(area.y / natural.y);
    natural * scale.max(0.0)
}

/// The wrap: the fitted photo centred in an area of size `area`, in area coordinates.
pub fn wrap_rect(fit: Vec2, area: Vec2) -> Rect {
    Rect::from_min_size(((area - fit) * 0.5).to_pos2(), fit)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ZoomPan {
    pub zoom: f32,
    pub pan: Vec2,
}

impl Default for ZoomPan {
    fn default() -> Self {
        ZoomPan { zoom: ZOOM_MIN, pan: Vec2::ZERO }
    }
}

/// One axis of `clampPanToBounds`: content smaller than the area stays centred,
/// larger content keeps its edges at or past the area's.
fn clamp_axis(value: f32, size: f32, area: f32, offset: f32, zoom: f32) -> f32 {
    let scaled = size * zoom;
    if scaled <= area {
        (area - scaled) / 2.0 - offset
    } else {
        value.clamp(area - scaled - offset, -offset)
    }
}

impl ZoomPan {
    pub fn is_zoomed(&self) -> bool {
        self.zoom > ZOOM_MIN
    }

    pub fn reset(&mut self) {
        *self = ZoomPan::default();
    }

    /// `pan` limited so the photo at `zoom` stays inside `area` (the wrap is in area coordinates).
    pub fn clamp_pan(pan: Vec2, zoom: f32, wrap: Rect, area: Vec2) -> Vec2 {
        if wrap.width() <= 0.0 || wrap.height() <= 0.0 {
            return Vec2::ZERO;
        }
        Vec2::new(
            clamp_axis(pan.x, wrap.width(), area.x, wrap.min.x, zoom),
            clamp_axis(pan.y, wrap.height(), area.y, wrap.min.y, zoom),
        )
    }

    /// Multiply the zoom by `factor`, keeping the photo point under `p` (relative
    /// to the wrap's top left) where it is on screen.
    pub fn zoom_toward(&mut self, factor: f32, p: Vec2, wrap: Rect, area: Vec2) {
        let new_zoom = (self.zoom * factor).clamp(ZOOM_MIN, ZOOM_MAX);
        if new_zoom == self.zoom {
            return;
        }
        let ratio = new_zoom / self.zoom;
        self.pan = if new_zoom == ZOOM_MIN { Vec2::ZERO } else { Self::clamp_pan(p - (p - self.pan) * ratio, new_zoom, wrap, area) };
        self.zoom = new_zoom;
    }

    /// Move the photo by `delta` points (drag or wheel), within bounds.
    pub fn pan_by(&mut self, delta: Vec2, wrap: Rect, area: Vec2) {
        self.pan = Self::clamp_pan(self.pan + delta, self.zoom, wrap, area);
    }

    /// Where the photo is drawn, in area coordinates.
    pub fn photo_rect(&self, wrap: Rect) -> Rect {
        Rect::from_min_size(wrap.min + self.pan, wrap.size() * self.zoom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::vec2;

    const AREA: Vec2 = vec2(1000.0, 800.0);

    fn wrap_for(natural: Vec2) -> Rect {
        wrap_rect(fit_size(natural, AREA), AREA)
    }

    #[test]
    fn fit_shrinks_but_never_enlarges() {
        assert_eq!(fit_size(vec2(500.0, 400.0), AREA), vec2(500.0, 400.0));
        assert_eq!(fit_size(vec2(2000.0, 800.0), AREA), vec2(1000.0, 400.0));
        assert_eq!(fit_size(vec2(800.0, 1600.0), AREA), vec2(400.0, 800.0));
        assert_eq!(fit_size(vec2(0.0, 0.0), AREA), Vec2::ZERO);
    }

    #[test]
    fn the_slideshow_fit_enlarges_to_the_nearer_edge() {
        assert_eq!(fit_size_upscaled(vec2(500.0, 200.0), AREA), vec2(1000.0, 400.0));
        assert_eq!(fit_size_upscaled(vec2(300.0, 600.0), AREA), vec2(400.0, 800.0));
        assert_eq!(fit_size_upscaled(vec2(2000.0, 800.0), AREA), vec2(1000.0, 400.0));
        assert_eq!(fit_size_upscaled(vec2(0.0, 0.0), AREA), Vec2::ZERO);
    }

    #[test]
    fn wrap_is_centred() {
        let w = wrap_for(vec2(500.0, 400.0));
        assert_eq!(w.min.to_vec2(), vec2(250.0, 200.0));
        assert_eq!(w.size(), vec2(500.0, 400.0));
    }

    #[test]
    fn zoom_is_limited_and_reset_at_the_minimum() {
        let w = wrap_for(vec2(1000.0, 800.0));
        let mut z = ZoomPan::default();
        z.zoom_toward(1.0 / KEY_STEP, w.size() / 2.0, w, AREA);
        assert_eq!(z, ZoomPan::default());
        for _ in 0..40 {
            z.zoom_toward(KEY_STEP, w.size() / 2.0, w, AREA);
        }
        assert_eq!(z.zoom, ZOOM_MAX);
        z.pan = vec2(-300.0, -200.0);
        for _ in 0..40 {
            z.zoom_toward(1.0 / KEY_STEP, w.size() / 2.0, w, AREA);
        }
        assert_eq!(z, ZoomPan::default());
    }

    #[test]
    fn zoom_toward_keeps_the_point_under_the_pointer() {
        // A photo smaller than the area, zoomed about a point away from the centre.
        let w = wrap_for(vec2(400.0, 300.0));
        let mut z = ZoomPan::default();
        let p = vec2(100.0, 60.0);
        let before = z.photo_rect(w).min.to_vec2() + p * z.zoom;
        z.zoom_toward(2.0, p, w, AREA);
        // 400x300 at 2x is 800x600, still inside the area, so it is simply centred.
        assert_eq!(z.photo_rect(w).center(), (AREA * 0.5).to_pos2());
        assert_ne!(before, z.photo_rect(w).min.to_vec2() + p * z.zoom);

        // A photo that fills the area: the point stays put unless the clamp bites.
        let w = wrap_for(vec2(1000.0, 800.0));
        let mut z = ZoomPan::default();
        let p = vec2(500.0, 400.0);
        z.zoom_toward(2.0, p, w, AREA);
        let screen = z.photo_rect(w).min.to_vec2() + p * z.zoom;
        assert!((screen - (w.min.to_vec2() + p)).length() < 1e-3);
    }

    #[test]
    fn pan_cannot_leave_the_area() {
        let w = wrap_for(vec2(1000.0, 800.0));
        let mut z = ZoomPan::default();
        z.zoom_toward(2.0, w.size() / 2.0, w, AREA);
        z.pan_by(vec2(5000.0, 5000.0), w, AREA);
        assert_eq!(z.pan, vec2(0.0, 0.0));
        z.pan_by(vec2(-5000.0, -5000.0), w, AREA);
        assert_eq!(z.pan, vec2(-1000.0, -800.0));
        // Photo edges end exactly at the area edges.
        let r = z.photo_rect(w);
        assert_eq!(r.max.to_vec2(), AREA);
    }

    #[test]
    fn a_zoomed_photo_still_smaller_than_the_area_stays_centred() {
        let w = wrap_for(vec2(300.0, 200.0));
        let mut z = ZoomPan::default();
        z.zoom_toward(2.0, vec2(10.0, 10.0), w, AREA);
        z.pan_by(vec2(80.0, -40.0), w, AREA);
        assert_eq!(z.photo_rect(w).center(), (AREA * 0.5).to_pos2());
    }
}
