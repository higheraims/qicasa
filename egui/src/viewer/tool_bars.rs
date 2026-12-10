//! The control bars of the on-photo tools: what the edit action bar holds
//! for crop, straighten, red-eye, retouch and text, and the write each one's
//! Apply makes.

use std::sync::Mutex;
use std::time::Instant;

use eframe::egui::{self, FontId, Key, Modifiers, RichText, Sense, Vec2};

use super::actions::Action;
use super::geometry::*;
use super::modes::{action_button, toggle_button};
use super::{Mode, Viewer};
use crate::style::*;

/// The crop preset last chosen, kept for the next photo and the next viewer
/// (`uistate` saves it).
static CROP_PRESET: Mutex<&'static str> = Mutex::new("manual");

pub fn saved_crop_preset() -> &'static str {
    CROP_PRESET.lock().map(|p| *p).unwrap_or("manual")
}

/// Start from the preset saved by the last run; an id this build does not know is ignored.
pub fn restore_crop_preset(id: &str) {
    if let Some((known, _, _)) = CROP_PRESETS.iter().find(|p| p.0 == id) {
        save_crop_preset(known);
    }
}

fn save_crop_preset(id: &'static str) {
    if let Ok(mut p) = CROP_PRESET.lock() {
        *p = id;
    }
}

/// Viewer tilt control: a label, a slider, and a readout when there is one.
fn tool_slider(ui: &mut egui::Ui, label: &str, label_w: f32, value: &mut f32, range: std::ops::RangeInclusive<f32>, step: f64, readout: Option<String>) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.spacing_mut().slider_width = 220.0;
        if label_w > 0.0 {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(label_w, 18.0), Sense::hover());
            ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, label, FontId::proportional(12.0), TEXT);
        } else {
            ui.label(RichText::new(label).size(12.0).color(TEXT));
        }
        changed = ui.add(egui::Slider::new(value, range).step_by(step).show_value(false)).changed();
        if let Some(text) = readout {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(44.0, 18.0), Sense::hover());
            ui.painter().text(rect.right_center(), egui::Align2::RIGHT_CENTER, text, FontId::proportional(12.0), TEXT_MUTED);
        }
    });
    changed
}

impl Viewer {
    // ── Applying ────────────────────────────────────────────────────────────

    /// Send the open tool's content to core.
    pub(super) fn apply_tool(&mut self) {
        if self.saving() {
            return;
        }
        let action = match &mut self.mode {
            Mode::Crop(c) if c.mv.entered => Action::Crop([c.rect.l, c.rect.t, c.rect.r, c.rect.b]),
            Mode::Tilt(t) if t.mv.entered => Action::Tilt(t.angle),
            Mode::Redeye(r) => Action::Redeye(r.rects.clone()),
            Mode::Retouch(r) if r.mv.entered => {
                r.mv.pending = None;
                Action::Retouch(r.strokes.clone())
            }
            Mode::Text(t) if t.mv.entered => {
                t.mv.pending = None;
                Action::Text(t.sendable())
            }
            _ => return,
        };
        self.submit_panel_edit(action);
    }

    // ── Bars ────────────────────────────────────────────────────────────────

