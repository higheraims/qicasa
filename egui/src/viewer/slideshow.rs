//! The slideshow mode of the viewer: the same photo area, with Picasa's transport bar
//! in place of the info panel. It opens paused with the bar showing; Play starts the display-time countdown, which begins only once the photo
//! is on screen, so a slow decode does not eat into it. While playing, the bar and the
//! pointer hide three seconds after the pointer last moved and come back on a move.
//! Left and Right step and pause, Space plays or pauses, Escape or Exit closes the viewer,
//! which hands the shown photo back to the page that opened it.
//!
//! The interval (1 to 60 s) and the captions switch are kept across runs.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use super::Viewer;
use crate::library::Library;

pub const INTERVAL_MIN: u32 = 1;
pub const INTERVAL_MAX: u32 = 60;
pub const INTERVAL_DEFAULT: u32 = 4;

/// How long the bar stays after the pointer stops.
const HIDE_AFTER: Duration = Duration::from_secs(3);

static INTERVAL: AtomicU32 = AtomicU32::new(INTERVAL_DEFAULT);
static CAPTIONS: AtomicBool = AtomicBool::new(true);

/// The saved display time and captions switch, for the next slideshow and for the ui file.
pub fn saved() -> (u32, bool) {
    (INTERVAL.load(Ordering::Relaxed), CAPTIONS.load(Ordering::Relaxed))
}

/// Start from what the last run saved. An interval outside 1 to 60 is clamped.
pub fn restore(interval: u32, captions: bool) {
    INTERVAL.store(clamp_interval(i64::from(interval)), Ordering::Relaxed);
    CAPTIONS.store(captions, Ordering::Relaxed);
}

pub fn clamp_interval(seconds: i64) -> u32 {
    seconds.clamp(i64::from(INTERVAL_MIN), i64::from(INTERVAL_MAX)) as u32
}

/// The index after `at` in a list of `len`, looping at the end.
pub fn next_wrapping(at: usize, len: usize) -> usize {
    if len == 0 { 0 } else { (at + 1) % len }
}

/// Height of the bar's row: the Play disc, the tallest control. The row is this tall
/// from the start, so every control is centred on the same line.
const BAR_H: f32 = 44.0;

pub struct Slideshow {
    pub playing: bool,
    pub bar_visible: bool,
    pub captions: bool,
    pub interval: u32,
    /// The photo whose countdown is running, and when it ends.
    deadline: Option<(i64, Instant)>,
    /// When the bar goes, while playing; set by a pointer move.
    hide_at: Option<Instant>,
}

impl Slideshow {
    pub fn new() -> Self {
        let (interval, captions) = saved();
        Slideshow { playing: false, bar_visible: true, captions, interval, deadline: None, hide_at: None }
    }

    /// Play or pause. Pausing shows the bar at once.
    pub fn toggle(&mut self) {
        self.playing = !self.playing;
        self.deadline = None;
        if !self.playing {
            self.bar_visible = true;
            self.hide_at = None;
        }
    }

    pub fn pause(&mut self) {
        if self.playing {
            self.toggle();
        }
    }

    /// Drop the countdown: the photo on screen is a video, which sets its own time.
    pub fn clear_deadline(&mut self) {
        self.deadline = None;
    }

    pub fn set_interval(&mut self, seconds: u32) {
        self.interval = clamp_interval(i64::from(seconds));
        INTERVAL.store(self.interval, Ordering::Relaxed);
        // The photo on screen gets a fresh countdown at the new length.
        self.deadline = None;
    }

    pub fn set_captions(&mut self, on: bool) {
        self.captions = on;
        CAPTIONS.store(on, Ordering::Relaxed);
    }

    /// The pointer moved over the show: the bar comes back, and while playing goes again after a pause.
    pub fn pointer_moved(&mut self, now: Instant) {
        if self.playing {
            self.bar_visible = true;
            self.hide_at = Some(now + HIDE_AFTER);
        }
    }

