//! The remote album page: a wrapping grid of the album's thumbnails,
//! fetched from the server on demand. A click selects one asset, Ctrl+click toggles. There is
//! no viewer and no context menu; this page only browses.

use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, Vec2};
use qicasa_core::api;
use qicasa_core::AppState;

use super::{failures_line, result_line, Detail, Immich};
use crate::commands::ThumbCaption;
use crate::grid::{cell_row_height, cell_size, paint_clipped, PAD};
use crate::places::tiles::block_on;
use crate::style::*;
use crate::thumbs::{decode_bytes, remote_key, Job, Textures};

/// What `show` draws with besides the page's own data.
pub struct Draw<'a> {
    pub tex: &'a mut Textures,
    pub frame: u64,
    pub caption: ThumbCaption,
    pub thumb_px: u32,
}

/// The decode job for a remote thumbnail: core downloads it into the cache directory (or finds
/// it there) on a worker thread, and the file is decoded from the path it returns.
fn thumb_job(state: &Arc<AppState>, asset_id: &str) -> Job {
    let (state, id) = (Arc::clone(state), asset_id.to_owned());
    Job::fetch(
        remote_key(asset_id),
        Arc::new(move || {
            let path = match block_on(api::immich::immich_thumbnail(&state, id.clone())) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("[egui] immich_thumbnail failed: {e}");
                    return None;
                }
            };
            decode_bytes(&std::fs::read(path).ok()?)
        }),
    )
}

impl Immich {
    /// Draw the page into the central panel.
    pub fn show_page(&mut self, ui: &mut egui::Ui, draw: Draw) {
        let Draw { tex, frame, caption, thumb_px } = draw;
        tex.set_wanted(Vec::new());
        let Some(page) = self.page.as_mut() else { return };
        match &page.detail {
            Detail::Failed(error) => {
                // The error where the grid would be.
                let text = egui::RichText::new(error.as_str()).size(13.0).color(ERROR);
                ui.centered_and_justified(|ui| ui.add(egui::Label::new(text).wrap()));
                return;
            }
            Detail::Loading => {
                ui.centered_and_justified(|ui| ui.label(egui::RichText::new("Loading\u{2026}").size(13.0).color(TEXT_MUTED)));
                return;
            }
            Detail::Ready(_) => {}
        }
        // The bar of Import buttons sits over the grid, and over the empty-album note.
        let ask = import_bar(ui, page, self.importing.is_some());
        if ask.is_some() {
            self.ask = ask;
        }
        if page.assets().is_empty() {
            ui.centered_and_justified(|ui| ui.label(RichText::new("This album has no photos.").size(13.0).color(TEXT_MUTED)));
            return;
        }
        let cell = cell_size(thumb_px);
        let row_h = cell_row_height(cell, caption);
        let cols = (((ui.available_width() - 14.0) / cell).floor() as usize).max(1);
        let n = page.assets().len();
        let n_rows = n.div_ceil(cols);
        let additive = ui.input(|i| i.modifiers.command);
        let mut clicked: Option<String> = None;
        let mut visible: Vec<String> = Vec::new();
        let mut prefetch: Vec<String> = Vec::new();
        let assets = page.assets();
        let selected = &page.selected;
        egui::ScrollArea::vertical().id_salt(("immich-grid", page.token)).auto_shrink(false).show_viewport(ui, |ui, viewport| {
            ui.set_height(n_rows as f32 * row_h);
            let origin = ui.max_rect().min;
            let painter = ui.painter().clone();
            let first = (viewport.min.y / row_h).floor().max(0.0) as usize;
            let last = ((viewport.max.y / row_h).ceil() as usize).min(n_rows);
            for r in first..last {
                let top = origin.y + r as f32 * row_h;
                for (c, a) in assets.iter().skip(r * cols).take(cols).enumerate() {
                    let cell_rect = Rect::from_min_size(egui::pos2(origin.x + c as f32 * cell, top), Vec2::splat(cell));
                    let wrap = cell_rect.shrink(PAD);
                    let resp = ui.interact(cell_rect, ui.scope_id().with(("asset", &a.id)), Sense::click());
                    let resp = resp.on_hover_text(&a.original_file_name);
                    if resp.clicked() {
                        clicked = Some(a.id.clone());
                    }
                    if paint_asset(&painter, wrap, a, selected.contains(&a.id), resp.hovered(), caption, tex, frame) {
                        visible.push(a.id.clone());
                    }
                }
            }
            // Two screens below, queued behind what is on screen.
            let below = (((viewport.max.y + viewport.height() * 2.0) / row_h).ceil() as usize).min(n_rows);
            for a in assets.iter().skip(last * cols).take(below.saturating_sub(last) * cols) {
                if !tex.has(remote_key(&a.id)) && !tex.failed(remote_key(&a.id)) {
                    prefetch.push(a.id.clone());
                }
            }
        });
        if let Some(id) = clicked {
            page.click(&id, additive);
        }
        // Last element pops first: the top of the screen, then the rest of it, then the prefetch.
        let mut wanted: Vec<Job> = prefetch.iter().rev().map(|id| thumb_job(&self.state, id)).collect();
        wanted.extend(visible.iter().rev().map(|id| thumb_job(&self.state, id)));
        tex.set_wanted(wanted);
    }
}

