//! The edit tools that work on the photo itself: crop, straighten, red-eye,
//! retouch and text, and the effect centre marker. This file
//! holds each tool's state and its overlay: what is drawn over the photo and how
//! the pointer drives it. The control bars are in `tool_bars.rs`.
//!
//! Every overlay is handed the rect the photo is drawn in (zoom and pan
//! applied), and turns pointer positions into 0..1 fractions of it.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CursorIcon, Painter, Pos2, Rect, Response, Shape, Stroke, Vec2};
use qicasa_core::edits::{RedeyeRect, RetouchStroke, TextItem};

use super::geometry::*;
use super::tune::Shown;
use super::{Mode, Viewer};

/// How long a retouch preview waits after the last stroke change.
pub const RETOUCH_DEBOUNCE: Duration = Duration::from_millis(100);
/// How long a text preview waits after the last change.
pub const TEXT_DEBOUNCE: Duration = Duration::from_millis(150);
/// `REDEYE_MIN_SIZE`.
pub const REDEYE_MIN_SIZE: f32 = 0.005;
/// How long the retouch line and circles stay after a stroke.
const FLASH: Duration = Duration::from_millis(900);

const RED: Color32 = Color32::from_rgb(0xff, 0x40, 0x40);
const GREEN: Color32 = Color32::from_rgb(0x40, 0xff, 0x70);

/// What a mode shows besides the live photo: the render before its op, and for
/// retouch and text the preview core renders from the current content.
pub struct ModeView {
    pub gen: u64,
    /// The pre-op render (or its absence) has arrived.
    pub entered: bool,
    pub base: Option<Shown>,
    pub live: Option<Shown>,
    /// Sequence of the newest request, and of the newest one shown.
    pub sent: u64,
    pub shown: u64,
    /// When the content last changed and has not been sent yet.
    pub pending: Option<Instant>,
    /// The change that produced request `sent`.
    pub sent_at: Option<Instant>,
}

impl ModeView {
    pub fn new(gen: u64, entered: bool) -> Self {
        ModeView { gen, entered, base: None, live: None, sent: 0, shown: 0, pending: None, sent_at: None }
    }

    /// The live preview, else the pre-op render.
    pub fn display(&self) -> Option<&Shown> {
        self.live.as_ref().or(self.base.as_ref())
    }

    /// The content changed. With nothing to preview the old preview goes at once.
    pub fn changed(&mut self, now: Instant, want: bool) {
        if want {
            self.pending = Some(now);
        } else {
            self.pending = None;
            self.live = None;
            self.sent += 1;
            self.shown = self.sent;
        }
    }

    /// The sequence to request once the content has rested for `debounce`, or how long to wait.
    pub fn due(&mut self, now: Instant, debounce: Duration) -> Result<Option<u64>, Duration> {
        let Some(at) = self.pending else { return Ok(None) };
        let waited = now.duration_since(at);
        if waited < debounce {
            return Err(debounce - waited);
        }
        self.pending = None;
        self.sent += 1;
        self.sent_at = Some(at);
        Ok(Some(self.sent))
    }

    /// A change is waiting to be shown (`textPreviewPending`).
    pub fn preview_pending(&self) -> bool {
        self.pending.is_some() || self.sent != self.shown
    }
}

pub struct CropMode {
    pub mv: ModeView,
    pub rect: CropRect,
    pub rotate: bool,
    /// The drag in progress: the part held, the rect when it began and where the pointer was.
    drag: Option<(DragMode, CropRect, Pos2)>,
    /// The aspect and image shape the rect was last fitted for.
    fit_key: Option<(Option<u32>, Option<u32>)>,
}

impl CropMode {
    pub fn new(gen: u64, rect: CropRect) -> Self {
        CropMode { mv: ModeView::new(gen, false), rect, rotate: false, drag: None, fit_key: None }
    }
}

pub struct TiltMode {
    pub mv: ModeView,
    pub angle: f32,
}

pub struct RedeyeMode {
    pub mv: ModeView,
    pub rects: Vec<RedeyeRect>,
    /// The box being drawn: where the drag began and the box so far.
    draft: Option<([f32; 2], RedeyeRect)>,
}