    /// Hide the bar once its time is up. Returns how long until it is.
    pub fn tick_bar(&mut self, now: Instant) -> Option<Duration> {
        let at = self.hide_at.filter(|_| self.playing)?;
        if now >= at {
            self.bar_visible = false;
            self.hide_at = None;
            None
        } else {
            Some(at - now)
        }
    }

    /// Advance the countdown for photo `current`, which is `ready` once it is on screen.
    /// `Some(true)` when it is time for the next photo; the second value is how long
    /// until the next check.
    pub fn tick_timer(&mut self, now: Instant, current: i64, ready: bool, count: usize) -> (bool, Option<Duration>) {
        // A single photo has nowhere to go.
        if !self.playing || count <= 1 {
            self.deadline = None;
            return (false, None);
        }
        match self.deadline {
            Some((id, at)) if id == current => {
                if now >= at {
                    self.deadline = None;
                    (true, None)
                } else {
                    (false, Some(at - now))
                }
            }
            _ if ready => {
                let wait = Duration::from_secs(u64::from(self.interval));
                self.deadline = Some((current, now + wait));
                (false, Some(wait))
            }
            _ => {
                self.deadline = None;
                (false, None)
            }
        }
    }
}

impl Default for Slideshow {
    fn default() -> Self {
        Self::new()
    }
}

// ── The viewer's side ───────────────────────────────────────────────────────

impl Viewer {
    /// Switch to the slideshow chrome on the photo that is up (View > Slideshow from the viewer).
    /// An edit mode in progress keeps the viewer as it is.
    pub fn start_slideshow(&mut self) {
        if self.slideshow.is_some() || self.editing() {
            return;
        }
        self.zp.reset();
        self.slideshow = Some(Slideshow::new());
    }

    /// Text for the smoke script's `log` line.
    pub(super) fn slideshow_summary(&self) -> String {
        match &self.slideshow {
            None => "slideshow=off".to_owned(),
            Some(s) => format!("slideshow=on playing={} bar={} interval={} captions={}", s.playing, s.bar_visible, s.interval, s.captions),
        }
    }

    /// Run the countdown and the bar's hide timer for this frame.
    pub(super) fn drive_slideshow(&mut self, ctx: &egui::Context, lib: &Library) {
        let Some(show) = self.slideshow.as_mut() else { return };
        let now = Instant::now();
        let moved = ctx.input(|i| i.pointer.delta() != Vec2::ZERO && i.pointer.hover_pos().is_some_and(|p| self.frame_area.contains(p)));
        if moved {
            show.pointer_moved(now);
        }
        let mut wake = show.tick_bar(now);
        let (advance, until) = match self.video.as_mut() {
            // A video plays while the show plays, and the show moves on when it ends. One that
            // cannot play gets the display time like a photo.
            Some(player) if player.error().is_none() => {
                if player.is_playing() != show.playing && !player.ended() {
                    player.set_playing(show.playing);
                }
                show.clear_deadline();
                (show.playing && player.ended() && self.ids.len() > 1, None)
            }
            video => {
                let ready = video.is_some() || self.shown.as_ref().is_some_and(|s| s.id == self.row.id);
                show.tick_timer(now, self.row.id, ready, self.ids.len())
            }
        };
        wake = [wake, until].into_iter().flatten().min();
        if advance {
            let to = next_wrapping(self.index, self.ids.len());
            self.go_to(lib, to as i64);
            // This frame has already checked for a photo to show. A neighbour loaded
            // ahead of time is ready at once, and no load finishing would wake the
            // app, so ask for the frame that shows it.
            ctx.request_repaint();
        }
        if let Some(wait) = wake {
            ctx.request_repaint_after(wait);
        }
    }

