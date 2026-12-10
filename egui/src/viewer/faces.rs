//! Face boxes over the photo, naming them, and drawing one by hand.
//!
//! The boxes show while the pointer is over the photo, or all the time while
//! the viewer was opened on a face (`highlight`) until the pointer moves. A
//! drag that starts on bare photo draws a new rectangle; a click on a label
//! names that face. Every core call runs on its own thread and answers over a
//! channel the viewer drains once per frame.

use std::sync::{mpsc, Arc};

use eframe::egui::{self, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Key, Margin, Modifiers, Painter, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Vec2};
use qicasa_core::api;
use qicasa_core::faces::db::{FaceRow, PersonRow};
use qicasa_core::AppState;

use super::tools::{at, dashed_rect, norm};
use super::Viewer;
use crate::library::EguiEmitter;
use crate::style::*;

/// A drawn rectangle smaller than this on either side is a slip of the mouse:
/// 12 points or 1.5% of the photo.
const MIN_SIDE_PX: f32 = 12.0;
const MIN_SIDE_FRAC: f32 = 0.015;
/// Face overlay name input: 160 wide, 12px text, 3px 8px padding.
const INPUT_W: f32 = 160.0;
const INPUT_H: f32 = 26.0;
/// The most suggestions listed under the name box.
const SUGGESTIONS: usize = 6;
const SUGGESTION_H: f32 = 24.0;
/// Face overlay error: the refusal wraps at this width.
const ERROR_W: f32 = 260.0;

/// A name box: the text, whether it has ever had the focus (losing it after
/// that cancels, as a blur does), and the suggestion list drawn last frame.
#[derive(Default)]
struct NameEdit {
    text: String,
    had_focus: bool,
    /// ArrowDown on an empty box opens the list, as a datalist does.
    open: bool,
    pick: Option<usize>,
    items: Vec<(Rect, String)>,
}

struct Naming {
    face_id: i64,
    edit: NameEdit,
}

enum Phase {
    /// The rubber band: where the drag began.
    Drawing([f32; 2]),
    Naming(NameEdit),
    /// `add_manual_face` refused; the message stays until Escape or a click away.
    Error(String),
}

struct Draft {
    rect: [f32; 4],
    phase: Phase,
    /// `add_manual_face` is running; Enter does nothing more.
    sending: bool,
}

enum Reply {
    Loaded { file: i64, seq: u64, rows: Vec<FaceRow> },
    Added { file: i64, result: Result<FaceRow, String> },
}

enum Input {
    Idle,
    Submit(String),
    Cancel,
}

pub struct Faces {
    state: Arc<AppState>,
    emitter: EguiEmitter,
    ctx: egui::Context,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    /// The photo `rows` belong to.
    file: Option<i64>,
    rows: Vec<FaceRow>,
    /// The newest `file_faces` read; an older answer is dropped.
    seq: u64,
    /// `Library::people_events` when the rows were last asked for.
    seen_events: usize,
    naming: Option<Naming>,
    draft: Option<Draft>,
    /// The face to show emphasised, with every box forced visible, until the pointer moves.
    highlight: Option<i64>,
    /// Where the last frame drew the refusal, so a click on it does not dismiss it.
    error_rect: Option<Rect>,
}

impl Faces {
    pub fn new(ctx: &egui::Context, state: Arc<AppState>, emitter: EguiEmitter) -> Self {
        let (tx, rx) = mpsc::channel();
        Faces {
            state,
            emitter,
            ctx: ctx.clone(),
            tx,
            rx,
            file: None,
            rows: Vec::new(),
            seq: 0,
            seen_events: 0,
            naming: None,
            draft: None,
            highlight: None,
            error_rect: None,
        }
    }

    /// Open on a face: its box is drawn emphasised and every box shows until the pointer moves.
    pub fn highlight(&mut self, face_id: i64) {
        self.highlight = Some(face_id);
    }