impl RedeyeMode {
    pub fn new(gen: u64, rects: Vec<RedeyeRect>) -> Self {
        RedeyeMode { mv: ModeView::new(gen, true), rects, draft: None }
    }
}

pub struct RetouchMode {
    pub mv: ModeView,
    pub strokes: Vec<RetouchStroke>,
    /// The target of a stroke whose source has not been clicked yet.
    pub pending: Option<[f32; 2]>,
    flash: Option<(RetouchStroke, Instant)>,
}

impl RetouchMode {
    pub fn new(gen: u64, strokes: Vec<RetouchStroke>) -> Self {
        RetouchMode { mv: ModeView::new(gen, false), strokes, pending: None, flash: None }
    }
}

/// What the next new text item starts from (`textDefaults`).
#[derive(Clone, Copy)]
pub struct TextDefaults {
    pub size: f32,
    pub color: [u8; 3],
    pub bold: bool,
    pub outline: bool,
}

impl Default for TextDefaults {
    fn default() -> Self {
        TextDefaults { size: 0.08, color: [255, 255, 255], bold: false, outline: true }
    }
}

pub struct TextMode {
    pub mv: ModeView,
    pub items: Vec<TextItem>,
    pub sel: Option<usize>,
    /// The item being dragged and where the pointer was inside it.
    drag: Option<(usize, Vec2)>,
    /// The text box should take the keyboard on the next frame.
    pub focus: bool,
}

impl TextMode {
    pub fn new(gen: u64, items: Vec<TextItem>) -> Self {
        TextMode { mv: ModeView::new(gen, false), items, sel: None, drag: None, focus: false }
    }

    /// The items core is sent: blank ones are left out.
    pub fn sendable(&self) -> Vec<TextItem> {
        self.items.iter().filter(|i| !i.text.trim().is_empty()).cloned().collect()
    }
}

impl Mode {
    pub fn view_mut(&mut self) -> Option<&mut ModeView> {
        match self {
            Mode::Crop(m) => Some(&mut m.mv),
            Mode::Tilt(m) => Some(&mut m.mv),
            Mode::Redeye(m) => Some(&mut m.mv),
            Mode::Retouch(m) => Some(&mut m.mv),
            Mode::Text(m) => Some(&mut m.mv),
            _ => None,
        }
    }