    /// The bar, the caption strip, and the hidden pointer, over the photo.
    pub(super) fn slideshow_overlay(&mut self, ctx: &egui::Context, lib: &mut Library) {
        let Some(show) = self.slideshow.as_ref() else { return };
        let (visible, captions, playing, interval) = (show.bar_visible, show.captions, show.playing, show.interval);
        let area = self.frame_area;
        let opacity = ctx.animate_bool_with_time(egui::Id::unique("slideshow_bar_fade"), visible, 0.2);
        if captions {
            if let Some(text) = self.row.caption.as_deref().filter(|c| !c.is_empty()) {
                self.caption_strip(ctx, area, text);
            }
        }
        let mut act = Act::None;
        if opacity > 0.01 {
            let writable = self.current_error().is_none();
            let rotatable = writable && self.video.is_none();
            let starred = self.row.rating > 0;
            let has_caption = self.row.caption.as_deref().is_some_and(|c| !c.is_empty());
            let at = Pos2::new(area.center().x, area.bottom() - 20.0);
            egui::Area::new(egui::Id::unique("slideshow_bar")).order(egui::Order::Foreground).pivot(Align2::CENTER_BOTTOM).fixed_pos(at).interactable(visible).show(ctx, |ui| {
                ui.set_opacity(opacity);
                egui::Frame::new().fill(Color32::from_rgba_unmultiplied(40, 40, 40, 204)).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::symmetric(18, 10)).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    // Not `ui.horizontal`: its row starts one control high and grows, so
                    // controls before the Play disc would be centred higher than those after.
                    let size = Vec2::new(ui.available_size_before_wrap().x, BAR_H);
                    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        act = bar(ui, Bar { playing, starred, captions, has_caption, interval, writable, rotatable });
                    });
                });
            });
        }
        match act {
            Act::None => {}
            Act::Exit => self.closing = true,
            Act::Rotate(turns) => self.rotate_by(turns),
            Act::Prev => self.go_to(lib, self.index as i64 - 1),
            Act::Next => self.go_to(lib, self.index as i64 + 1),
            Act::Play => {
                if let Some(s) = self.slideshow.as_mut() {
                    s.toggle();
                }
            }
            Act::Star => self.star(lib),
            Act::Captions => {
                if let Some(s) = self.slideshow.as_mut() {
                    s.set_captions(!captions);
                }
            }
            Act::Interval(by) => {
                if let Some(s) = self.slideshow.as_mut() {
                    s.set_interval(clamp_interval(i64::from(interval) + i64::from(by)));
                }
            }
        }
        // Hide the cursor: no pointer over a playing show whose bar is gone.
        if playing && !visible && self.frame_area.contains(ctx.input(|i| i.pointer.hover_pos()).unwrap_or(Pos2::ZERO)) {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
    }

    /// Slideshow caption: centred above the bar, over a dim chip.
    fn caption_strip(&self, ctx: &egui::Context, area: Rect, text: &str) {
        let at = Pos2::new(area.center().x, area.bottom() - 92.0);
        egui::Area::new(egui::Id::unique("slideshow_caption")).order(egui::Order::Foreground).pivot(Align2::CENTER_BOTTOM).fixed_pos(at).interactable(false).show(ctx, |ui| {
            egui::Frame::new().fill(Color32::from_black_alpha(140)).corner_radius(CornerRadius::same(4)).inner_margin(egui::Margin::symmetric(16, 6)).show(ui, |ui| {
                ui.set_max_width(area.width() * 0.7 - 32.0);
                ui.add(egui::Label::new(egui::RichText::new(text).size(14.0).color(Color32::WHITE)).wrap());
            });
        });
    }
}

enum Act {
    None,
    Exit,
    Rotate(u8),
    Prev,
    Next,
    Play,
    Star,
    Captions,
    /// Change the display time by this many seconds.
    Interval(i32),
}

struct Bar {
    playing: bool,
    starred: bool,
    captions: bool,
    /// The photo on screen has a caption to show.
    has_caption: bool,
    interval: u32,
    writable: bool,
    /// Not for a video, which takes no rotation.
    rotatable: bool,
}