    /// Point at `file`: another photo drops the old boxes at once, so stale ones never
    /// show; a change in `events` (core said people changed) re-reads without clearing.
    pub fn follow(&mut self, file: i64, events: usize) {
        if self.file != Some(file) {
            // The highlight seeded at open survives the first photo and nothing after it.
            if self.file.is_some() {
                self.highlight = None;
            }
            self.file = Some(file);
            self.rows.clear();
            self.naming = None;
            self.draft = None;
            self.seen_events = events;
            self.read(file, None);
        } else if events != self.seen_events {
            self.seen_events = events;
            eprintln!("[egui] people changed: re-reading the faces of photo {file}");
            self.read(file, None);
        }
    }

    /// Read `file_faces`, after `name` has been applied when one is given.
    fn read(&mut self, file: i64, name: Option<(i64, String)>) {
        self.seq += 1;
        let seq = self.seq;
        let (state, emitter, tx, ctx) = (Arc::clone(&self.state), self.emitter.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            if let Some((face_id, name)) = name {
                if let Err(e) = api::faces::name_face(&state, &emitter, face_id, name) {
                    eprintln!("[egui] name_face failed: {e}");
                }
            }
            let rows = api::faces::file_faces(&state, file).unwrap_or_else(|e| {
                eprintln!("[egui] file_faces failed: {e}");
                Vec::new()
            });
            let _ = tx.send(Reply::Loaded { file, seq, rows });
            ctx.request_repaint();
        });
    }

    fn add(&mut self, file: i64, rect: [f32; 4], name: String) {
        let (state, emitter, tx, ctx) = (Arc::clone(&self.state), self.emitter.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let result = api::faces::add_manual_face(&state, &emitter, file, rect, name);
            let _ = tx.send(Reply::Added { file, result });
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) {
        while let Ok(reply) = self.rx.try_recv() {
            match reply {
                Reply::Loaded { file, seq, rows } => {
                    if Some(file) != self.file || seq != self.seq {
                        continue;
                    }
                    // A box that is gone takes its name box with it.
                    if self.naming.as_ref().is_some_and(|n| !rows.iter().any(|r| r.id == n.face_id)) {
                        self.naming = None;
                    }
                    self.rows = rows;
                }
                Reply::Added { file, result } => {
                    if Some(file) != self.file {
                        continue;
                    }
                    match result {
                        Ok(row) => {
                            match self.rows.iter_mut().find(|r| r.id == row.id) {
                                Some(have) => *have = row,
                                None => self.rows.push(row),
                            }
                            self.draft = None;
                        }
                        Err(message) => match &mut self.draft {
                            Some(d) => {
                                d.phase = Phase::Error(message);
                                d.sending = false;
                            }
                            None => eprintln!("[egui] add_manual_face refused: {message}"),
                        },
                    }
                }
            }
        }
    }

    /// A name box has the keyboard, so no viewer key runs.
    pub fn typing(&self) -> bool {
        self.naming.is_some() || matches!(&self.draft, Some(Draft { phase: Phase::Naming(_), .. }))
    }

    pub fn error_shown(&self) -> bool {
        matches!(&self.draft, Some(Draft { phase: Phase::Error(_), .. }))
    }

    /// Escape: close the name box or the refusal, whichever is open.
    pub fn escape(&mut self) {
        self.naming = None;
        self.draft = None;
    }

    /// A rectangle is being dragged out.
    pub fn drawing(&self) -> bool {
        matches!(&self.draft, Some(Draft { phase: Phase::Drawing(_), .. }))
    }

    pub fn summary(&self) -> String {
        let names: Vec<String> = self.rows.iter().map(|r| format!("{}:{}{}", r.id, r.person_name.as_deref().unwrap_or("-"), if r.manual { "*" } else { "" })).collect();
        let draft = match &self.draft {
            None => "none",
            Some(Draft { phase: Phase::Drawing(_), .. }) => "drawing",
            Some(Draft { phase: Phase::Naming(_), .. }) => "naming",
            Some(Draft { phase: Phase::Error(_), .. }) => "error",
        };
        format!("faces=[{}] naming={:?} draft={draft} highlight={:?}", names.join(","), self.naming.as_ref().map(|n| n.face_id), self.highlight)
    }

    fn start_naming(&mut self, face_id: i64) {
        self.naming = Some(Naming { face_id, edit: NameEdit::default() });
    }

    fn submit_face_name(&mut self, face_id: i64, name: String) {
        self.naming = None;
        if name.is_empty() {
            return;
        }
        if let Some(file) = self.file {
            self.read(file, Some((face_id, name)));
        }
    }

    fn submit_draft(&mut self, name: String) {
        let Some(file) = self.file else { return };
        let Some(d) = self.draft.as_mut() else { return };
        if d.sending {
            return;
        }
        if name.is_empty() {
            self.draft = None;
            return;
        }
        d.sending = true;
        let rect = d.rect;
        self.add(file, rect, name);
    }
}