    pub(super) fn crop_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let mut preset = self.crop_preset;
        let (mut cancel, mut apply) = (false, false);
        let Mode::Crop(c) = &mut self.mode else { return };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let label = CROP_PRESETS.iter().find(|p| p.0 == preset).map_or("Manual", |p| p.1);
                egui::ComboBox::from_id_salt("viewer_crop_preset").selected_text(RichText::new(label).size(12.0)).width(120.0).show_ui(ui, |ui| {
                    for (id, text, _) in CROP_PRESETS {
                        ui.selectable_value(&mut preset, id, text);
                    }
                });
                ui.add_enabled_ui(preset != "manual", |ui| {
                    if toggle_button(ui, "Rotate", c.rotate).clicked() {
                        c.rotate = !c.rotate;
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                cancel = action_button(ui, "Cancel", !saving, false).clicked();
                apply = action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving && c.mv.entered, true).clicked();
            });
        });
        if preset != self.crop_preset {
            self.crop_preset = preset;
            save_crop_preset(preset);
        }
        self.finish_bar(cancel, apply);
    }

    pub(super) fn tilt_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let (mut cancel, mut apply) = (false, false);
        let Mode::Tilt(t) = &mut self.mode else { return };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            let readout = format!("{:.1}\u{b0}", t.angle);
            tool_slider(ui, "Straighten", 0.0, &mut t.angle, -15.0..=15.0, 0.1, Some(readout));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                cancel = action_button(ui, "Cancel", !saving, false).clicked();
                apply = action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving && t.mv.entered, true).clicked();
            });
        });
        self.finish_bar(cancel, apply);
    }

    pub(super) fn redeye_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let (mut cancel, mut apply) = (false, false);
        let Mode::Redeye(r) = &mut self.mode else { return };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if action_button(ui, "Reset", !saving, false).clicked() {
                r.rects.clear();
            }
            cancel = action_button(ui, "Cancel", !saving, false).clicked();
            apply = action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving, true).clicked();
        });
        self.finish_bar(cancel, apply);
    }

    pub(super) fn retouch_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let mut radius = self.brush_r;
        let (mut cancel, mut apply) = (false, false);
        let Mode::Retouch(r) = &mut self.mode else { return };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let percent = ((radius - RETOUCH_R_MIN) / (RETOUCH_R_MAX - RETOUCH_R_MIN) * 100.0).round();
                tool_slider(ui, "Brush Size", 120.0, &mut radius, RETOUCH_R_MIN..=RETOUCH_R_MAX, 0.005, Some(format!("{percent}%")));
                let hint = if r.pending.is_some() { "Now click a clean area to copy from" } else { "Click the blemish to retouch" };
                ui.label(RichText::new(hint).size(12.0).color(TEXT_MUTED));
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if action_button(ui, "Undo last stroke", !saving && (!r.strokes.is_empty() || r.pending.is_some()), false).clicked() {
                    if r.pending.is_some() {
                        r.pending = None;
                    } else {
                        r.strokes.pop();
                        let want = !r.strokes.is_empty();
                        r.mv.changed(Instant::now(), want);
                    }
                }
                if action_button(ui, "Reset", !saving, false).clicked() {
                    r.strokes.clear();
                    r.pending = None;
                    r.mv.changed(Instant::now(), false);
                }
                cancel = action_button(ui, "Cancel", !saving, false).clicked();
                apply = action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving && r.mv.entered, true).clicked();
            });
        });
        self.brush_r = radius;
        self.finish_bar(cancel, apply);
    }

    pub(super) fn text_bar(&mut self, ui: &mut egui::Ui) {
        let saving = self.saving();
        let mut defaults = self.text_defaults;
        let (mut cancel, mut apply) = (false, false);
        let Mode::Text(t) = &mut self.mode else { return };
        let input = egui::Id::unique("viewer_text_input");
        // Shift+Enter applies, before the box reads it as a newline.
        if ui.memory(|m| m.has_focus(input)) && ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter)) {
            apply = true;
        }
        let mut touched = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let sel = t.sel.filter(|i| *i < t.items.len());
                let mut text = sel.map(|i| t.items[i].text.clone()).unwrap_or_default();
                let resp = ui.add_enabled(
                    sel.is_some(),
                    egui::TextEdit::multiline(&mut text)
                        .id(input)
                        .desired_rows(2)
                        .desired_width(340.0)
                        .font(FontId::proportional(13.0))
                        .text_color(TEXT)
                        .hint_text(RichText::new("Click the photo to add text").color(TEXT_MUTED)),
                );
                // Asked for once the button is up: egui drops the focus of a press that lands elsewhere.
                if t.focus && sel.is_some() && !ui.input(|i| i.pointer.any_down()) {
                    t.focus = false;
                    resp.request_focus();
                }
                if let (true, Some(i)) = (resp.changed(), sel) {
                    t.items[i].text = text;
                    touched = true;
                }

                let mut size = sel.map_or(defaults.size, |i| t.items[i].size);
                if tool_slider(ui, "Size", 120.0, &mut size, TEXT_SIZE_MIN..=TEXT_SIZE_MAX, 0.005, None) {
                    defaults.size = size;
                    if let Some(i) = sel {
                        t.items[i].size = size;
                        touched = true;
                    }
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let mut colour = sel.map_or(defaults.color, |i| t.items[i].color);
                    if ui.color_edit_button_srgb(&mut colour).changed() {
                        defaults.color = colour;
                        if let Some(i) = sel {
                            let it = &mut t.items[i];
                            it.color = colour;
                            if it.outline.is_some() {
                                it.outline = Some(outline_for(colour));
                            }
                            touched = true;
                        }
                    }
                    let mut bold = sel.map_or(defaults.bold, |i| t.items[i].bold);
                    if ui.checkbox(&mut bold, RichText::new("Bold").size(12.0).color(TEXT)).changed() {
                        defaults.bold = bold;
                        if let Some(i) = sel {
                            t.items[i].bold = bold;
                            touched = true;
                        }
                    }
                    let mut outline = sel.map_or(defaults.outline, |i| t.items[i].outline.is_some());
                    if ui.checkbox(&mut outline, RichText::new("Outline").size(12.0).color(TEXT)).changed() {
                        defaults.outline = outline;
                        if let Some(i) = sel {
                            let it = &mut t.items[i];
                            it.outline = outline.then(|| outline_for(it.color));
                            touched = true;
                        }
                    }
                    if action_button(ui, "Remove text", sel.is_some(), false).clicked() {
                        if let Some(i) = sel {
                            t.items.remove(i);
                        }
                        t.sel = None;
                        touched = true;
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                cancel = action_button(ui, "Cancel", !saving, false).clicked();
                apply |= action_button(ui, if saving { "Saving\u{2026}" } else { "Apply" }, !saving && t.mv.entered, true).clicked();
            });
        });
        if touched {
            let want = !t.sendable().is_empty();
            t.mv.changed(Instant::now(), want);
        }
        self.text_defaults = defaults;
        self.finish_bar(cancel, apply);
    }

    fn finish_bar(&mut self, cancel: bool, apply: bool) {
        if cancel {
            self.cancel_edit();
        } else if apply {
            self.apply_tool();
        }
    }
}