    pub fn view(&self) -> Option<&ModeView> {
        match self {
            Mode::Crop(m) => Some(&m.mv),
            Mode::Tilt(m) => Some(&m.mv),
            Mode::Redeye(m) => Some(&m.mv),
            Mode::Retouch(m) => Some(&m.mv),
            Mode::Text(m) => Some(&m.mv),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Mode::None => "none",
            Mode::Tune(_) => "tune",
            Mode::Effects(_) => "effects",
            Mode::Crop(_) => "crop",
            Mode::Tilt(_) => "tilt",
            Mode::Redeye(_) => "redeye",
            Mode::Retouch(_) => "retouch",
            Mode::Text(_) => "text",
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────────

/// A pointer position as fractions of `rect`, kept inside it (`norm`).
pub fn norm(rect: Rect, p: Pos2) -> [f32; 2] {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return [0.0, 0.0];
    }
    [clamp((p.x - rect.left()) / rect.width(), 0.0, 1.0), clamp((p.y - rect.top()) / rect.height(), 0.0, 1.0)]
}

pub(super) fn at(rect: Rect, f: [f32; 2]) -> Pos2 {
    Pos2::new(rect.left() + f[0] * rect.width(), rect.top() + f[1] * rect.height())
}

/// A closed polyline round an ellipse, first point repeated.
fn ellipse(center: Pos2, rx: f32, ry: f32) -> Vec<Pos2> {
    const N: usize = 72;
    (0..=N)
        .map(|i| {
            let a = i as f32 / N as f32 * std::f32::consts::TAU;
            Pos2::new(center.x + rx * a.cos(), center.y + ry * a.sin())
        })
        .collect()
}

fn dashed(painter: &Painter, points: &[Pos2], stroke: Stroke) {
    painter.extend(Shape::dashed_line(points, stroke, 5.0, 3.0));
}

pub(super) fn dashed_rect(painter: &Painter, r: Rect, stroke: Stroke) {
    dashed(painter, &[r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()], stroke);
}

fn in_ellipse(p: Pos2, r: Rect) -> bool {
    let (rx, ry) = (r.width() / 2.0, r.height() / 2.0);
    if rx <= 0.0 || ry <= 0.0 {
        return false;
    }
    let (dx, dy) = ((p.x - r.center().x) / rx, (p.y - r.center().y) / ry);
    dx * dx + dy * dy <= 1.0
}

fn primary_pressed(ui: &egui::Ui) -> bool {
    ui.input(|i| i.pointer.primary_pressed())
}

fn latest(ui: &egui::Ui) -> Option<Pos2> {
    ui.input(|i| i.pointer.latest_pos())
}

/// Draw `tex` in `rect`, rotated about its centre by `tilt` (degrees, scale) and
/// clipped to `rect` when it is (the straighten preview).
pub fn paint_photo(painter: &Painter, tex: egui::TextureId, rect: Rect, tilt: Option<(f32, f32)>) {
    let full = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    let Some((deg, scale)) = tilt else {
        painter.image(tex, rect, full, Color32::WHITE);
        return;
    };
    let p = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    let (sin, cos) = deg.to_radians().sin_cos();
    let half = rect.size() / 2.0 * scale;
    let uv = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)];
    let corners = [Vec2::new(-half.x, -half.y), Vec2::new(half.x, -half.y), Vec2::new(half.x, half.y), Vec2::new(-half.x, half.y)];
    let mut mesh = egui::Mesh::with_texture(tex);
    for (c, uv) in corners.into_iter().zip(uv) {
        let rotated = Vec2::new(c.x * cos - c.y * sin, c.x * sin + c.y * cos);
        mesh.vertices.push(egui::epaint::Vertex { pos: rect.center() + rotated, uv, color: Color32::WHITE });
    }
    mesh.indices.extend([0, 1, 2, 0, 2, 3]);
    p.add(Shape::mesh(mesh));
}

// ── Crop ────────────────────────────────────────────────────────────────────

const HANDLES: [DragMode; 8] = [DragMode::NW, DragMode::N, DragMode::NE, DragMode::E, DragMode::SE, DragMode::S, DragMode::SW, DragMode::W];

fn handle_pos(r: Rect, mode: DragMode) -> Pos2 {
    let (cx, cy) = (r.center().x, r.center().y);
    match mode {
        DragMode::NW => r.left_top(),
        DragMode::N => Pos2::new(cx, r.top()),
        DragMode::NE => r.right_top(),
        DragMode::E => Pos2::new(r.right(), cy),
        DragMode::SE => r.right_bottom(),
        DragMode::S => Pos2::new(cx, r.bottom()),
        DragMode::SW => r.left_bottom(),
        DragMode::W => Pos2::new(r.left(), cy),
        DragMode::Move => r.center(),
    }
}

/// The handle under `p`, else the rect itself, else nothing. The handles are 12 px
/// squares drawn over the rect, so they win.
fn crop_hit(r: Rect, p: Pos2) -> Option<DragMode> {
    for mode in HANDLES {
        if Rect::from_center_size(handle_pos(r, mode), Vec2::splat(14.0)).contains(p) {
            return Some(mode);
        }
    }
    r.contains(p).then_some(DragMode::Move)
}

fn crop_cursor(mode: DragMode) -> CursorIcon {
    match mode {
        DragMode::Move => CursorIcon::Move,
        DragMode::N | DragMode::S => CursorIcon::ResizeVertical,
        DragMode::E | DragMode::W => CursorIcon::ResizeHorizontal,
        DragMode::NW | DragMode::SE => CursorIcon::ResizeNwSe,
        DragMode::NE | DragMode::SW => CursorIcon::ResizeNeSw,
    }
}