fn white(alpha: u8) -> Color32 {
    Color32::from_white_alpha(alpha)
}

fn ordered(a: [f32; 2], b: [f32; 2]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]
}

fn screen(rect: Rect, r: [f32; 4]) -> Rect {
    Rect::from_min_max(at(rect, [r[0], r[1]]), at(rect, [r[2], r[3]]))
}

/// True for a rectangle too small to be a face (a slip of the mouse).
fn too_small(r: [f32; 4], photo: Rect) -> bool {
    let (w, h) = (r[2] - r[0], r[3] - r[1]);
    w * photo.width() < MIN_SIDE_PX || h * photo.height() < MIN_SIDE_PX || w < MIN_SIDE_FRAC || h < MIN_SIDE_FRAC
}

/// The named people whose name contains what was typed (an exact match is not offered again).
fn suggestions<'a>(people: &'a [PersonRow], typed: &str, open: bool) -> Vec<&'a str> {
    let typed = typed.trim().to_lowercase();
    if typed.is_empty() && !open {
        return Vec::new();
    }
    people
        .iter()
        .filter_map(|p| p.name.as_deref())
        .filter(|n| {
            let n = n.to_lowercase();
            n != typed && n.contains(&typed)
        })
        .take(SUGGESTIONS)
        .collect()
}

/// Face overlay label: black chip with white text; accent when hovered.
fn chip_rect(painter: &Painter, at: Pos2, text: &str, wrap: f32) -> (Rect, std::sync::Arc<egui::Galley>) {
    let galley = painter.layout(text.to_owned(), FontId::proportional(11.0), Color32::WHITE, wrap);
    (Rect::from_min_size(at, galley.size() + Vec2::new(14.0, 4.0)), galley)
}

fn paint_chip(painter: &Painter, rect: Rect, galley: std::sync::Arc<egui::Galley>, hovered: bool) {
    let fill = if hovered { ACCENT } else { Color32::from_black_alpha(191) };
    painter.rect_filled(rect, CornerRadius::same(3), fill);
    painter.galley(rect.min + Vec2::new(7.0, 2.0), galley, Color32::WHITE);
}

