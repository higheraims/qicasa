//! Effects mode: a grid of tiles from `list_effects`, and under it
//! the chosen effect's parameters with Remove, Cancel and Apply.
//!
//! Each tile is a quick approximation of the effect ("NOT the renderer"),
//! drawn from the photo's thumbnail. The same approximation is applied
//! here to a small copy of the photo, once per photo, on a worker thread.
//!
//! The centre of an effect that has one is set by pressing or dragging on the
//! photo (`centre_overlay` in `tools.rs`); a trailing effect's centre is kept
//! when it is re-applied, and a new one starts at the middle.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;

use eframe::egui;
use qicasa_core::api::edits::EffectInfo;
use qicasa_core::edits::EditOp;

use super::actions::EffectArgs;
use super::images::Key;

/// Tile image size in points; the texture is twice that.
pub const TILE_W: f32 = 76.0;
pub const TILE_H: f32 = 52.0;

/// `EFFECT_NO_STRENGTH`: these apply on one click, at full strength.
pub fn has_no_strength(name: &str) -> bool {
    matches!(name, "sepia" | "bw")
}

/// What `applyEffect` is called with when a tile with no parameters is clicked.
pub fn one_click_amount(info: &EffectInfo, active: bool) -> f32 {
    if active { info.neutral } else { 1.0 }
}

pub struct EffectsMode {
    pub list: Vec<EffectInfo>,
    pub selected: Option<&'static str>,
    pub amount: f32,
    pub color: [u8; 3],
    pub center: [f32; 2],
    pub radius: f32,
    /// The centre marker is being dragged.
    pub centre_drag: bool,
    tiles: HashMap<&'static str, egui::TextureHandle>,
    tiles_key: Option<Key>,
    tiles_rx: Option<mpsc::Receiver<Vec<(&'static str, egui::ColorImage)>>>,
}

impl EffectsMode {
    pub fn new() -> Self {
        let list = qicasa_core::api::edits::list_effects().unwrap_or_default();
        EffectsMode {
            list,
            selected: None,
            amount: 0.75,
            // `effectColor`'s initial value.
            color: [255, 160, 64],
            center: [0.5, 0.5],
            radius: 0.25,
            centre_drag: false,
            tiles: HashMap::new(),
            tiles_key: None,
            tiles_rx: None,
        }
    }

    pub fn tile(&self, name: &str) -> Option<&egui::TextureHandle> {
        self.tiles.get(name)
    }

    pub fn selected_info(&self) -> Option<&EffectInfo> {
        let name = self.selected?;
        self.list.iter().find(|e| e.name == name)
    }

    /// Select a tile that has parameters, and start and start
    /// the controls from the trailing op when it is this effect.
    pub fn select(&mut self, info: &EffectInfo, trailing: Option<&EditOp>) {
        self.selected = Some(info.name);
        let same = match trailing {
            Some(EditOp::Effect { name, amount, color, center, radius }) if name == info.name => Some((*amount, *color, *center, *radius)),
            _ => None,
        };
        self.amount = same.map_or(if info.neutral == 0.0 { 1.0 } else { 0.75 }, |s| s.0);
        if let Some(c) = same.and_then(|s| s.1) {
            self.color = c;
        }
        self.center = same.and_then(|s| s.2).unwrap_or([0.5, 0.5]);
        self.radius = same.and_then(|s| s.3).unwrap_or(if info.name == "graduated_tint" { 0.2 } else { 0.25 });
    }

    /// The arguments Apply sends for the selected effect.
    pub fn args(&self, info: &EffectInfo) -> EffectArgs {
        EffectArgs {
            name: info.name.to_owned(),
            amount: self.amount,
            color: info.uses_color.then_some(self.color),
            center: info.uses_center.then_some(self.center),
            radius: info.uses_radius.then_some(self.radius),
        }
    }

