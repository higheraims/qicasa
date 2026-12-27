//! Work the viewer hands to background threads: edits, captions, delete and
//! the reads for the info panel. One thread runs the writes in the order they
//! were asked for, so a quick Ctrl+Z, Ctrl+Z reaches core in that order.

use std::sync::{mpsc, Arc};

use eframe::egui;
use qicasa_core::api;
use qicasa_core::api::library::ExifInfo;
use qicasa_core::edits::{EditOp, RedeyeRect, RetouchStroke, TextItem};
use qicasa_core::types::FileRow;
use qicasa_core::AppState;

use crate::library::EguiEmitter;

pub enum Action {
    /// Clockwise quarter turns: 1 is Ctrl+R, 3 is Ctrl+Shift+R.
    Rotate(u8),
    Undo,
    Redo(EditOp),
    Caption(Option<String>),
    Delete,
    /// Commit the four tune sliders; Picasa's Tuning tab.
    Tune([f32; 4]),
    Effect(EffectArgs),
    /// Crop to a normalised rect: left, top, right, bottom.
    Crop([f32; 4]),
    /// Straighten by an angle in degrees.
    Tilt(f32),
    Redeye(Vec<RedeyeRect>),
    Retouch(Vec<RetouchStroke>),
    Text(Vec<TextItem>),
    /// A one-click fix: each toggles its op on or off.
    Fix(Fix),
    ClearEdits,
    /// Set a video's trim, or remove it with `None`.
    Trim(Option<(i64, i64)>),
}

/// The parameters `effect_file` takes after the file id.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectArgs {
    pub name: String,
    pub amount: f32,
    pub color: Option<[u8; 3]>,
    pub center: Option<[f32; 2]>,
    pub radius: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fix {
    AutoLight,
    AutoColor,
    Enhance,
}

/// The `what` an edit that is applied from the panel reports under, for the
/// ones the panel counts as "saving".
pub fn is_panel_edit(what: &str) -> bool {
    matches!(what, "tune" | "effect" | "autolight" | "autocolor" | "enhance" | "clear" | "crop" | "tilt" | "redeye" | "retouch" | "text")
}

