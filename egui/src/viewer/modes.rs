//! Edit modes in the viewer: entering, leaving and applying them, Tuning and
//! Effects, the one-click fixes, and
//! "Undo all edits". The mode's controls float over the bottom of the photo
//! area; the buttons that start them live in the
//! panel. While a mode is open the keyboard belongs to it: Escape leaves it,
//! and next, previous, star, delete, zoom, undo and redo are all suspended.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use qicasa_core::edits::EditOp;

use super::actions::{Action, EffectArgs, Fix};
use super::effects::{self, EffectsMode, TILE_H, TILE_W};
use super::images::{key_of, view_path, Histogram};
use super::compare::CompareMode;
use super::geometry::CropRect;
use super::tools::{CropMode, ModeView, RedeyeMode, RetouchMode, TextMode, TiltMode, RETOUCH_DEBOUNCE, TEXT_DEBOUNCE};
use super::tune::{PreviewEvent, Shown as TuneShown, TuneMode, Values};
use super::{Mode, Viewer};
use crate::style::*;

/// Edit action bar background: `rgba(20, 20, 20, 0.85)`.
const BAR_BG: Color32 = Color32::from_rgba_premultiplied(17, 17, 17, 217);
/// Active and selected effect tile border.
const TILE_ACTIVE: Color32 = Color32::from_rgb(0x6a, 0xa8, 0xff);

impl Viewer {
    pub(super) fn editing(&self) -> bool {
        !matches!(self.mode, Mode::None)
    }

    /// A panel edit is on its way to core.
    pub(super) fn saving(&self) -> bool {
        self.saving > 0
    }

    /// What the photo area draws, with its size and histogram.
    pub(super) fn display(&self) -> Option<(&egui::TextureHandle, Vec2, &Histogram)> {
        if let Some(h) = &self.hold {
            return Some((&h.texture, h.size, &h.hist));
        }
        let shown = match &self.mode {
            Mode::Tune(t) => t.display(),
            m => m.view().and_then(|v| v.display()),
        };
        if let Some(s) = shown {
            return Some((&s.texture, s.size, &s.hist));
        }
        self.shown.as_ref().map(|s| (&s.texture, s.size, &s.hist))
    }

    // ── Entering and leaving ────────────────────────────────────────────────

    /// Start a mode: nothing is open and the photo loaded. Returns the preview generation it runs under.
    fn begin_mode(&mut self) -> Option<u64> {
        if self.editing() || self.current_error().is_some() {
            return None;
        }
        self.picking = false;
        Some(self.previews.begin())
    }

    /// Ask for the render before the trailing op of `kind` (`ensure_mode_view`).
    fn enter_view(&self, gen: u64, kind: &'static str) {
        self.previews.enter(gen, self.row.id, self.row.hash.clone(), kind);
    }

    pub(super) fn enter_tune(&mut self) {
        let Some(gen) = self.begin_mode() else { return };
        self.enter_view(gen, "tune");
        self.mode = Mode::Tune(TuneMode::new(gen));
    }

    pub(super) fn enter_effects(&mut self) {
        if self.editing() || self.current_error().is_some() {
            return;
        }
        self.mode = Mode::Effects(EffectsMode::new());
    }

    pub(super) fn enter_crop(&mut self) {
        let Some(gen) = self.begin_mode() else { return };
        let rect = match self.edits.last() {
            Some(EditOp::Crop { l, t, r, b }) => CropRect { l: *l, t: *t, r: *r, b: *b },
            _ => CropRect::DEFAULT,
        };
        self.enter_view(gen, "crop");
        self.mode = Mode::Crop(CropMode::new(gen, rect));
    }

    pub(super) fn enter_tilt(&mut self) {
        let Some(gen) = self.begin_mode() else { return };
        let angle = match self.edits.last() {
            Some(EditOp::Tilt { angle }) => *angle,
            _ => 0.0,
        };
        self.enter_view(gen, "tilt");
        self.mode = Mode::Tilt(TiltMode { mv: ModeView::new(gen, false), angle });
    }

    /// Red-eye keeps the photo's dimensions, so its boxes line up with the current
    /// render and there is no earlier one to fetch.
    pub(super) fn enter_redeye(&mut self) {
        let Some(gen) = self.begin_mode() else { return };
        let rects = match self.edits.last() {
            Some(EditOp::Redeye { rects }) => rects.clone(),
            _ => Vec::new(),
        };
        self.mode = Mode::Redeye(RedeyeMode::new(gen, rects));
    }

