//! The two windowed surfaces of the People page: a grid of face tiles (a person, or one
//! cluster on its own) and a list of fixed-height rows (cluster cards, manual faces).

use std::ops::Range;

use eframe::egui::{self, Rect, Sense, Ui, UiBuilder, Vec2};
use qicasa_core::faces::db::FaceRow;

use super::widgets::*;
use super::{Cx, Ev};

/// Face grid side padding.
const SIDE: f32 = 20.0;

/// A grid of 96 px tiles in 106 px cells, `faces` in order. Only the rows on screen are
/// laid out. `controls` says which buttons a tile offers; a tile's open and button
/// presses come back as events; a double-click hands the viewer every face in the grid.
/// `detach` is what a tile's remove button does: move the face to a new cluster, or ignore it.
pub fn face_grid(ui: &mut Ui, salt: impl std::hash::Hash + std::fmt::Debug, faces: &[&FaceRow], detach: bool, controls: impl Fn(&FaceRow) -> Controls, cx: &mut Cx) {
    let width = ui.available_width() - 2.0 * SIDE;
    let cols = ((width / CELL).floor() as usize).max(1);
    let rows = faces.len().div_ceil(cols);
    let ids: Vec<i64> = faces.iter().map(|f| f.id).collect();
    let mut shown = 0..0;
    egui::ScrollArea::vertical().id_salt(salt).auto_shrink(false).show_rows(ui, CELL, rows, |ui, range| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        let w = ui.available_width();
        for r in range.clone() {
            let (row, _) = ui.allocate_exact_size(Vec2::new(w, CELL), Sense::hover());
            for c in 0..cols {
                let Some(face) = faces.get(r * cols + c) else { break };
                let rect = Rect::from_min_size(egui::pos2(row.left() + SIDE + c as f32 * CELL, row.top()), Vec2::splat(TILE));
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                let out = face_tile(ui, rect, face, controls(face), cx.tex, cx.frame, &mut cx.visible);
                tile_events(face, out, &ids, None, detach, cx);
            }
        }
        shown = range;
    });
    // Two screens below the visible rows, queued under the visible work.
    let ahead = shown.end..(shown.end + shown.len() * 2).min(rows);
    for r in ahead {
        for face in faces.iter().skip(r * cols).take(cols) {
            let key = crate::thumbs::face_key(face.id);
            if !cx.tex.has(key) && !cx.tex.failed(key) {
                cx.prefetch.push(cx.tex.face_job(face.id));
            }
        }
    }
}

/// Turn what a tile reported into page events. `cluster` is set for a card's strip, whose
/// viewer list is the whole cluster rather than the preview.
pub fn tile_events(face: &FaceRow, out: TileOut, siblings: &[i64], cluster: Option<i64>, detach: bool, cx: &mut Cx) {
    if out.open {
        cx.events.push(Ev::Open { face: face.clone(), siblings: siblings.to_vec(), cluster });
    }
    if out.keep {
        cx.events.push(Ev::Confirm(vec![face.id]));
    }
    if out.remove {
        // A wrong suggestion is a real face, so it gets its own fresh cluster (`move_face` to
        // nobody); on an unnamed face the button ignores it.
        cx.events.push(if detach { Ev::Move { face: face.id, to: None } } else { Ev::Ignore(vec![face.id]) });
    }
    if let Some(at) = out.move_to {
        cx.events.push(Ev::PickMove { face: face.id, at, exclude: face.person_id.filter(|_| face.person_name.is_some()) });
    }
}

/// A scrolling list of `total` rows `row_h` tall, `draw` called for each row on screen
/// with the row's rectangle. Returns the rows that were visible.
pub fn row_list(ui: &mut Ui, salt: impl std::hash::Hash + std::fmt::Debug, total: usize, row_h: f32, mut draw: impl FnMut(&mut Ui, usize, Rect)) -> Range<usize> {
    let mut shown = 0..0;
    egui::ScrollArea::vertical().id_salt(salt).auto_shrink(false).show_rows(ui, row_h, total, |ui, range| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        let w = ui.available_width();
        for i in range.clone() {
            let (row, _) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::hover());
            // A child of its own, so what a row does with its cursor cannot move the next row.
            let mut child = ui.new_child(UiBuilder::new().id_salt(i).max_rect(row));
            draw(&mut child, i, row);
        }
        shown = range;
    });
    shown
}