/// The name box with its suggestion list. Enter submits, a click elsewhere cancels
/// (Escape is taken by the viewer's key handler before this runs).
fn name_input(ui: &mut egui::Ui, at: Pos2, edit: &mut NameEdit, people: &[PersonRow]) -> Input {
    let id = Id::unique("viewer_face_name");
    let rect = Rect::from_min_size(at, Vec2::new(INPUT_W, INPUT_H));

    // A press on a suggestion names the face with it. It has to act on the press:
    // the same press takes the focus from the box, and a box that loses the focus
    // cancels, so waiting for the click would cancel first.
    let (pressed, pointer) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.latest_pos()));
    if let (true, Some(p)) = (pressed, pointer) {
        if let Some((_, name)) = edit.items.iter().find(|(r, _)| r.contains(p)) {
            return Input::Submit(name.trim().to_owned());
        }
    }

    let had_focus = ui.memory(|m| m.has_focus(id));
    let shown: Vec<String> = suggestions(people, &edit.text, edit.open).into_iter().map(str::to_owned).collect();
    if had_focus {
        // Taken here so the box does not move its caret with them.
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            edit.open = true;
            if !shown.is_empty() {
                edit.pick = Some(edit.pick.map_or(0, |p| (p + 1).min(shown.len() - 1)));
            }
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            edit.pick = edit.pick.and_then(|p| p.checked_sub(1));
        }
        // Enter on a highlighted suggestion fills the box; the next Enter submits.
        if let Some(name) = edit.pick.and_then(|p| shown.get(p)) {
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                edit.text = name.clone();
                edit.pick = None;
            }
        }
    }

    ui.painter().rect(rect, CornerRadius::same(3), BG_HEADER, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    let mut text = std::mem::take(&mut edit.text);
    let before = text.clone();
    let resp = ui.put(
        rect,
        egui::TextEdit::singleline(&mut text)
            .id(id)
            .frame(egui::Frame::NONE)
            .margin(Margin::symmetric(8, 5))
            .font(FontId::proportional(12.0))
            .text_color(TEXT)
            .hint_text(egui::RichText::new("Name this person").color(TEXT_MUTED)),
    );
    if text != before {
        edit.pick = None;
    }
    edit.text = text;
    if !edit.had_focus && !resp.has_focus() {
        resp.request_focus();
    }
    edit.had_focus |= resp.has_focus();

    // The list under the box. It is an area on top with a sense on each row, so a
    // press on a row is the row's and does not reach the photo underneath.
    let shown: Vec<String> = suggestions(people, &edit.text, edit.open).into_iter().map(str::to_owned).collect();
    edit.items.clear();
    if resp.has_focus() && !shown.is_empty() {
        let pick = edit.pick;
        let items = &mut edit.items;
        egui::Area::new(ui.scope_id().with("viewer_face_suggest")).order(egui::Order::Foreground).fixed_pos(rect.left_bottom() + Vec2::new(0.0, 2.0)).show(ui.ctx(), |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            for (n, name) in shown.iter().enumerate() {
                let (item, r) = ui.allocate_exact_size(Vec2::new(INPUT_W, SUGGESTION_H), Sense::click());
                let fill = if pick == Some(n) { BG_SELECTED } else if r.hovered() { BG_HOVER } else { BG_HEADER };
                let painter = ui.painter();
                painter.rect(item, CornerRadius::ZERO, fill, Stroke::new(1.0, BORDER), StrokeKind::Inside);
                painter.text(item.left_center() + Vec2::new(8.0, 0.0), Align2::LEFT_CENTER, name, FontId::proportional(12.0), TEXT);
                if r.hovered() {
                    ui.set_cursor_icon(CursorIcon::PointingHand);
                }
                items.push((item, name.clone()));
            }
        });
    }

    if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
        resp.request_focus();
        return Input::Submit(edit.text.trim().to_owned());
    }
    if edit.had_focus && !resp.has_focus() {
        return Input::Cancel;
    }
    Input::Idle
}