    pub(super) fn enter_retouch(&mut self) {
        let Some(gen) = self.begin_mode() else { return };
        let strokes = match self.edits.last() {
            Some(EditOp::Retouch { strokes }) => strokes.clone(),
            _ => Vec::new(),
        };
        self.enter_view(gen, "retouch");
        let mut m = RetouchMode::new(gen, strokes);
        // The seeded strokes get a preview.
        m.mv.changed(Instant::now(), !m.strokes.is_empty());
        self.mode = Mode::Retouch(m);
    }

    pub(super) fn enter_text(&mut self) {
        let Some(gen) = self.begin_mode() else { return };
        let items = match self.edits.last() {
            Some(EditOp::Text { items }) => items.clone(),
            _ => Vec::new(),
        };
        self.enter_view(gen, "text");
        let mut m = TextMode::new(gen, items);
        m.mv.changed(Instant::now(), !m.sendable().is_empty());
        self.mode = Mode::Text(m);
    }

    /// `cancelEdit`: leave the mode and write nothing.
    pub(super) fn cancel_edit(&mut self) {
        self.leave_mode(self.row.id);
    }

    /// The photo changed under an open mode (a delete elsewhere, a folder refresh).
    pub(super) fn end_mode_for(&mut self, previous: Option<i64>) {
        if let Some(id) = previous {
            self.leave_mode(id);
        }
        self.mode = Mode::None;
        self.hold = None;
        self.compare.mode = CompareMode::A;
    }

    /// Drop the mode and what it left running. Previews a tune, retouch or text
    /// mode filed are removed from the cache.
    fn leave_mode(&mut self, id: i64) {
        self.picking = false;
        match &self.mode {
            Mode::Tune(_) | Mode::Retouch(_) | Mode::Text(_) => self.previews.end(id, true),
            Mode::Crop(_) | Mode::Tilt(_) | Mode::Redeye(_) => self.previews.end(id, false),
            Mode::Effects(_) | Mode::None => {}
        }
        self.mode = Mode::None;
        self.compare.mode = CompareMode::A;
    }

    // ── Writes ──────────────────────────────────────────────────────────────

    pub(super) fn submit_panel_edit(&mut self, action: Action) {
        self.saving += 1;
        self.worker.submit(self.row.id, action);
    }

    pub(super) fn toggle_fix(&mut self, fix: Fix) {
        if self.editing() || self.saving() || self.current_error().is_some() {
            return;
        }
        self.submit_panel_edit(Action::Fix(fix));
    }

    pub(super) fn clear_edits(&mut self) {
        self.confirm_clear = false;
        self.submit_panel_edit(Action::ClearEdits);
    }

    fn apply_tune(&mut self) {
        let Mode::Tune(t) = &mut self.mode else { return };
        if self.saving > 0 || !t.entered {
            return;
        }
        t.pending = None;
        let values = t.values.array();
        self.submit_panel_edit(Action::Tune(values));
    }

    fn apply_effect(&mut self, args: EffectArgs) {
        if self.saving() {
            return;
        }
        self.submit_panel_edit(Action::Effect(args));
    }

    /// A panel edit came back with the file's new row.
    pub(super) fn panel_edit_done(&mut self, what: &str, rendered_new: bool) {
        self.saving = self.saving.saturating_sub(1);
        self.redo.clear();
        if self.mode.view().is_some() && self.mode.name() == what {
            // Keep drawing what was on screen until the committed render has loaded.
            let shown = self.held_frame();
            self.previews.end(self.row.id, false);
            self.mode = Mode::None;
            self.hold = if rendered_new { shown } else { None };
            return;
        }
        match (&mut self.mode, what) {
            (Mode::Tune(t), "tune") => {
                // Keep drawing what was on screen until the committed render has loaded.
                let shown = t.display().cloned();
                self.previews.end(self.row.id, false);
                self.mode = Mode::None;
                self.hold = if rendered_new { shown } else { None };
            }
            (Mode::Effects(e), "effect") => e.selected = None,
            _ => {}
        }
    }

    /// What the photo area is drawing, as a frame that can outlive the mode.
    fn held_frame(&self) -> Option<TuneShown> {
        let live = self.mode.view().and_then(|v| v.display()).cloned();
        live.or_else(|| self.shown.as_ref().map(|s| TuneShown { texture: s.texture.clone(), size: s.size, hist: s.hist.clone(), path: std::path::PathBuf::new() }))
    }

