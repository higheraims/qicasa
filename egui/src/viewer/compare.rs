//! The compare bar: "A" shows the photo as it is, "A | B" puts the
//! original render beside it, "A | A" two copies of it. The bar shows in
//! every edit mode and on any edited photo.
//!
//! The original is the 1280 render with no edits, which core keeps under the
//! plain cache path. It is decoded on a thread and kept for the photo it was
//! made for.

use std::path::Path;
use std::sync::{mpsc, Arc};

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, Vec2};
use qicasa_core::scanner::{self, VIEW_THUMB_SIZE};
use qicasa_core::thumbnails;
use qicasa_core::AppState;

use super::images::decode;
use super::tune::{Loaded, Shown};
use super::zoom::fit_size;
use crate::style::*;

/// Gap between the two panes.
pub const PANE_GAP: f32 = 4.0;

/// Compare bar background: `rgba(20, 20, 20, 0.85)`.
const BAR_BG: Color32 = Color32::from_rgba_premultiplied(17, 17, 17, 217);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareMode {
    A,
    AB,
    AA,
}

impl CompareMode {
    pub fn name(self) -> &'static str {
        match self {
            CompareMode::A => "A",
            CompareMode::AB => "AB",
            CompareMode::AA => "AA",
        }
    }
}

type Loading = (i64, String);

pub struct Compare {
    pub mode: CompareMode,
    original: Option<(i64, String, Shown)>,
    loading: Option<Loading>,
    tx: mpsc::Sender<(Loading, Result<Loaded, String>)>,
    rx: mpsc::Receiver<(Loading, Result<Loaded, String>)>,
}