    /// Make the tile images for the render at `path` (`key` names it), unless
    /// they are already made or being made for it.
    pub fn ensure_tiles(&mut self, ctx: &egui::Context, key: &Key, path: Option<PathBuf>) {
        if self.tiles_key.as_ref() == Some(key) {
            return;
        }
        let Some(path) = path else { return };
        self.tiles_key = Some(key.clone());
        let names: Vec<&'static str> = self.list.iter().map(|e| e.name).collect();
        let (tx, rx) = mpsc::channel();
        self.tiles_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let img = match image::open(&path) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("[egui] effect tiles: cannot read {}: {e}", path.display());
                    return;
                }
            };
            let small = img.resize_to_fill((TILE_W * 2.0) as u32, (TILE_H * 2.0) as u32, image::imageops::FilterType::Triangle).to_rgb8();
            let tiles = names.into_iter().map(|n| (n, filtered(&small, n))).collect();
            let _ = tx.send(tiles);
            ctx.request_repaint();
        });
    }

    /// Upload tile images that have been made.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.tiles_rx else { return };
        if let Ok(tiles) = rx.try_recv() {
            for (name, image) in tiles {
                self.tiles.insert(name, ctx.load_texture(format!("fx-{name}"), image, egui::TextureOptions::LINEAR));
            }
            self.tiles_rx = None;
        }
    }
}

/// One filter function, with the meaning the CSS Filter Effects spec gives it.
#[derive(Clone, Copy)]
enum Css {
    Grayscale(f32),
    Sepia(f32),
    Saturate(f32),
    HueRotate(f32),
    Contrast(f32),
    Brightness(f32),
    /// Blur radius in points, as the spec's blur() gives it.
    Blur(f32),
}

/// The filter steps for an effect by name; effects it does not list are shown unfiltered.
fn css_for(name: &str) -> &'static [Css] {
    use Css::*;
    match name {
        "sharpen" => &[Contrast(1.2), Saturate(1.1)],
        "sepia" => &[Sepia(1.0)],
        "bw" => &[Grayscale(1.0)],
        "warmify" => &[Sepia(0.35), Saturate(1.4), HueRotate(-10.0)],
        "film_grain" => &[Contrast(1.1), Saturate(0.85)],
        "tint" => &[Sepia(1.0), HueRotate(160.0), Saturate(2.0)],
        "saturation" => &[Saturate(1.9)],
        "soft_focus" => &[Blur(1.5), Brightness(1.05)],
        "glow" => &[Blur(0.8), Brightness(1.2), Contrast(0.9)],
        "filtered_bw" => &[Grayscale(1.0), Contrast(1.25)],
        "focal_bw" => &[Grayscale(0.7), Contrast(1.1)],
        "graduated_tint" => &[Sepia(0.5), HueRotate(170.0), Saturate(1.6)],
        _ => &[],
    }
}

/// The 3x3 colour matrix a filter function stands for, as the CSS Filter Effects spec defines it.
fn matrix(f: Css) -> [[f32; 3]; 3] {
    match f {
        Css::Grayscale(a) => {
            let k = 1.0 - a;
            [
                [0.2126 + 0.7874 * k, 0.7152 - 0.7152 * k, 0.0722 - 0.0722 * k],
                [0.2126 - 0.2126 * k, 0.7152 + 0.2848 * k, 0.0722 - 0.0722 * k],
                [0.2126 - 0.2126 * k, 0.7152 - 0.7152 * k, 0.0722 + 0.9278 * k],
            ]
        }
        Css::Sepia(a) => {
            let k = 1.0 - a;
            [
                [0.393 + 0.607 * k, 0.769 - 0.769 * k, 0.189 - 0.189 * k],
                [0.349 - 0.349 * k, 0.686 + 0.314 * k, 0.168 - 0.168 * k],
                [0.272 - 0.272 * k, 0.534 - 0.534 * k, 0.131 + 0.869 * k],
            ]
        }
        Css::Saturate(s) => [
            [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s],
            [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s],
            [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s],
        ],
        Css::HueRotate(deg) => {
            let (sin, cos) = deg.to_radians().sin_cos();
            [
                [0.213 + cos * 0.787 - sin * 0.213, 0.715 - cos * 0.715 - sin * 0.715, 0.072 - cos * 0.072 + sin * 0.928],
                [0.213 - cos * 0.213 + sin * 0.143, 0.715 + cos * 0.285 + sin * 0.140, 0.072 - cos * 0.072 - sin * 0.283],
                [0.213 - cos * 0.213 - sin * 0.787, 0.715 - cos * 0.715 + sin * 0.715, 0.072 + cos * 0.928 + sin * 0.072],
            ]
        }
        _ => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    }
}