impl Viewer {
    /// Draw the face boxes over the photo at `rect` and run their gestures.
    /// `hover` is the box whose hover shows them (the wrap), already cut to the image area.
    pub(super) fn face_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, hover: Rect, resp: &Response, people: &[PersonRow]) {
        // The boxes belong to the photo in `self.row`; until its render is up the old photo is still drawn.
        if self.shown.as_ref().is_none_or(|s| s.id != self.row.id) || rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        let zoomed = self.zp.is_zoomed();
        let f = &mut self.faces;
        let (pointer, moved, primary_down, pressed, shift) = ui.input(|i| (i.pointer.latest_pos(), i.pointer.delta() != Vec2::ZERO, i.pointer.primary_down(), i.pointer.primary_pressed(), i.modifiers.shift));
        let over = |r: Rect| pointer.is_some_and(|p| r.contains(p));

        // A look at the photo ends the highlight from opening on a face.
        if f.highlight.is_some() && moved && over(hover) {
            f.highlight = None;
        }

        // Where each face's label (or name box) goes.
        let mut widgets: Vec<Rect> = Vec::new();
        let boxes: Vec<Rect> = f.rows.iter().map(|r| screen(rect, r.rect)).collect();
        for (row, b) in f.rows.iter().zip(&boxes) {
            let pos = b.left_bottom() + Vec2::new(0.0, 4.0);
            if f.naming.as_ref().is_some_and(|n| n.face_id == row.id) {
                widgets.push(Rect::from_min_size(pos, Vec2::new(INPUT_W, INPUT_H)));
            } else {
                widgets.push(chip_rect(painter, pos, row.person_name.as_deref().unwrap_or("Name this person"), f32::INFINITY).0);
            }
        }
        let draft_box = f.draft.as_ref().map(|d| screen(rect, d.rect));
        if let (Some(d), Some(b)) = (&f.draft, draft_box) {
            let pos = b.left_bottom() + Vec2::new(0.0, 4.0);
            match &d.phase {
                Phase::Naming(_) => widgets.push(Rect::from_min_size(pos, Vec2::new(INPUT_W, INPUT_H))),
                Phase::Error(m) => widgets.push(chip_rect(painter, pos, m, ERROR_W - 14.0).0),
                Phase::Drawing(_) => {}
            }
        }

        let visible = f.highlight.is_some() || f.naming.is_some() || f.draft.is_some() || over(hover) || widgets.iter().any(|w| over(*w));
        if !visible {
            return;
        }

        // The refusal goes on a click anywhere else.
        if f.error_shown() && pressed && !f.error_rect.is_some_and(over) {
            f.draft = None;
        }

        // A drag that starts on bare photo draws. Zoomed in, a plain drag pans, so Shift draws.
        if resp.drag_started_by(egui::PointerButton::Primary) && f.draft.is_none() && (!zoomed || shift) {
            let origin = ui.input(|i| i.pointer.press_origin());
            if let Some(o) = origin.filter(|o| rect.contains(*o) && hover.contains(*o) && !boxes.iter().chain(&widgets).any(|r| r.contains(*o))) {
                let n = norm(rect, o);
                f.draft = Some(Draft { rect: [n[0], n[1], n[0], n[1]], phase: Phase::Drawing(n), sending: false });
            }
        }
        if let Some(Draft { phase: Phase::Drawing(start), rect: r, .. }) = &mut f.draft {
            if let Some(p) = pointer {
                *r = ordered(*start, norm(rect, p));
            }
            if !primary_down {
                let drawn = *r;
                f.draft = (!too_small(drawn, rect)).then(|| Draft { rect: drawn, phase: Phase::Naming(NameEdit::default()), sending: false });
            }
        }

        let clipped = painter.clone();
        let paint_box = |b: Rect, stroke: Stroke, dashed: bool| {
            if dashed {
                dashed_rect(&clipped, b.shrink(stroke.width / 2.0), stroke);
            } else {
                clipped.rect_stroke(b, CornerRadius::same(2), stroke, StrokeKind::Inside);
            }
        };

        // Existing faces.
        let mut start_naming = None;
        let mut submit = None;
        let rows: Vec<(i64, bool, Option<String>)> = f.rows.iter().map(|r| (r.id, r.manual, r.person_name.clone())).collect();
        for (n, ((id, manual, name), b)) in rows.iter().zip(&boxes).enumerate() {
            let stroke = if f.highlight == Some(*id) { Stroke::new(4.0, ACCENT) } else { Stroke::new(2.0, white(217)) };
            paint_box(*b, stroke, *manual);
            if *manual {
                ui.interact(*b, Id::unique(("face_box", *id)), Sense::hover()).on_hover_text("Drawn by hand or imported from a tag");
            }
            let pos = b.left_bottom() + Vec2::new(0.0, 4.0);
            if let Some(nm) = f.naming.as_mut().filter(|nm| nm.face_id == *id) {
                match name_input(ui, pos, &mut nm.edit, people) {
                    Input::Submit(text) => submit = Some((*id, text)),
                    Input::Cancel => start_naming = Some(None),
                    Input::Idle => {}
                }
            } else {
                let (chip, galley) = chip_rect(painter, pos, name.as_deref().unwrap_or("Name this person"), f32::INFINITY);
                let r = ui.interact(widgets[n], Id::unique(("face_label", *id)), Sense::click());
                paint_chip(painter, chip, galley, r.hovered());
                if r.hovered() {
                    ui.set_cursor_icon(CursorIcon::PointingHand);
                }
                if r.clicked() {
                    start_naming = Some(Some(*id));
                }
            }
        }
        match (submit, start_naming) {
            (Some((id, text)), _) => f.submit_face_name(id, text),
            (None, Some(Some(id))) => f.start_naming(id),
            (None, Some(None)) => f.naming = None,
            _ => {}
        }

        // The rectangle being drawn or named.
        let mut draft_submit = None;
        let mut cancel_draft = false;
        let mut error_rect = None;
        if let (Some(d), Some(b)) = (&mut f.draft, draft_box) {
            paint_box(b, Stroke::new(2.0, white(217)), false);
            let pos = b.left_bottom() + Vec2::new(0.0, 4.0);
            match &mut d.phase {
                Phase::Drawing(_) => {}
                Phase::Naming(edit) => match name_input(ui, pos, edit, people) {
                    Input::Submit(text) => draft_submit = Some(text),
                    Input::Cancel => cancel_draft = !d.sending,
                    Input::Idle => {}
                },
                Phase::Error(message) => {
                    let (chip, galley) = chip_rect(painter, pos, message, ERROR_W - 14.0);
                    paint_chip(painter, chip, galley, false);
                    error_rect = Some(chip);
                }
            }
        }
        f.error_rect = error_rect;
        if let Some(text) = draft_submit {
            f.submit_draft(text);
        } else if cancel_draft {
            f.draft = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(id: i64, name: Option<&str>) -> PersonRow {
        PersonRow { id, name: name.map(str::to_owned), face_count: 1, suggested_count: 0, queued_count: 0, cover_face_id: 0 }
    }

    #[test]
    fn a_slip_of_the_mouse_is_dropped() {
        let photo = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 800.0));
        assert!(too_small([0.1, 0.1, 0.105, 0.3], photo));
        assert!(too_small([0.1, 0.1, 0.3, 0.1], photo));
        assert!(!too_small([0.1, 0.1, 0.2, 0.2], photo));
        // 1.5% of a small photo is under 12 points, so the points rule decides.
        assert!(too_small([0.1, 0.1, 0.2, 0.2], Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0))));
    }

    #[test]
    fn a_drawn_rect_is_ordered_whichever_way_it_was_dragged() {
        assert_eq!(ordered([0.6, 0.7], [0.2, 0.3]), [0.2, 0.3, 0.6, 0.7]);
    }

    #[test]
    fn suggestions_match_anywhere_and_skip_an_exact_match() {
        let people = vec![person(1, Some("person_a")), person(2, None), person(3, Some("Person_B")), person(4, Some("other"))];
        assert_eq!(suggestions(&people, "son", false), vec!["person_a", "Person_B"]);
        assert_eq!(suggestions(&people, "PERSON_A", false), Vec::<&str>::new());
        assert!(suggestions(&people, "", false).is_empty());
        assert_eq!(suggestions(&people, "", true).len(), 3);
    }
}