    pub(super) fn panel_edit_failed(&mut self) {
        self.saving = self.saving.saturating_sub(1);
    }

    // ── Previews ────────────────────────────────────────────────────────────

    pub(super) fn poll_previews(&mut self, ctx: &egui::Context) {
        let id = self.row.id;
        let kind = self.mode.name();
        while let Ok(event) = self.previews.events.try_recv() {
            if let Mode::Tune(t) = &mut self.mode {
                match event {
                    PreviewEvent::Entered { gen, id: eid, seed, base } if gen == t.gen && eid == id => {
                        if !t.touched {
                            if let Some(v) = seed {
                                t.values = v;
                                // A seeded value is a slider move: it gets its preview.
                                t.pending = Some((Instant::now(), v));
                            }
                        }
                        t.base = base.map(|l| TuneShown::upload(ctx, format!("tunebase{id}"), l));
                        t.entered = true;
                    }
                    PreviewEvent::Preview { gen, seq, id: eid, image, render } if gen == t.gen && eid == id && seq == t.sent => {
                        t.live = Some(TuneShown::upload(ctx, format!("tune{id}"), image));
                        t.shown = seq;
                        if let Some(moved) = t.sent_move.take() {
                            let total = moved.elapsed();
                            eprintln!(
                                "[egui] tune preview: {} ms from the last slider move to the preview drawn ({} ms debounce, {} ms core render and decode, {} ms queue and upload)",
                                total.as_millis(),
                                super::tune::DEBOUNCE.as_millis(),
                                render.as_millis(),
                                total.saturating_sub(super::tune::DEBOUNCE).saturating_sub(render).as_millis()
                            );
                        }
                    }
                    PreviewEvent::Picked { gen, temperature } if gen == t.gen => {
                        t.values.temperature = temperature;
                        t.moved(Instant::now());
                        self.picking = false;
                    }
                    PreviewEvent::Failed { gen, what, message } if gen == t.gen => {
                        eprintln!("[egui] viewer {what} failed: {message}");
                        if what == "mode view" {
                            t.entered = true;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let Some(mv) = self.mode.view_mut() else { continue };
            match event {
                PreviewEvent::Entered { gen, id: eid, base, .. } if gen == mv.gen && eid == id => {
                    mv.base = base.map(|l| TuneShown::upload(ctx, format!("{kind}base{id}"), l));
                    mv.entered = true;
                }
                PreviewEvent::Preview { gen, seq, id: eid, image, render } if gen == mv.gen && eid == id && seq == mv.sent => {
                    mv.live = Some(TuneShown::upload(ctx, format!("{kind}{id}"), image));
                    mv.shown = seq;
                    if let Some(changed) = mv.sent_at.take() {
                        let total = changed.elapsed();
                        let debounce = if kind == "text" { super::tools::TEXT_DEBOUNCE } else { super::tools::RETOUCH_DEBOUNCE };
                        eprintln!(
                            "[egui] {kind} preview: {} ms from the last change to the preview drawn ({} ms debounce, {} ms core render and decode, {} ms queue and upload)",
                            total.as_millis(),
                            debounce.as_millis(),
                            render.as_millis(),
                            total.saturating_sub(debounce).saturating_sub(render).as_millis()
                        );
                    }
                }
                PreviewEvent::Failed { gen, what, message } if gen == mv.gen => {
                    eprintln!("[egui] viewer {kind} {what} failed: {message}");
                    if what == "mode view" {
                        mv.entered = true;
                    } else {
                        mv.shown = mv.sent;
                    }
                }
                _ => {}
            }
        }
    }

    /// Send the sliders' values to the preview thread once they have rested.
    pub(super) fn drive_tune(&mut self, ctx: &egui::Context) {
        let (id, hash) = (self.row.id, self.row.hash.clone());
        let Mode::Tune(t) = &mut self.mode else { return };
        match t.due(Instant::now()) {
            Ok(Some((seq, values, _))) => self.previews.request(t.gen, seq, id, hash, values),
            Ok(None) => {}
            Err(wait) => ctx.request_repaint_after(wait + Duration::from_millis(1)),
        }
    }

    /// Send retouch strokes and text items to the preview thread once they have rested.
    pub(super) fn drive_tools(&mut self, ctx: &egui::Context) {
        let (id, hash) = (self.row.id, self.row.hash.clone());
        let now = Instant::now();
        let wait = match &mut self.mode {
            Mode::Retouch(r) => match r.mv.due(now, RETOUCH_DEBOUNCE) {
                Ok(Some(seq)) => {
                    self.previews.request_retouch(r.mv.gen, seq, id, hash, r.strokes.clone());
                    None
                }
                Ok(None) => None,
                Err(wait) => Some(wait),
            },
            Mode::Text(t) => match t.mv.due(now, TEXT_DEBOUNCE) {
                Ok(Some(seq)) => {
                    self.previews.request_text(t.mv.gen, seq, id, hash, t.sendable());
                    None
                }
                Ok(None) => None,
                Err(wait) => Some(wait),
            },
            _ => None,
        };
        if let Some(wait) = wait {
            ctx.request_repaint_after(wait + Duration::from_millis(1));
        }
    }

    /// The original render, when the compare bar asks for it.
    pub(super) fn drive_compare(&mut self, ctx: &egui::Context) {
        self.compare.poll(ctx);
        if self.effective_compare() == CompareMode::AB {
            if let Some(hash) = self.row.hash.clone() {
                self.compare.request(ctx, &self.state, &self.cache_dir, self.row.id, &hash);
            }
        }
    }

    /// The bar is up in every edit mode and on an edited photo (`showCompare`).
    pub(super) fn show_compare(&self) -> bool {
        self.slideshow.is_none() && (self.editing() || self.row.edit_digest.is_some())
    }

    pub(super) fn effective_compare(&self) -> CompareMode {
        if self.show_compare() {
            self.compare.mode
        } else {
            CompareMode::A
        }
    }

    /// Effects tiles are made from the photo's current render.
    pub(super) fn drive_effects(&mut self, ctx: &egui::Context) {
        // The render exists on disk once the viewer has it loaded (core writes the
        // 1280 class on demand).
        let key = key_of(&self.row);
        let path = self.images.fresh(self.row.id, &key).and_then(|_| view_path(&self.cache_dir, &self.row));
        if let Mode::Effects(e) = &mut self.mode {
            e.ensure_tiles(ctx, &key, path);
            e.poll(ctx);
        }
    }

    /// A click on the photo while the neutral colour picker is on.
    pub(super) fn pick_at(&mut self, fx: f32, fy: f32) {
        let path = match &self.mode {
            Mode::Tune(t) => t.display().map(|s| s.path.clone()).or_else(|| view_path(&self.cache_dir, &self.row)),
            _ => None,
        };
        let (Some(path), Mode::Tune(t)) = (path, &self.mode) else { return };
        self.previews.pick(t.gen, path, fx, fy, t.values.temperature);
        self.picking = false;
    }

    // ── Drawing ─────────────────────────────────────────────────────────────

    /// The floating control bar for the open mode.
    pub(super) fn action_bar(&mut self, ctx: &egui::Context) {
        if !self.editing() {
            return;
        }
        let at = Pos2::new(self.frame_area.center().x, self.frame_area.bottom() - 24.0);
        egui::Area::new(egui::Id::unique("viewer_actionbar"))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::CENTER_BOTTOM)
            .fixed_pos(at)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(BAR_BG)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                        match self.mode {
                            Mode::Tune(_) => self.tune_bar(ui),
                            Mode::Effects(_) => self.effects_bar(ui),
                            Mode::Crop(_) => self.crop_bar(ui),
                            Mode::Tilt(_) => self.tilt_bar(ui),
                            Mode::Redeye(_) => self.redeye_bar(ui),
                            Mode::Retouch(_) => self.retouch_bar(ui),
                            Mode::Text(_) => self.text_bar(ui),
                            Mode::None => {}
                        }
                    });
            });
    }

    fn tune_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let mut picking = self.picking;
        let (mut apply, mut cancel) = (false, false);
        let Mode::Tune(t) = &mut self.mode else { return };
        let mut moved = false;
        ui.spacing_mut().slider_width = 220.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let v = &mut t.values;
                moved |= slider_row(ui, "Fill Light", 120.0, &mut v.fill, 0.0..=1.0, false, None);
                moved |= slider_row(ui, "Highlights", 120.0, &mut v.highlights, 0.0..=1.0, false, None);
                moved |= slider_row(ui, "Shadows", 120.0, &mut v.shadows, 0.0..=1.0, false, None);
                moved |= slider_row(ui, "Color Temperature", 120.0, &mut v.temperature, -1.0..=1.0, true, Some(&mut picking));
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if action_button(ui, "Reset", !saving, false).clicked() && !t.values.is_default() {
                    t.values = Values::DEFAULT;
                    moved = true;
                }
                cancel = action_button(ui, "Cancel", !saving, false).clicked();
                apply = action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving && t.entered, true).clicked();
            });
        });
        if moved {
            t.moved(Instant::now());
        }
        self.picking = picking;
        if cancel {
            self.cancel_edit();
        } else if apply {
            self.apply_tune();
        }
    }

    fn effects_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let trailing = self.edits.last().cloned();
        let active: Option<String> = match &trailing {
            Some(EditOp::Effect { name, .. }) => Some(name.clone()),
            _ => None,
        };
        let mut apply: Option<EffectArgs> = None;
        let mut done = false;
        let Mode::Effects(e) = &mut self.mode else { return };
        let mut clicked: Option<usize> = None;
        let mut deselect = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                // Viewer effects grid: six 84px columns.
                for (row, chunk) in e.list.chunks(6).enumerate() {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for (col, info) in chunk.iter().enumerate() {
                            let is_active = active.as_deref() == Some(info.name);
                            let is_selected = e.selected == Some(info.name);
                            if effect_tile(ui, info.label, e.tile(info.name), is_active, is_selected, !saving).clicked() {
                                clicked = Some(row * 6 + col);
                            }
                        }
                    });
                }
                if let Some(info) = e.selected_info().cloned() {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        ui.spacing_mut().slider_width = 220.0;
                        slider_row(ui, "Amount", 0.0, &mut e.amount, 0.0..=1.0, false, None);
                        if info.uses_color {
                            ui.label(RichText::new("Colour").size(12.0).color(TEXT));
                            ui.color_edit_button_srgb(&mut e.color);
                        }
                        if info.uses_center {
                            ui.label(RichText::new(format!("Click the photo to set the centre ({:.2}, {:.2})", e.center[0], e.center[1])).size(10.0).color(TEXT_MUTED));
                        }
                        if info.uses_radius {
                            let mut radius = e.radius;
                            slider_row(ui, "Radius", 0.0, &mut radius, 0.05..=1.0, false, None);
                            e.radius = radius;
                        }
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if active.as_deref() == Some(info.name) && action_button(ui, "Remove", !saving, false).clicked() {
                                apply = Some(EffectArgs { name: info.name.to_owned(), amount: info.neutral, color: None, center: None, radius: None });
                            }
                            if action_button(ui, "Cancel", !saving, false).clicked() {
                                deselect = true;
                            }
                            if action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving, true).clicked() {
                                apply = Some(e.args(&info));
                            }
                        });
                    });
                }
            });
            done = action_button(ui, "Done", !saving, false).clicked();
        });
        if deselect {
            e.selected = None;
        }
        let list_click = clicked.and_then(|i| e.list.get(i).cloned());
        if let Some(info) = list_click {
            if effects::has_no_strength(info.name) {
                let is_active = active.as_deref() == Some(info.name);
                apply = Some(EffectArgs { name: info.name.to_owned(), amount: effects::one_click_amount(&info, is_active), color: None, center: None, radius: None });
            } else {
                e.select(&info, trailing.as_ref());
            }
        }
        if done {
            self.cancel_edit();
        } else if let Some(args) = apply {
            self.apply_effect(args);
        }
    }

    pub(super) fn clear_modal(&mut self, ctx: &egui::Context) {
        let spec = crate::modal::Spec { title: "Undo all edits", width: 340.0, buttons: &crate::modal::YES_NO, enter: Some(0) };
        match crate::modal::show(ctx, egui::Id::unique("viewer_clear"), &spec, |ui| {
            ui.label(format!("Remove all edits from {}?", self.row.name));
        }) {
            crate::modal::Outcome::Button(0) => self.clear_edits(),
            crate::modal::Outcome::Open => {}
            _ => self.confirm_clear = false,
        }
    }
}