/// `img` with the effect's filter applied, as RGBA for a texture.
fn filtered(img: &image::RgbImage, name: &str) -> egui::ColorImage {
    let steps = css_for(name);
    let mut base = img.clone();
    if let Some(Css::Blur(r)) = steps.iter().find(|s| matches!(s, Css::Blur(_))) {
        // The texture is drawn at half its size, so the blur() radius is twice as many texels.
        base = image::imageops::blur(&base, r * 2.0);
    }
    let mut px: Vec<egui::Color32> = Vec::with_capacity((base.width() * base.height()) as usize);
    for p in base.pixels() {
        let mut v = [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0];
        for s in steps {
            v = match *s {
                Css::Contrast(c) => v.map(|x| ((x - 0.5) * c + 0.5).clamp(0.0, 1.0)),
                Css::Brightness(b) => v.map(|x| (x * b).clamp(0.0, 1.0)),
                Css::Blur(_) => v,
                m => {
                    let m = matrix(m);
                    let mut o = [0.0; 3];
                    for (i, row) in m.iter().enumerate() {
                        o[i] = (row[0] * v[0] + row[1] * v[1] + row[2] * v[2]).clamp(0.0, 1.0);
                    }
                    o
                }
            };
        }
        px.push(egui::Color32::from_rgb((v[0] * 255.0).round() as u8, (v[1] * 255.0).round() as u8, (v[2] * 255.0).round() as u8));
    }
    egui::ColorImage::new([base.width() as usize, base.height() as usize], px)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &'static str, neutral: f32) -> EffectInfo {
        EffectInfo { name, label: name, neutral, uses_color: true, uses_center: true, uses_radius: true }
    }

    #[test]
    fn a_new_selection_starts_at_the_default() {
        let mut m = EffectsMode::new();
        m.select(&info("soft_focus", 0.0), None);
        assert_eq!((m.amount, m.center, m.radius), (1.0, [0.5, 0.5], 0.25));
        m.select(&info("saturation", 0.5), None);
        assert_eq!(m.amount, 0.75);
        m.select(&info("graduated_tint", 0.0), None);
        assert_eq!(m.radius, 0.2);
    }

    #[test]
    fn selecting_the_active_effect_keeps_its_values() {
        let mut m = EffectsMode::new();
        let op = EditOp::Effect { name: "tint".into(), amount: 0.4, color: Some([1, 2, 3]), center: Some([0.2, 0.8]), radius: Some(0.6) };
        m.select(&info("tint", 0.0), Some(&op));
        assert_eq!((m.amount, m.color, m.center, m.radius), (0.4, [1, 2, 3], [0.2, 0.8], 0.6));
        // A different effect's op is not this one's.
        m.select(&info("glow", 0.0), Some(&op));
        assert_eq!(m.amount, 1.0);
    }

    #[test]
    fn apply_sends_only_the_parameters_the_effect_uses() {
        let m = EffectsMode::new();
        let plain = EffectInfo { uses_color: false, uses_center: false, uses_radius: false, ..info("glow", 0.0) };
        let a = m.args(&plain);
        assert_eq!((a.color, a.center, a.radius), (None, None, None));
        let full = m.args(&info("tint", 0.0));
        assert_eq!((full.color, full.center, full.radius), (Some([255, 160, 64]), Some([0.5, 0.5]), Some(0.25)));
    }

    #[test]
    fn one_click_effects_toggle_between_full_and_neutral() {
        let i = info("sepia", 0.0);
        assert_eq!(one_click_amount(&i, false), 1.0);
        assert_eq!(one_click_amount(&i, true), 0.0);
        assert!(has_no_strength("bw") && !has_no_strength("glow"));
    }

    #[test]
    fn grayscale_filter_removes_colour() {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([200, 40, 40]));
        let out = filtered(&img, "bw");
        let p = out.pixels[0];
        assert!(p.r() == p.g() && p.g() == p.b());
    }
}