const WHITE: Color32 = Color32::WHITE;
const HOVER: Color32 = Color32::from_rgba_premultiplied(36, 36, 36, 36);
const GOLD: Color32 = Color32::from_rgb(0xff, 0xd2, 0x4d);

/// One round-cornered button of the bar: a hover wash, then whatever `paint` draws.
fn tool(ui: &mut egui::Ui, size: Vec2, enabled: bool, tip: &str, paint: impl FnOnce(&egui::Painter, Rect, Color32)) -> bool {
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(6), HOVER);
    }
    paint(ui.painter(), rect, if enabled { WHITE } else { WHITE.gamma_multiply(0.35) });
    resp.on_hover_text(tip).clicked() && enabled
}

fn bar(ui: &mut egui::Ui, b: Bar) -> Act {
    let mut act = Act::None;
    // Exit: an arrow and the word.
    if tool(ui, Vec2::new(70.0, 30.0), true, "Exit slideshow (Esc)", |p, r, c| {
        p.text(r.left_center() + Vec2::new(10.0, 0.0), Align2::LEFT_CENTER, "\u{2190}", FontId::proportional(16.0), c);
        p.text(r.left_center() + Vec2::new(30.0, 0.0), Align2::LEFT_CENTER, "Exit", FontId::proportional(13.0), c);
    }) {
        act = Act::Exit;
    }
    let glyph = |glyph: &'static str| move |p: &egui::Painter, r: Rect, c: Color32| {
        p.text(r.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(18.0), c);
    };
    ui.spacing_mut().item_spacing.x = 2.0;
    if tool(ui, Vec2::new(36.0, 32.0), b.rotatable, "Rotate counter-clockwise (Ctrl+Shift+R)", glyph("\u{27f2}")) {
        act = Act::Rotate(3);
    }
    if tool(ui, Vec2::new(36.0, 32.0), b.rotatable, "Rotate clockwise (Ctrl+R)", glyph("\u{27f3}")) {
        act = Act::Rotate(1);
    }
    ui.spacing_mut().item_spacing.x = 10.0;
    if tool(ui, Vec2::new(36.0, 32.0), true, "Previous photo (Left)", |p, r, c| triangle(p, r.center(), false, 7.0, c)) {
        act = Act::Prev;
    }
    // Play and pause: a 44 px disc.
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::click());
    let wash = if resp.hovered() { 77 } else { 41 };
    ui.painter().circle_filled(rect.center(), 22.0, Color32::from_white_alpha(wash));
    if b.playing {
        for dx in [-4.5, 4.5] {
            ui.painter().rect_filled(Rect::from_center_size(rect.center() + Vec2::new(dx, 0.0), Vec2::new(4.0, 15.0)), CornerRadius::same(1), WHITE);
        }
    } else {
        triangle(ui.painter(), rect.center() + Vec2::new(1.5, 0.0), true, 8.0, WHITE);
    }
    if resp.on_hover_text(if b.playing { "Pause (Space)" } else { "Play (Space)" }).clicked() {
        act = Act::Play;
    }
    if tool(ui, Vec2::new(36.0, 32.0), true, "Next photo (Right)", |p, r, c| triangle(p, r.center(), true, 7.0, c)) {
        act = Act::Next;
    }
    if tool(ui, Vec2::new(36.0, 32.0), b.writable, if b.starred { "Unstar (Ctrl+8)" } else { "Star (Ctrl+8)" }, |p, r, c| {
        let colour = if b.starred { GOLD } else { c };
        let m = r.center();
        let pts: Vec<Pos2> = (0..10)
            .map(|i| {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let rr = if i % 2 == 0 { 9.0 } else { 9.0 * 0.42 };
                Pos2::new(m.x + rr * a.cos(), m.y + rr * a.sin() + 0.5)
            })
            .collect();
        if b.starred {
            p.add(egui::Shape::convex_polygon(pts, colour, Stroke::NONE));
        } else {
            p.add(egui::Shape::closed_line(pts, Stroke::new(1.4, colour)));
        }
    }) {
        act = Act::Star;
    }
    // Captions: a speech bubble, filled while captions are on and an outline while
    // off. It is dimmed on a photo with no caption, where the switch shows nothing,
    // but it still works.
    let tip = match (b.captions, b.has_caption) {
        (true, true) => "Hide captions",
        (false, true) => "Show captions",
        (true, false) => "Hide captions (this photo has none)",
        (false, false) => "Show captions (this photo has none)",
    };
    if tool(ui, Vec2::new(36.0, 32.0), true, tip, |p, r, c| {
        let c = if b.has_caption { c } else { c.gamma_multiply(0.35) };
        let m = r.center();
        let body = Rect::from_center_size(m + Vec2::new(0.0, -1.0), Vec2::new(18.0, 13.0));
        let tail = vec![Pos2::new(m.x - 4.0, body.bottom()), Pos2::new(m.x - 6.0, body.bottom() + 4.0), Pos2::new(m.x, body.bottom())];
        if b.captions {
            p.rect_filled(body, CornerRadius::same(3), c);
            p.add(egui::Shape::convex_polygon(tail, c, Stroke::NONE));
        } else {
            p.rect_stroke(body, CornerRadius::same(3), Stroke::new(1.4, c), egui::StrokeKind::Inside);
            p.add(egui::Shape::closed_line(tail, Stroke::new(1.4, c)));
        }
    }) {
        act = Act::Captions;
    }
    // Display Time: a label over a stepper.
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(egui::RichText::new("Display Time").size(11.0).color(Color32::from_white_alpha(178)));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let step = |ui: &mut egui::Ui, text: &'static str, tip: &str| {
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
                ui.painter().rect_filled(rect, CornerRadius::same(4), Color32::from_white_alpha(if resp.hovered() { 71 } else { 36 }));
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(13.0), WHITE);
                resp.on_hover_text(tip).clicked()
            };
            if step(ui, "\u{2212}", "Shorter display time") {
                act = Act::Interval(-1);
            }
            let text = format!("{} second{}", b.interval, if b.interval == 1 { "" } else { "s" });
            let (rect, _) = ui.allocate_exact_size(Vec2::new(64.0, 20.0), Sense::hover());
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(11.0), WHITE);
            if step(ui, "+", "Longer display time") {
                act = Act::Interval(1);
            }
        });
    });
    act
}