/// Viewer tilt control: label, slider, value. The colour temperature row
/// also has the cool and warm end labels and the neutral colour picker toggle.
fn slider_row(ui: &mut egui::Ui, label: &str, label_w: f32, value: &mut f32, range: std::ops::RangeInclusive<f32>, signed: bool, picker: Option<&mut bool>) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if label_w > 0.0 {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(label_w, 18.0), Sense::hover());
            ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, label, FontId::proportional(12.0), TEXT);
        } else {
            ui.label(RichText::new(label).size(12.0).color(TEXT));
        }
        if picker.is_some() {
            ui.label(RichText::new("cool").size(10.0).color(TEXT_MUTED));
        }
        changed = ui.add(egui::Slider::new(value, range).step_by(0.01).show_value(false)).changed();
        if picker.is_some() {
            ui.label(RichText::new("warm").size(10.0).color(TEXT_MUTED));
        }
        let text = if signed && *value >= 0.0 { format!("+{value:.2}") } else { format!("{value:.2}") };
        let (rect, _) = ui.allocate_exact_size(Vec2::new(44.0, 18.0), Sense::hover());
        ui.painter().text(rect.right_center(), egui::Align2::RIGHT_CENTER, text, FontId::proportional(12.0), TEXT_MUTED);
        if let Some(on) = picker {
            if toggle_button(ui, "Neutral colour picker", *on).on_hover_text("Click a neutral grey/white area of the photo to correct its colour cast").clicked() {
                *on = !*on;
            }
        }
    });
    changed
}