impl Compare {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Compare { mode: CompareMode::A, original: None, loading: None, tx, rx }
    }

    /// The original render of photo `id` with `hash`, once it is loaded.
    pub fn original(&self, id: i64, hash: &str) -> Option<&Shown> {
        self.original.as_ref().filter(|(i, h, _)| *i == id && h == hash).map(|(_, _, s)| s)
    }

    /// Start loading the original for the photo unless it is there or on its way.
    pub fn request(&mut self, ctx: &egui::Context, state: &Arc<AppState>, cache_dir: &Path, id: i64, hash: &str) {
        if self.original(id, hash).is_some() || self.loading.as_ref().is_some_and(|(i, h)| *i == id && h == hash) {
            return;
        }
        self.loading = Some((id, hash.to_owned()));
        let (tx, ctx, state, cache_dir, hash) = (self.tx.clone(), ctx.clone(), Arc::clone(state), cache_dir.to_path_buf(), hash.to_owned());
        std::thread::spawn(move || {
            let path = thumbnails::cache_path(&cache_dir, &hash, VIEW_THUMB_SIZE);
            if !path.exists() {
                // The plain render is written when a photo is first viewed; make it if it was never.
                let _ = scanner::ensure_view_thumb(&state.db, id, &cache_dir);
            }
            let result = decode(&path).map(|(image, hist)| Loaded { image, hist, path });
            let _ = tx.send(((id, hash), result));
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(((id, hash), result)) = self.rx.try_recv() {
            if self.loading.as_ref() == Some(&(id, hash.clone())) {
                self.loading = None;
            }
            match result {
                Ok(loaded) => self.original = Some((id, hash, Shown::upload(ctx, format!("orig{id}"), loaded))),
                Err(message) => eprintln!("[egui] viewer: could not load the original for compare: {message}"),
            }
        }
    }
}

/// Where the panes' photos go, in the zoom layer's own coordinates.
pub struct Panes {
    /// The left photo, when comparing.
    pub left: Option<Rect>,
    /// The photo the tools work on.
    pub main: Rect,
}

/// The fitted frames for a layer of `layer` size. With no comparison `main` is
/// the photo fitted into the layer; with one, each pane takes half the width less
/// the gap and a photo fits inside it, centred.
pub fn layout(mode: CompareMode, layer: Vec2, main_size: Vec2, left_size: Vec2) -> Panes {
    if mode == CompareMode::A {
        let fit = fit_size(main_size, layer);
        return Panes { left: None, main: Rect::from_min_size(((layer - fit) * 0.5).to_pos2(), fit) };
    }
    let pane = Vec2::new(((layer.x - PANE_GAP) / 2.0).max(0.0), layer.y);
    let frame = |origin_x: f32, size: Vec2| {
        let fit = fit_size(size, pane);
        Rect::from_min_size(Pos2::new(origin_x, 0.0) + (pane - fit) * 0.5, fit)
    };
    Panes { left: Some(frame(0.0, left_size)), main: frame(pane.x + PANE_GAP, main_size) }
}

/// The three-button bar at the top of the photo area. Returns the mode asked for.
pub fn bar(ctx: &egui::Context, area: Rect, current: CompareMode) -> Option<CompareMode> {
    let mut picked = None;
    egui::Area::new(egui::Id::unique("viewer_compare"))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_TOP)
        .fixed_pos(Pos2::new(area.center().x, area.top() + 10.0))
        .show(ctx, |ui| {
            egui::Frame::new().fill(BAR_BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(CornerRadius::same(6)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.horizontal(|ui| {
                    let items = [
                        (CompareMode::A, "A", "Edited only"),
                        (CompareMode::AB, "A | B", "Original | edited"),
                        (CompareMode::AA, "A | A", "Two copies of the edited photo"),
                    ];
                    for (i, (mode, label, tip)) in items.into_iter().enumerate() {
                        let active = mode == current;
                        let galley = ui.painter().layout_no_wrap(label.to_owned(), egui::FontId::proportional(12.0), Color32::PLACEHOLDER);
                        let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(24.0, 8.0), Sense::click());
                        let radius = CornerRadius { nw: if i == 0 { 5 } else { 0 }, sw: if i == 0 { 5 } else { 0 }, ne: if i == 2 { 5 } else { 0 }, se: if i == 2 { 5 } else { 0 } };
                        if active {
                            ui.painter().rect_filled(rect, radius, ACCENT);
                        }
                        let colour = if active { Color32::WHITE } else if resp.hovered() { TEXT } else { TEXT_MUTED };
                        ui.painter().galley(rect.center() - galley.size() / 2.0, galley, colour);
                        if i < 2 {
                            ui.painter().vline(rect.right() - 0.5, rect.y_range(), Stroke::new(1.0, BORDER));
                        }
                        if resp.on_hover_text(tip).clicked() {
                            picked = Some(mode);
                        }
                    }
                });
            });
        });
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::vec2;

    #[test]
    fn a_single_pane_is_the_fitted_photo_centred() {
        let p = layout(CompareMode::A, vec2(1000.0, 800.0), vec2(500.0, 400.0), Vec2::ZERO);
        assert!(p.left.is_none());
        assert_eq!(p.main.min, Pos2::new(250.0, 200.0));
        assert_eq!(p.main.size(), vec2(500.0, 400.0));
    }

    #[test]
    fn two_panes_split_the_width_with_a_gap() {
        let p = layout(CompareMode::AA, vec2(1004.0, 800.0), vec2(2000.0, 800.0), vec2(2000.0, 800.0));
        let (l, m) = (p.left.unwrap(), p.main);
        // Each pane is 500 wide; a wide photo fits to the pane width.
        assert_eq!(l.size(), vec2(500.0, 200.0));
        assert_eq!(l.min.x, 0.0);
        assert_eq!(m.min.x, 504.0);
        assert_eq!(l.center().y, 400.0);
    }

    #[test]
    fn the_original_may_have_another_shape_than_the_edit() {
        let p = layout(CompareMode::AB, vec2(1004.0, 800.0), vec2(400.0, 400.0), vec2(800.0, 400.0));
        assert_eq!(p.left.unwrap().size(), vec2(500.0, 250.0));
        assert_eq!(p.main.size(), vec2(400.0, 400.0));
    }
}