/// What a background thread reports back.
pub enum Event {
    Exif { id: i64, info: Box<ExifInfo>, place: Option<String> },
    Edits { id: i64, ops: Vec<EditOp> },
    /// A write came back with the file's new row.
    Row { what: &'static str, row: Box<FileRow> },
    Deleted(i64),
    Failed { id: i64, what: &'static str, message: String },
}

/// Whether Ctrl+Shift+Z can put `op` back: every op the viewer writes, each by
/// its own core command. An op this build does not know cannot be.
pub fn can_redo(op: &EditOp) -> bool {
    matches!(
        op,
        EditOp::Rotate { .. }
            | EditOp::Crop { .. }
            | EditOp::Tilt { .. }
            | EditOp::Redeye { .. }
            | EditOp::Retouch { .. }
            | EditOp::Text { .. }
            | EditOp::AutoLight
            | EditOp::AutoColor
            | EditOp::Enhance
            | EditOp::Tune { .. }
            | EditOp::Effect { .. }
    )
}

fn redo(state: &AppState, em: &EguiEmitter, id: i64, op: &EditOp) -> Result<FileRow, String> {
    match op {
        EditOp::Rotate { turns } => api::edits::rotate_file(state, em, id, *turns),
        EditOp::Crop { l, t, r, b } => api::edits::crop_file(state, em, id, *l, *t, *r, *b),
        EditOp::Tilt { angle } => api::edits::tilt_file(state, em, id, *angle),
        EditOp::Redeye { rects } => api::edits::redeye_file(state, em, id, rects.clone()),
        EditOp::Retouch { strokes } => api::edits::retouch_file(state, em, id, strokes.clone()),
        EditOp::Text { items } => api::edits::text_file(state, em, id, items.clone()),
        EditOp::AutoLight => api::edits::autolight_file(state, em, id),
        EditOp::AutoColor => api::edits::autocolor_file(state, em, id),
        EditOp::Enhance => api::edits::enhance_file(state, em, id),
        EditOp::Tune { fill, highlights, shadows, temperature } => api::edits::tune_file(state, em, id, *fill, *highlights, *shadows, *temperature),
        EditOp::Effect { name, amount, color, center, radius } => api::edits::effect_file(state, em, id, name.clone(), *amount, *color, *center, *radius),
        _ => Err("redo of this edit is not supported yet".to_owned()),
    }
}

pub struct Worker {
    jobs: mpsc::Sender<(i64, Action)>,
    pub events: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    ctx: egui::Context,
    state: Arc<AppState>,
}

impl Worker {
    pub fn new(ctx: &egui::Context, state: Arc<AppState>, emitter: EguiEmitter) -> Self {
        let (tx, events) = mpsc::channel();
        let (jobs, job_rx) = mpsc::channel::<(i64, Action)>();
        {
            let (tx, ctx, state, em) = (tx.clone(), ctx.clone(), Arc::clone(&state), emitter.clone());
            std::thread::spawn(move || {
                for (id, action) in job_rx {
                    for event in run(&state, &em, id, action) {
                        if tx.send(event).is_err() {
                            return;
                        }
                    }
                    ctx.request_repaint();
                }
            });
        }
        Worker { jobs, events, tx, ctx: ctx.clone(), state }
    }

    pub fn submit(&self, id: i64, action: Action) {
        let _ = self.jobs.send((id, action));
    }

    /// Read the EXIF block, and the place name for the photo's location (the
    /// row's own when it has one, else the EXIF one), off the UI thread.
    pub fn read_exif(&self, id: i64, row_loc: Option<(f64, f64)>) {
        let (tx, ctx, state) = (self.tx.clone(), self.ctx.clone(), Arc::clone(&self.state));
        std::thread::spawn(move || {
            let info = api::library::read_exif(&state, id).unwrap_or_else(|_| empty_exif());
            let place = row_loc.or(info.gps).and_then(|(lat, lon)| place_text(lat, lon));
            let _ = tx.send(Event::Exif { id, info: Box::new(info), place });
            ctx.request_repaint();
        });
    }

    pub fn read_edits(&self, id: i64) {
        let (tx, ctx, state) = (self.tx.clone(), self.ctx.clone(), Arc::clone(&self.state));
        std::thread::spawn(move || {
            match api::edits::get_edits(&state, id) {
                Ok(ops) => {
                    let _ = tx.send(Event::Edits { id, ops });
                }
                Err(message) => eprintln!("[egui] get_edits failed: {message}"),
            }
            ctx.request_repaint();
        });
    }
}

fn empty_exif() -> ExifInfo {
    ExifInfo { make: None, model: None, lens: None, exposure: None, aperture: None, iso: None, focal_length: None, datetime: None, gps: None, other: Vec::new() }
}

/// A latitude and longitude as text.
fn place_text(lat: f64, lon: f64) -> Option<String> {
    let p = api::places::place_name(lat, lon).ok().flatten()?;
    Some(match p.admin1 {
        Some(a) => format!("Near {}, {a} ({})", p.name, p.country),
        None => format!("Near {} ({})", p.name, p.country),
    })
}

fn run(state: &AppState, em: &EguiEmitter, id: i64, action: Action) -> Vec<Event> {
    let (what, result): (&'static str, Result<FileRow, String>) = match action {
        Action::Rotate(turns) => ("rotate", api::edits::rotate_file(state, em, id, turns)),
        Action::Undo => ("undo", api::edits::undo_edit(state, em, id)),
        Action::Redo(op) => ("redo", redo(state, em, id, &op)),
        Action::Tune([fill, highlights, shadows, temperature]) => {
            let result = api::edits::tune_file(state, em, id, fill, highlights, shadows, temperature);
            // Previews a drag left behind; committing keeps the one that became the render.
            let _ = api::edits::discard_tune_previews(state, id);
            ("tune", result)
        }
        Action::Crop([l, t, r, b]) => ("crop", api::edits::crop_file(state, em, id, l, t, r, b)),
        Action::Tilt(angle) => ("tilt", api::edits::tilt_file(state, em, id, angle)),
        Action::Redeye(rects) => ("redeye", api::edits::redeye_file(state, em, id, rects)),
        Action::Retouch(strokes) => {
            let result = api::edits::retouch_file(state, em, id, strokes);
            let _ = api::edits::discard_tune_previews(state, id);
            ("retouch", result)
        }
        Action::Text(items) => {
            let result = api::edits::text_file(state, em, id, items);
            let _ = api::edits::discard_tune_previews(state, id);
            ("text", result)
        }
        Action::Effect(a) => ("effect", api::edits::effect_file(state, em, id, a.name, a.amount, a.color, a.center, a.radius)),
        Action::Fix(Fix::AutoLight) => ("autolight", api::edits::autolight_file(state, em, id)),
        Action::Fix(Fix::AutoColor) => ("autocolor", api::edits::autocolor_file(state, em, id)),
        Action::Fix(Fix::Enhance) => ("enhance", api::edits::enhance_file(state, em, id)),
        Action::ClearEdits => ("clear", api::edits::clear_edits(state, em, id)),
        Action::Trim(trim) => ("trim", api::edits::trim_file(state, em, id, trim)),
        Action::Caption(text) => ("caption", api::metadata::set_caption(state, em, id, text)),
        Action::Delete => {
            return match api::library::delete_file(state, em, id) {
                Ok(()) => vec![Event::Deleted(id)],
                Err(message) => vec![Event::Failed { id, what: "delete", message }],
            };
        }
    };
    match result {
        Ok(row) => {
            let mut events = vec![Event::Row { what, row: Box::new(row) }];
            if what != "caption" {
                if let Ok(ops) = api::edits::get_edits(state, id) {
                    events.push(Event::Edits { id, ops });
                }
            }
            events
        }
        Err(message) => {
            let mut events = vec![Event::Failed { id, what, message }];
            // Whatever the log really is now, so the local copy catches up.
            if what != "caption" {
                if let Ok(ops) = api::edits::get_edits(state, id) {
                    events.push(Event::Edits { id, ops });
                }
            }
            events
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_can_be_redone_for_the_panel_edits() {
        assert!(can_redo(&EditOp::Tune { fill: 0.5, highlights: 0.0, shadows: 0.0, temperature: 0.0 }));
        assert!(can_redo(&EditOp::Effect { name: "glow".into(), amount: 1.0, color: None, center: None, radius: None }));
        assert!(can_redo(&EditOp::Enhance) && can_redo(&EditOp::AutoLight) && can_redo(&EditOp::AutoColor));
        assert!(can_redo(&EditOp::Redeye { rects: Vec::new() }));
        assert!(can_redo(&EditOp::Retouch { strokes: Vec::new() }));
        assert!(can_redo(&EditOp::Text { items: Vec::new() }));
        assert!(can_redo(&EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 }) && can_redo(&EditOp::Tilt { angle: 2.0 }));
    }

    #[test]
    fn only_panel_edits_count_as_saving() {
        for what in ["tune", "effect", "autolight", "autocolor", "enhance", "clear", "crop", "tilt", "redeye", "retouch", "text"] {
            assert!(is_panel_edit(what));
        }
        for what in ["rotate", "undo", "redo", "caption"] {
            assert!(!is_panel_edit(what));
        }
    }
}