/// Edit Cancel and Apply buttons: 12px text, 6px 14px padding.
pub(super) fn action_button(ui: &mut egui::Ui, text: &str, enabled: bool, primary: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(12.0), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(28.0, 12.0), if enabled { Sense::click() } else { Sense::hover() });
    let hover = enabled && resp.hovered();
    let (fill, stroke, text_colour) = if primary {
        let c = if hover { SELECT_BORDER } else { ACCENT };
        (c, c, Color32::WHITE)
    } else if hover {
        (Color32::TRANSPARENT, TEXT, TEXT)
    } else {
        (Color32::TRANSPARENT, BORDER, TEXT_MUTED)
    };
    let fade = |c: Color32| if enabled { c } else { c.gamma_multiply(0.5) };
    ui.painter().rect(rect, CornerRadius::same(4), fade(fill), Stroke::new(1.0, fade(stroke)), egui::StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, fade(text_colour));
    resp
}

/// Viewer picker button: a small outline button that stays lit while on.
pub(super) fn toggle_button(ui: &mut egui::Ui, text: &str, on: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(12.0), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(16.0, 6.0), Sense::click());
    let (fill, stroke, colour) = if on {
        (Color32::from_rgba_unmultiplied(55, 148, 255, 46), SELECT_BORDER, TEXT)
    } else if resp.hovered() {
        (Color32::TRANSPARENT, TEXT, TEXT)
    } else {
        (Color32::TRANSPARENT, BORDER, TEXT_MUTED)
    };
    ui.painter().rect(rect, CornerRadius::same(4), fill, Stroke::new(1.0, stroke), egui::StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, colour);
    resp
}