/// A filled triangle pointing right (`forward`) or left, `half` px from the centre to each side.
fn triangle(p: &egui::Painter, c: Pos2, forward: bool, half: f32, colour: Color32) {
    let s = if forward { 1.0 } else { -1.0 };
    p.add(egui::Shape::convex_polygon(vec![Pos2::new(c.x - s * half * 0.7, c.y - half), Pos2::new(c.x - s * half * 0.7, c.y + half), Pos2::new(c.x + s * half, c.y)], colour, Stroke::NONE));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The saved prefs are process-wide, so the tests that write them take turns.
    static PREFS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn at(secs: u64) -> Instant {
        // A fixed origin per test keeps the arithmetic readable.
        static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *ORIGIN.get_or_init(Instant::now) + Duration::from_secs(secs)
    }

    fn playing(interval: u32) -> Slideshow {
        let mut s = Slideshow { playing: false, bar_visible: true, captions: true, interval, deadline: None, hide_at: None };
        s.toggle();
        s
    }

    #[test]
    fn it_opens_paused_with_the_bar_showing() {
        let _turn = PREFS.lock().unwrap_or_else(|e| e.into_inner());
        let s = Slideshow::new();
        assert!(!s.playing && s.bar_visible);
    }

    #[test]
    fn intervals_stay_between_one_and_sixty() {
        assert_eq!(clamp_interval(0), 1);
        assert_eq!(clamp_interval(-9), 1);
        assert_eq!(clamp_interval(4), 4);
        assert_eq!(clamp_interval(61), 60);
        assert_eq!(clamp_interval(10_000), 60);
    }

    #[test]
    fn the_list_loops_at_the_end() {
        assert_eq!(next_wrapping(0, 3), 1);
        assert_eq!(next_wrapping(2, 3), 0);
        assert_eq!(next_wrapping(0, 1), 0);
        assert_eq!(next_wrapping(0, 0), 0);
    }

    #[test]
    fn the_countdown_starts_only_when_the_photo_is_on_screen() {
        let mut s = playing(4);
        assert_eq!(s.tick_timer(at(0), 7, false, 3), (false, None));
        assert_eq!(s.tick_timer(at(1), 7, true, 3), (false, Some(Duration::from_secs(4))));
        assert_eq!(s.tick_timer(at(3), 7, true, 3), (false, Some(Duration::from_secs(2))));
        assert_eq!(s.tick_timer(at(5), 7, true, 3), (true, None));
        // The next photo has to load before its own countdown starts.
        assert_eq!(s.tick_timer(at(5), 8, false, 3), (false, None));
        assert_eq!(s.tick_timer(at(6), 8, true, 3), (false, Some(Duration::from_secs(4))));
    }

    #[test]
    fn a_single_photo_or_a_pause_never_advances() {
        let mut s = playing(1);
        assert_eq!(s.tick_timer(at(0), 7, true, 1), (false, None));
        assert_eq!(s.tick_timer(at(100), 7, true, 1), (false, None));
        let mut s = playing(1);
        s.tick_timer(at(0), 7, true, 3);
        s.toggle();
        assert_eq!(s.tick_timer(at(100), 7, true, 3), (false, None));
    }

    #[test]
    fn changing_the_interval_restarts_the_countdown() {
        let _turn = PREFS.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = playing(4);
        s.tick_timer(at(0), 7, true, 3);
        s.set_interval(10);
        assert_eq!(s.interval, 10);
        assert_eq!(s.tick_timer(at(20), 7, true, 3), (false, Some(Duration::from_secs(10))));
        s.set_interval(0);
        assert_eq!(s.interval, 1);
        s.set_interval(4);
    }

    #[test]
    fn the_bar_hides_three_seconds_after_the_last_pointer_move_while_playing() {
        let mut s = playing(4);
        // No move yet: the bar stays until the pointer moves.
        assert_eq!(s.tick_bar(at(0)), None);
        assert!(s.bar_visible);
        s.pointer_moved(at(0));
        assert_eq!(s.tick_bar(at(2)), Some(Duration::from_secs(1)));
        s.pointer_moved(at(2));
        assert_eq!(s.tick_bar(at(4)), Some(Duration::from_secs(1)));
        assert_eq!(s.tick_bar(at(5)), None);
        assert!(!s.bar_visible);
        s.pointer_moved(at(6));
        assert!(s.bar_visible);
    }

    #[test]
    fn pausing_shows_the_bar_and_a_move_while_paused_changes_nothing() {
        let mut s = playing(4);
        s.pointer_moved(at(0));
        s.tick_bar(at(3));
        assert!(!s.bar_visible);
        s.toggle();
        assert!(s.bar_visible && !s.playing);
        s.pointer_moved(at(10));
        assert_eq!(s.tick_bar(at(20)), None);
        assert!(s.bar_visible);
    }

    #[test]
    fn the_saved_prefs_clamp_and_come_back() {
        let _turn = PREFS.lock().unwrap_or_else(|e| e.into_inner());
        restore(500, false);
        assert_eq!(saved(), (60, false));
        restore(4, true);
        assert_eq!(saved(), (4, true));
        assert_eq!(Slideshow::new().interval, 4);
    }
}