impl Viewer {
    /// Draw and drive the open tool's overlay over the photo at `rect`.
    pub(super) fn tool_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, resp: &Response) {
        match self.mode {
            Mode::Crop(_) => self.crop_overlay(ui, painter, rect, resp),
            Mode::Redeye(_) => self.redeye_overlay(ui, painter, rect, resp),
            Mode::Retouch(_) => self.retouch_overlay(ui, painter, rect, resp),
            Mode::Text(_) => self.text_overlay(ui, painter, rect, resp),
            Mode::Effects(_) => self.centre_overlay(ui, painter, rect, resp),
            _ => {}
        }
    }

    fn crop_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, resp: &Response) {
        let image_aspect = self.display().map(|(_, s, _)| s.x / s.y).filter(|a| a.is_finite() && *a > 0.0);
        let preset = self.crop_preset;
        let Mode::Crop(c) = &mut self.mode else { return };
        if !c.mv.entered {
            return;
        }
        let aspect = preset_aspect(preset, c.rotate, image_aspect);
        // A new preset, a rotate, or a new image shape re-fits the rect, centred, inside itself.
        let key = (aspect.map(f32::to_bits), image_aspect.map(f32::to_bits));
        if c.fit_key != Some(key) {
            if let (Some(a), Some(ia)) = (aspect, image_aspect) {
                c.rect = fit_rect_to_aspect(c.rect, a / ia);
            }
            c.fit_key = Some(key);
        }

        let screen = |r: &CropRect| Rect::from_min_max(at(rect, [r.l, r.t]), at(rect, [r.r, r.b]));
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(origin) = ui.input(|i| i.pointer.press_origin()).filter(|o| rect.expand(8.0).contains(*o)) {
                if let Some(mode) = crop_hit(screen(&c.rect), origin) {
                    c.drag = Some((mode, c.rect, origin));
                }
            }
        }
        if let Some((mode, start, origin)) = c.drag {
            if let Some(now) = latest(ui) {
                let (dx, dy) = ((now.x - origin.x) / rect.width(), (now.y - origin.y) / rect.height());
                // The preset's pixel aspect over the photo's own gives the rect's normalised aspect.
                let na = aspect.map(|a| a / (rect.width() / rect.height()));
                c.rect = drag_crop(start, mode, dx, dy, na);
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                c.drag = None;
            }
        }

        let r = screen(&c.rect);
        let clipped = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
        let dim = Color32::from_black_alpha(153);
        clipped.rect_filled(Rect::from_min_max(rect.min, Pos2::new(rect.right(), r.top())), 0.0, dim);
        clipped.rect_filled(Rect::from_min_max(Pos2::new(rect.left(), r.bottom()), rect.max), 0.0, dim);
        clipped.rect_filled(Rect::from_min_max(Pos2::new(rect.left(), r.top()), Pos2::new(r.left(), r.bottom())), 0.0, dim);
        clipped.rect_filled(Rect::from_min_max(Pos2::new(r.right(), r.top()), Pos2::new(rect.right(), r.bottom())), 0.0, dim);
        painter.rect_stroke(r, 0.0, Stroke::new(1.0, Color32::WHITE), egui::StrokeKind::Inside);
        for mode in HANDLES {
            let h = Rect::from_center_size(handle_pos(r, mode), Vec2::splat(12.0));
            painter.rect(h, 2.0, Color32::WHITE, Stroke::new(1.0, Color32::from_black_alpha(128)), egui::StrokeKind::Inside);
        }

        let held = c.drag.map(|d| d.0);
        let hover = latest(ui).filter(|_| resp.contains_pointer()).and_then(|p| crop_hit(r, p));
        ui.set_cursor_icon(held.or(hover).map_or(CursorIcon::Crosshair, crop_cursor));
    }

    // ── Red-eye ─────────────────────────────────────────────────────────────

    fn redeye_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, resp: &Response) {
        let Mode::Redeye(m) = &mut self.mode else { return };
        let boxes = |rects: &[RedeyeRect]| -> Vec<Rect> { rects.iter().map(|r| Rect::from_min_max(at(rect, [r.l, r.t]), at(rect, [r.r, r.b]))).collect() };
        let screen = boxes(&m.rects);
        // A drag that begins on empty photo draws a box; one that begins on a box does nothing.
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(o) = ui.input(|i| i.pointer.press_origin()).filter(|o| rect.contains(*o)) {
                if !screen.iter().any(|b| in_ellipse(o, *b)) {
                    let n = norm(rect, o);
                    m.draft = Some((n, RedeyeRect { l: n[0], t: n[1], r: n[0], b: n[1] }));
                }
            }
        }
        if let Some((start, _)) = m.draft {
            if let Some(p) = latest(ui) {
                let n = norm(rect, p);
                m.draft = Some((start, RedeyeRect { l: start[0].min(n[0]), t: start[1].min(n[1]), r: start[0].max(n[0]), b: start[1].max(n[1]) }));
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                if let Some((_, d)) = m.draft.take() {
                    if d.r - d.l >= REDEYE_MIN_SIZE && d.b - d.t >= REDEYE_MIN_SIZE {
                        m.rects.push(d);
                    }
                }
            }
        }
        // A click on a box removes it; the topmost (latest) one.
        if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                if let Some(i) = screen.iter().rposition(|b| in_ellipse(p, *b)) {
                    m.rects.remove(i);
                }
            }
        }
        let clipped = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
        let stroke = Stroke::new(2.0, RED);
        for b in boxes(&m.rects) {
            clipped.add(Shape::closed_line(ellipse(b.center(), b.width() / 2.0, b.height() / 2.0), stroke));
        }
        if let Some((_, d)) = &m.draft {
            let b = boxes(std::slice::from_ref(d))[0];
            dashed(&clipped, &ellipse(b.center(), b.width() / 2.0, b.height() / 2.0), stroke);
        }
        let over_box = latest(ui).is_some_and(|p| screen.iter().any(|b| in_ellipse(p, *b)));
        ui.set_cursor_icon(if over_box && m.draft.is_none() { CursorIcon::PointingHand } else { CursorIcon::Crosshair });
    }

    // ── Retouch ─────────────────────────────────────────────────────────────

    fn retouch_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, resp: &Response) {
        let radius = self.brush_r;
        let Mode::Retouch(m) = &mut self.mode else { return };
        if !m.mv.entered || rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        let aspect = rect.width() / rect.height();
        let circle = |center: [f32; 2], r: f32| -> (Pos2, f32, f32) {
            let (w, h) = brush_box(r, aspect);
            (at(rect, center), w * rect.width() / 2.0, h * rect.height() / 2.0)
        };
        let pointer = latest(ui).filter(|p| resp.contains_pointer() && rect.contains(*p));
        // The stroke is taken on the press.
        if let (true, Some(p)) = (primary_pressed(ui), pointer) {
            let click = norm(rect, p);
            match m.pending.take() {
                None => m.pending = Some(click),
                Some(target) => {
                    let stroke = RetouchStroke { x: target[0], y: target[1], sx: click[0], sy: click[1], r: radius };
                    m.strokes.push(stroke);
                    m.flash = Some((stroke, Instant::now()));
                    m.mv.changed(Instant::now(), true);
                }
            }
        }
        let clipped = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
        let dashed_circle = |c: (Pos2, f32, f32)| dashed(&clipped, &ellipse(c.0, c.1, c.2), Stroke::new(2.0, RED));
        let solid = |c: (Pos2, f32, f32), s: Stroke| {
            clipped.add(Shape::closed_line(ellipse(c.0, c.1, c.2), s));
        };
        if let Some(t) = m.pending {
            dashed_circle(circle(t, radius));
        }
        let hover = pointer.map(|p| norm(rect, p));
        match (m.pending, hover) {
            (Some(_), Some(h)) => solid(circle(h, radius), Stroke::new(2.0, GREEN)),
            (None, Some(h)) => {
                let c = circle(h, radius);
                solid(c, Stroke::new(3.5, Color32::from_black_alpha(128)));
                solid(c, Stroke::new(1.5, Color32::from_white_alpha(230)));
            }
            _ => {}
        }
        if let Some((s, at_time)) = m.flash {
            let left = FLASH.checked_sub(at_time.elapsed());
            match left {
                Some(left) => {
                    dashed_circle(circle([s.x, s.y], s.r));
                    solid(circle([s.sx, s.sy], s.r), Stroke::new(2.0, GREEN));
                    clipped.line_segment([at(rect, [s.sx, s.sy]), at(rect, [s.x, s.y])], Stroke::new(1.0, Color32::from_white_alpha(217)));
                    ui.ctx().request_repaint_after(left);
                }
                None => m.flash = None,
            }
        }
        // `cursor: none`: the brush circle is the cursor.
        if pointer.is_some() {
            ui.set_cursor_icon(CursorIcon::None);
        }
    }

    // ── Text ────────────────────────────────────────────────────────────────

    fn text_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, resp: &Response) {
        let defaults = self.text_defaults;
        let Mode::Text(m) = &mut self.mode else { return };
        if !m.mv.entered || rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        let pending = m.mv.preview_pending();
        // Each item's box and glyphs, sized from the photo's height as `size * 100cqh`.
        let layouts: Vec<(Rect, std::sync::Arc<egui::Galley>)> = m
            .items
            .iter()
            .map(|it| {
                let line = it.size * rect.height();
                let text = if it.text.is_empty() { "\u{a0}".to_owned() } else { it.text.clone() };
                let galley = painter.layout_no_wrap(text, egui::FontId::proportional((line / 1.15).max(1.0)), Color32::from_rgb(it.color[0], it.color[1], it.color[2]));
                let lines = it.text.split('\n').count().max(1) as f32;
                let size = Vec2::new(galley.size().x.max(1.5 * line / 1.15), lines * line);
                (Rect::from_center_size(at(rect, [it.x, it.y]), size), galley)
            })
            .collect();
        let pointer = latest(ui).filter(|p| resp.contains_pointer() && rect.contains(*p));
        if let (true, Some(p)) = (primary_pressed(ui), pointer) {
            let n = norm(rect, p);
            if let Some(i) = layouts.iter().rposition(|(b, _)| b.contains(p)) {
                m.sel = Some(i);
                m.focus = true;
                m.drag = Some((i, Vec2::new(m.items[i].x - n[0], m.items[i].y - n[1])));
            } else {
                // A click on empty photo adds an item, after dropping blank ones.
                m.items.retain(|it| !it.text.trim().is_empty());
                let mut item = TextItem { text: String::new(), x: n[0], y: n[1], size: defaults.size, color: defaults.color, bold: defaults.bold, outline: None };
                if defaults.outline {
                    item.outline = Some(outline_for(defaults.color));
                }
                m.items.push(item);
                m.sel = Some(m.items.len() - 1);
                m.focus = true;
                m.mv.changed(Instant::now(), !m.sendable().is_empty());
            }
        }
        if let Some((i, offset)) = m.drag {
            if let Some(p) = latest(ui) {
                let n = norm(rect, p);
                let moved = m.items.get_mut(i).is_some_and(|it| {
                    let (x, y) = (clamp(n[0] + offset.x, 0.0, 1.0), clamp(n[1] + offset.y, 0.0, 1.0));
                    let moved = (x, y) != (it.x, it.y);
                    (it.x, it.y) = (x, y);
                    moved
                });
                if moved {
                    let want = !m.sendable().is_empty();
                    m.mv.changed(Instant::now(), want);
                }
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                m.drag = None;
            }
        }

        let clipped = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
        for (i, it) in m.items.iter().enumerate() {
            let Some((b, galley)) = layouts.get(i) else { continue };
            // Only the selected item's glyphs, and only until the preview has caught up.
            if pending && Some(i) == m.sel {
                let top_left = b.center() - galley.size() / 2.0;
                if let Some(o) = it.outline {
                    let oc = Color32::from_rgb(o[0], o[1], o[2]);
                    let line = it.size * rect.height();
                    let outline = painter.layout_no_wrap(if it.text.is_empty() { "\u{a0}".to_owned() } else { it.text.clone() }, egui::FontId::proportional((line / 1.15).max(1.0)), oc);
                    for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0), (-1.0, -1.0), (1.0, 1.0), (-1.0, 1.0), (1.0, -1.0)] {
                        clipped.galley(top_left + Vec2::new(dx, dy), outline.clone(), oc);
                    }
                }
                clipped.galley(top_left, galley.clone(), Color32::WHITE);
            }
            let hovered = pointer.is_some_and(|p| b.contains(p));
            if Some(i) == m.sel {
                dashed_rect(&clipped, *b, Stroke::new(1.0, Color32::from_white_alpha(230)));
            } else if hovered {
                dashed_rect(&clipped, *b, Stroke::new(1.0, Color32::from_white_alpha(128)));
            }
        }
        let over = pointer.is_some_and(|p| layouts.iter().any(|(b, _)| b.contains(p)));
        ui.set_cursor_icon(if m.drag.is_some() || over { CursorIcon::Move } else { CursorIcon::Crosshair });
        if m.mv.pending.is_some() {
            ui.ctx().request_repaint_after(TEXT_DEBOUNCE);
        }
    }

    // ── Effect centre ───────────────────────────────────────────────────────

    /// The marker for an effect with a centre. A press on the photo sets the centre
    /// and a drag carries it.
    fn centre_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect, resp: &Response) {
        let Mode::Effects(e) = &mut self.mode else { return };
        if !e.selected_info().is_some_and(|i| i.uses_center) {
            e.centre_drag = false;
            return;
        }
        let pointer = latest(ui);
        if primary_pressed(ui) && resp.contains_pointer() && pointer.is_some_and(|p| rect.contains(p)) {
            e.centre_drag = true;
        }
        if e.centre_drag {
            if let Some(p) = pointer {
                e.center = norm(rect, p);
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                e.centre_drag = false;
            }
        }
        let c = at(rect, e.center);
        let stroke = Stroke::new(2.0, RED);
        painter.circle_stroke(c, 10.0, stroke);
        painter.line_segment([c - Vec2::new(0.0, 15.0), c + Vec2::new(0.0, 15.0)], stroke);
        painter.line_segment([c - Vec2::new(15.0, 0.0), c + Vec2::new(15.0, 0.0)], stroke);
        ui.set_cursor_icon(CursorIcon::Crosshair);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_positions_become_fractions_inside_the_photo() {
        let r = Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(200.0, 100.0));
        assert_eq!(norm(r, Pos2::new(200.0, 100.0)), [0.5, 0.5]);
        assert_eq!(norm(r, Pos2::new(0.0, 500.0)), [0.0, 1.0]);
    }

    #[test]
    fn a_handle_wins_over_the_rect_it_sits_on() {
        let r = Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(200.0, 100.0));
        assert_eq!(crop_hit(r, Pos2::new(102.0, 98.0)), Some(DragMode::NW));
        assert_eq!(crop_hit(r, Pos2::new(200.0, 101.0)), Some(DragMode::N));
        assert_eq!(crop_hit(r, Pos2::new(200.0, 150.0)), Some(DragMode::Move));
        assert_eq!(crop_hit(r, Pos2::new(10.0, 10.0)), None);
    }

    #[test]
    fn ellipse_hits_follow_the_curve() {
        let r = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(100.0, 100.0));
        assert!(in_ellipse(Pos2::new(50.0, 50.0), r));
        assert!(!in_ellipse(Pos2::new(2.0, 2.0), r));
    }

    #[test]
    fn a_mode_view_waits_for_the_content_to_rest() {
        let mut v = ModeView::new(1, true);
        let t0 = Instant::now();
        v.changed(t0, true);
        assert!(v.preview_pending());
        assert!(matches!(v.due(t0 + Duration::from_millis(40), RETOUCH_DEBOUNCE), Err(d) if d == Duration::from_millis(60)));
        assert_eq!(v.due(t0 + Duration::from_millis(100), RETOUCH_DEBOUNCE), Ok(Some(1)));
        // Sent but not shown yet.
        assert!(v.preview_pending());
        v.shown = 1;
        assert!(!v.preview_pending());
    }

    #[test]
    fn emptying_the_content_drops_the_preview_at_once() {
        let mut v = ModeView::new(1, true);
        v.sent = 3;
        v.shown = 3;
        v.changed(Instant::now(), false);
        assert_eq!((v.sent, v.shown), (4, 4));
        assert!(v.live.is_none() && !v.preview_pending());
    }
}