/// Viewer effect tile: the photo with the effect's filter over a label.
fn effect_tile(ui: &mut egui::Ui, label: &str, image: Option<&egui::TextureHandle>, active: bool, selected: bool, enabled: bool) -> egui::Response {
    let size = Vec2::new(TILE_W + 8.0, TILE_H + 8.0 + 14.0 + 3.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let hover = enabled && resp.hovered();
    let fill = if active { Color32::from_rgba_unmultiplied(106, 168, 255, 56) } else { Color32::from_white_alpha(10) };
    let border = if active || selected { TILE_ACTIVE } else if hover { TEXT_MUTED } else { BORDER };
    let fade = |c: Color32| if enabled { c } else { c.gamma_multiply(0.5) };
    ui.painter().rect(rect, CornerRadius::same(3), fade(fill), Stroke::new(1.0, fade(border)), egui::StrokeKind::Inside);
    let pic = Rect::from_min_size(rect.min + Vec2::new(4.0, 4.0), Vec2::new(TILE_W, TILE_H));
    match image {
        Some(tex) => {
            ui.painter().image(tex.id(), pic, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), fade(Color32::WHITE));
        }
        None => {
            ui.painter().rect_filled(pic, CornerRadius::ZERO, BG_CELL);
        }
    }
    ui.painter().text(egui::pos2(rect.center().x, pic.bottom() + 3.0), egui::Align2::CENTER_TOP, label, FontId::proportional(11.0), fade(TEXT));
    resp
}