/// Immich import bar: Import album, Import selected (N) while anything is selected, and
/// whatever the last import attempt turned up. Returns the album and the asset ids a button asked
/// to import; the app asks for the destination folder.
fn import_bar(ui: &mut egui::Ui, page: &super::OpenAlbum, importing: bool) -> Option<(String, Vec<String>)> {
    let mut ask = None;
    egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if bar_button(ui, "Import album", !importing && !page.assets().is_empty()).clicked() {
                ask = Some((page.id.clone(), page.assets().iter().map(|a| a.id.clone()).collect()));
            }
            if !page.selected.is_empty() && bar_button(ui, &format!("Import selected ({})", page.selected.len()), !importing).clicked() {
                // In the album's order, not the order the clicks came in.
                ask = Some((page.id.clone(), page.assets().iter().filter(|a| page.selected.contains(&a.id)).map(|a| a.id.clone()).collect()));
            }
            if importing {
                ui.label(RichText::new("Importing\u{2026}").size(12.0).color(TEXT_MUTED));
            }
            if let Some(e) = &page.import_error {
                ui.label(RichText::new(e.as_str()).size(12.0).color(ERROR));
            }
            if let Some(report) = &page.result {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(result_line(report)).size(12.0).color(TEXT_MUTED));
                    if let Some(failures) = failures_line(report) {
                        ui.set_max_width(480.0);
                        ui.add(egui::Label::new(RichText::new(failures).size(11.0).color(ERROR)).truncate());
                    }
                });
            }
        });
    });
    let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);
    ask
}

/// Immich import button: an outlined button, 12px, the border brightening on hover.
fn bar_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let button = egui::Button::new(RichText::new(text).size(12.0).color(TEXT)).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, BORDER)).corner_radius(3).min_size(Vec2::new(0.0, 26.0));
    ui.add_enabled(enabled, button)
}

/// One cell: the frame, the thumbnail (an hourglass while it downloads, a warning when it could
/// not be had) and the file name under it in the filename caption mode. True when the thumbnail
/// is still wanted.
#[allow(clippy::too_many_arguments)]
fn paint_asset(painter: &egui::Painter, wrap: Rect, a: &qicasa_core::immich::AssetSummary, selected: bool, hovered: bool, caption: ThumbCaption, tex: &mut Textures, frame: u64) -> bool {
    let inner = wrap.shrink(1.0);
    let key = remote_key(&a.id);
    let mut wanted = false;
    if tex.failed(key) {
        paint_failed_cell(painter, wrap, selected, hovered);
    } else {
        paint_thumb_img_wrap(painter, wrap, selected, hovered);
        if let Some(t) = tex.get_mut(key) {
            t.last_drawn = frame;
            let size = t.texture.size_vec2();
            let scale = (inner.width() / size.x).min(inner.height() / size.y);
            let img = Rect::from_center_size(inner.center(), size * scale);
            painter.image(t.texture.id(), img, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
        } else {
            paint_hourglass(painter, inner.center());
            wanted = true;
        }
    }
    // Remote assets carry only a file name, so the other caption modes keep the line empty.
    if caption == ThumbCaption::Filename {
        paint_clipped(painter, &a.original_file_name, FontId::proportional(11.0), TEXT_DIM, egui::pos2(wrap.center().x, wrap.bottom() + 4.0 + 7.0), wrap.width(), true);
    }
    wanted
}

/// Unsupported placeholder: the red-tinted frame with the warning sign alone.
fn paint_failed_cell(painter: &egui::Painter, wrap: Rect, selected: bool, hovered: bool) {
    let radius = CornerRadius::same(3);
    painter.rect_filled(wrap, radius, Color32::from_rgba_unmultiplied(244, 71, 71, 15));
    if hovered || selected {
        painter.rect_stroke(wrap.expand(1.0), radius, Stroke::new(2.0, if selected { ACCENT } else { ACCENT_LIGHT }), egui::StrokeKind::Middle);
    }
    painter.rect_stroke(wrap, radius, Stroke::new(1.0, Color32::from_rgba_unmultiplied(244, 71, 71, 89)), egui::StrokeKind::Inside);
    paint_warning_icon(painter, wrap.center(), 24.0, WARNING);
}

