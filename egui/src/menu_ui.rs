//! Draws `commands::Entry` lists as menu content, in the look of
//! a context menu: 12 px rows, hover fill, a check column when any
//! row is ticked, the shortcut flush right in muted text, a disabled row in
//! muted text with its reason on hover.

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Ui, Vec2};

use crate::commands::{Command, Entry, Item};
use crate::style::*;

const ROW_H: f32 = 24.0;
const MIN_W: f32 = 200.0;
const CHECK_W: f32 = 18.0;

/// Draw the entries; returns the command of the item clicked, if any (the menu is closed then).
pub fn show(ui: &mut Ui, entries: &[Entry]) -> Option<Command> {
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    let checks = entries.iter().any(|e| matches!(e, Entry::Item(Item { checked: Some(_), .. })));
    // A popup offers all the room there is; the menu is as wide as its widest row.
    let width = entries.iter().map(|e| entry_width(ui, e, checks)).fold(MIN_W, f32::max);
    ui.set_width(width);
    let mut picked = None;
    for entry in entries {
        match entry {
            Entry::Sep => {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 9.0), Sense::hover());
                ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, BORDER));
            }
            Entry::Item(item) => {
                let right = item.shortcut.as_deref();
                let (resp, rect) = row(ui, &item.label, right, item.checked, checks, item.off, false);
                let _ = rect;
                let resp = match (&item.hint, item.off) {
                    (Some(hint), None) => resp.on_hover_text(hint),
                    _ => resp,
                };
                if resp.clicked() && item.off.is_none() {
                    picked = Some(item.cmd);
                    ui.close();
                }
            }
            Entry::Sub { label, items, off } => {
                let (resp, _) = row(ui, label, None, None, checks, *off, true);
                if resp.has_focus() {
                    crate::menu_keys::MenuKeys::note_sub_focus(ui);
                }
                if off.is_none() {
                    if let Some(inner) = egui::containers::menu::SubMenu::new().show(ui, &resp, |ui| show(ui, items)) {
                        if let Some(cmd) = inner.inner {
                            picked = Some(cmd);
                            ui.close();
                        }
                    }
                }
            }
        }
    }
    picked
}

/// The room a row needs: padding, the check column, the label, a gap, then the shortcut or the caret.
fn entry_width(ui: &Ui, entry: &Entry, checks: bool) -> f32 {
    let text = |s: &str, size: f32| ui.painter().layout_no_wrap(s.to_owned(), FontId::proportional(size), TEXT).size().x;
    let lead = 14.0 + if checks { CHECK_W } else { 0.0 };
    match entry {
        Entry::Sep => 0.0,
        Entry::Item(i) => lead + text(&i.label, 12.0) + i.shortcut.as_deref().map_or(0.0, |s| 24.0 + text(s, 11.0)) + 14.0,
        Entry::Sub { label, .. } => lead + text(label, 12.0) + 24.0 + 14.0,
    }
}

/// A plain clickable row in a menu that is not built from `Entry`s (the People list's own menu).
pub fn plain(ui: &mut Ui, label: &str) -> bool {
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    let wanted = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(12.0), TEXT).size().x + 28.0;
    ui.set_width(wanted.max(MIN_W));
    let (resp, _) = row(ui, label, None, None, false, None, false);
    let clicked = resp.clicked();
    if clicked {
        ui.close();
    }
    clicked
}

/// One row. `off` is the reason it is disabled; `caret` draws the submenu arrow.
fn row(ui: &mut Ui, label: &str, shortcut: Option<&str>, checked: Option<bool>, check_column: bool, off: Option<&str>, caret: bool) -> (egui::Response, Rect) {
    let sense = if off.is_some() { Sense::hover() } else { Sense::click() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), sense);
    let enabled = off.is_none();
    let painter = ui.painter();
    if enabled && (resp.hovered() || resp.has_focus()) {
        painter.rect_filled(rect, 0.0, BG_HOVER);
    }
    let fg = if enabled { TEXT } else { TEXT_MUTED };
    let mut x = rect.left() + 14.0;
    if check_column {
        if checked == Some(true) {
            paint_check(painter, egui::pos2(x + 5.0, rect.center().y), fg);
        }
        x += CHECK_W;
    }
    painter.text(egui::pos2(x, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(12.0), fg);
    if caret {
        let c = egui::pos2(rect.right() - 14.0, rect.center().y);
        let s = Stroke::new(1.2, TEXT_MUTED);
        painter.line(vec![c + Vec2::new(-2.0, -3.5), c + Vec2::new(1.5, 0.0), c + Vec2::new(-2.0, 3.5)], s);
    } else if let Some(text) = shortcut {
        let colour = if enabled { TEXT_MUTED } else { TEXT_MUTED.gamma_multiply(0.6) };
        painter.text(egui::pos2(rect.right() - 14.0, rect.center().y), Align2::RIGHT_CENTER, text, FontId::proportional(11.0), colour);
    }
    let resp = match off {
        Some(why) => resp.on_hover_text(why),
        None => resp,
    };
    (resp, rect)
}

/// A tick drawn as two lines: the Unicode one is not in every font.
fn paint_check(painter: &egui::Painter, c: egui::Pos2, colour: Color32) {
    let s = Stroke::new(1.4, colour);
    painter.line(vec![c + Vec2::new(-4.0, 0.5), c + Vec2::new(-1.2, 3.5), c + Vec2::new(4.5, -3.5)], s);
}
