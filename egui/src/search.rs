//! The header search box and its filters: text over names, folders and captions,
//! Starred only, Has location, a From/To date range behind a "Dates" toggle, and a
//! clear button. What the controls hold turns into a `Spec`, the
//! filter `search_files` runs; the folder views show only the matches, and the app returns to the
//! page the user was on when the box is cleared.
//!
//! Typing waits out `TEXT_DEBOUNCE` before a query is sent; the toggles and dates send at
//! once, unless a text edit is still waiting (the timer is left to resolve instead of firing
//! twice). Only the newest query matters: the page that shows the results drops any answer
//! that is not the latest request.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Id, Key, Sense, Stroke, Vec2};
use qicasa_core::db::SearchFilter;

use crate::style::*;

/// How long typing must pause before the query is sent.
pub const TEXT_DEBOUNCE: Duration = Duration::from_millis(250);

/// The gold of an active filter toggle.
const ACTIVE: Color32 = Color32::from_rgb(0xf0, 0xc0, 0x40);

/// What one search asks for: the controls' values in the units `search_files` takes.
/// `Eq`, unlike `SearchFilter`, so a change can be noticed by comparing.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Spec {
    pub text: Option<String>,
    pub min_rating: Option<i64>,
    pub has_location: bool,
    pub date_from: Option<i64>,
    pub date_to: Option<i64>,
    pub folder_prefix: Option<String>,
}

impl Spec {
    pub fn filter(&self) -> SearchFilter {
        SearchFilter {
            text: self.text.clone(),
            min_rating: self.min_rating,
            has_location: self.has_location.then_some(true),
            date_from: self.date_from,
            date_to: self.date_to,
            folder_prefix: self.folder_prefix.clone(),
            ..SearchFilter::default()
        }
    }
}

/// The To date runs to the last millisecond of that day.
const END_OF_DAY_MS: i64 = 86_399_999;

/// `YYYY-MM-DD` as Unix milliseconds at the start of that day, UTC, as `new Date(text)` reads it.
/// Anything that is not a real calendar day gives `None`.
pub fn parse_day(text: &str) -> Option<i64> {
    let mut parts = text.trim().split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    let (y, m, d) = (y.parse::<i32>().ok()?, m.parse::<u8>().ok()?, d.parse::<u8>().ok()?);
    let date = time::Date::from_calendar_date(y, time::Month::try_from(m).ok()?, d).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp() * 1000)
}

/// The values of the controls.
#[derive(Default, Clone, Debug)]
pub struct Fields {
    pub text: String,
    pub starred: bool,
    pub has_location: bool,
    /// The two date boxes are showing. Closing them clears them: a hidden date filter would be baffling.
    pub show_dates: bool,
    pub from: String,
    pub to: String,
}

impl Fields {
    /// Anything entered at all, which is when the clear button shows (`isActive`).
    pub fn is_active(&self) -> bool {
        !self.text.trim().is_empty() || self.starred || self.has_location || !self.from.trim().is_empty() || !self.to.trim().is_empty()
    }

    /// The query these fields ask for, scoped to `folder_prefix`; `None` when no filter is on
    /// (a folder scope alone is not a search). A date box that does not hold a real day is
    /// not a filter yet.
    pub fn spec(&self, folder_prefix: Option<&str>) -> Option<Spec> {
        let text = self.text.trim();
        let date_from = parse_day(&self.from);
        let date_to = parse_day(&self.to).map(|ms| ms + END_OF_DAY_MS);
        if text.is_empty() && !self.starred && !self.has_location && date_from.is_none() && date_to.is_none() {
            return None;
        }
        Some(Spec {
            text: (!text.is_empty()).then(|| text.to_owned()),
            // "Starred" is a rating of at least 1.
            min_rating: self.starred.then_some(1),
            has_location: self.has_location,
            date_from,
            date_to,
            folder_prefix: folder_prefix.filter(|p| !p.is_empty()).map(str::to_owned),
        })
    }
}

/// What the controls want the app to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// Show the matches of this query.
    Run(Spec),
    /// Every control is empty again: leave the results.
    Clear,
}

/// Decides when a change in the controls becomes a query: text waits for `TEXT_DEBOUNCE` of
/// quiet, everything else goes at once, and nothing is sent twice.
#[derive(Default)]
pub struct Emitter {
    pending_since: Option<Instant>,
    sent: Option<Spec>,
}

impl Emitter {
    /// Call every frame with what the controls ask for now. `text_edited` is true on the
    /// frame the text changed. Returns the change to act on, and how long until this needs
    /// calling again if a text edit is still waiting.
    pub fn step(&mut self, now: Instant, text_edited: bool, current: Option<Spec>) -> (Option<Change>, Option<Duration>) {
        if text_edited {
            self.pending_since = Some(now);
        }
        if let Some(since) = self.pending_since {
            let waited = now.saturating_duration_since(since);
            if waited < TEXT_DEBOUNCE {
                return (None, Some(TEXT_DEBOUNCE - waited));
            }
            self.pending_since = None;
        }
        if current == self.sent {
            return (None, None);
        }
        self.sent = current.clone();
        (Some(current.map_or(Change::Clear, Change::Run)), None)
    }

    /// The controls were emptied by the clear button: nothing waits any more.
    pub fn cancel_pending(&mut self) {
        self.pending_since = None;
    }

    /// The app dropped the search itself (the user went to another page): the next
    /// non-empty query is a new one.
    pub fn forget(&mut self) {
        self.pending_since = None;
        self.sent = None;
    }
}

/// The controls and the rule that sends them.
#[derive(Default)]
pub struct SearchBar {
    pub fields: Fields,
    emitter: Emitter,
    /// Made once: `Id::unique` is new on every call, and a box needs the same id each frame to keep its focus.
    ids: Ids,
    /// The text box had the keyboard at the end of the last frame. egui drops focus on Escape
    /// at the start of a frame, so this is how the app still knows the Escape was meant for the box.
    had_focus: bool,
    escaped: bool,
}

struct Ids {
    text: Id,
    from: Id,
    to: Id,
}

impl Default for Ids {
    fn default() -> Self {
        Ids { text: Id::unique("search-text"), from: Id::unique("search-from"), to: Id::unique("search-to") }
    }
}

/// What `show` saw this frame.
#[derive(Default)]
pub struct Shown {
    pub text_edited: bool,
    pub cleared: bool,
}

impl SearchBar {
    /// Draw the controls into a right-to-left row (the title bar's right end), so they are
    /// added from the clear button leftwards: clear, text, To, From, Dates, Has location, Starred.
    /// `enabled` is false while the viewer covers the page.
    pub fn show(&mut self, ui: &mut egui::Ui, enabled: bool) -> Shown {
        let mut shown = Shown::default();
        let f = &mut self.fields;
        let ids = &self.ids;
        let had_focus = &mut self.had_focus;
        ui.add_enabled_ui(enabled, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // The gap before the window buttons: 20px.
            ui.add_space(14.0);
            if f.is_active() && clear_button(ui).clicked() {
                *f = Fields::default();
                shown.cleared = true;
            }
            let id = ids.text;
            let edit = egui::TextEdit::singleline(&mut f.text)
                .id(id)
                .hint_text(egui::RichText::new("Search names, folders, captions\u{2026}").color(TEXT_MUTED))
                .font(egui::FontId::proportional(12.0))
                .desired_width(220.0)
                .margin(egui::Margin::symmetric(8, 4))
                .background_color(BG_MAIN);
            let resp = ui.add_sized([220.0, 22.0], edit);
            if resp.changed() {
                shown.text_edited = true;
            }
            *had_focus = resp.has_focus();
            if f.show_dates {
                date_box(ui, ids.to, "To", &mut f.to);
                date_box(ui, ids.from, "From", &mut f.from);
            }
            if toggle(ui, "Dates", f.show_dates, "Filter by date range").clicked() {
                if f.show_dates {
                    f.from.clear();
                    f.to.clear();
                }
                f.show_dates = !f.show_dates;
            }
            if toggle(ui, "Has location", f.has_location, "Show only photos with a location").clicked() {
                f.has_location = !f.has_location;
            }
            let label = if f.starred { "\u{2605} Starred" } else { "\u{2606} Starred" };
            if toggle(ui, label, f.starred, "Show only starred photos").clicked() {
                f.starred = !f.starred;
            }
        });
        if shown.cleared {
            self.emitter.cancel_pending();
        }
        shown
    }

    /// Escape while the text box has the keyboard empties it and leaves it, as a search field does
    /// (WebKit's `type=search`). Call before anything else reads keys, so the grid's Escape
    /// (clear selection) does not take it. True if it was taken.
    pub fn take_escape(&mut self, ctx: &egui::Context) -> bool {
        if !self.had_focus || !ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            return false;
        }
        self.had_focus = false;
        if !self.fields.text.is_empty() {
            self.fields.text.clear();
            self.escaped = true;
        }
        true
    }

    /// Decide whether the controls now ask for a new query. Call once a frame after `show`.
    pub fn poll(&mut self, now: Instant, text_edited: bool, folder_prefix: Option<&str>) -> (Option<Change>, Option<Duration>) {
        let current = self.fields.spec(folder_prefix);
        let text_edited = text_edited || std::mem::take(&mut self.escaped);
        self.emitter.step(now, text_edited, current)
    }

    /// Empty every control (the user left the search by going to another page).
    pub fn clear(&mut self) {
        self.fields = Fields::default();
        self.emitter.forget();
    }

    pub fn is_active(&self) -> bool {
        self.fields.is_active()
    }
}

/// A filter toggle: a bordered button, gold while on.
fn toggle(ui: &mut egui::Ui, label: &str, on: bool, tip: &str) -> egui::Response {
    let (fg, border) = if on { (ACTIVE, ACTIVE) } else { (TEXT_MUTED, BORDER) };
    let button = egui::Button::new(egui::RichText::new(label).size(12.0).color(fg))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(3))
        .min_size(Vec2::new(0.0, 22.0));
    let resp = ui.add(button).on_hover_text(tip);
    if resp.hovered() && !on {
        ui.painter().rect_stroke(resp.rect, CornerRadius::same(3), Stroke::new(1.0, TEXT), egui::StrokeKind::Inside);
    }
    resp
}

/// The clear button: an X that lights on hover.
fn clear_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 22.0), Sense::click());
    let fg = if resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(3), BG_HOVER);
        TEXT
    } else {
        TEXT_MUTED
    };
    let (c, s) = (rect.center(), Stroke::new(1.2, fg));
    ui.painter().line_segment([c + Vec2::new(-4.0, -4.0), c + Vec2::new(4.0, 4.0)], s);
    ui.painter().line_segment([c + Vec2::new(-4.0, 4.0), c + Vec2::new(4.0, -4.0)], s);
    resp.on_hover_text("Clear search")
}

/// A date box with its label to the left (added right to left, so the box goes first).
/// The text turns red while it is not yet a real `YYYY-MM-DD` day.
fn date_box(ui: &mut egui::Ui, id: Id, label: &str, text: &mut String) {
    let bad = !text.trim().is_empty() && parse_day(text).is_none();
    let color = if bad { ERROR } else { TEXT };
    ui.add_sized(
        [96.0, 22.0],
        egui::TextEdit::singleline(text)
            .id(id)
            .hint_text(egui::RichText::new("YYYY-MM-DD").color(TEXT_MUTED))
            .text_color(color)
            .font(egui::FontId::proportional(12.0))
            .desired_width(80.0)
            .margin(egui::Margin::symmetric(6, 3))
            .background_color(BG_MAIN),
    )
    .on_hover_text(format!("{label} date"));
    ui.label(egui::RichText::new(label).size(11.0).color(TEXT_MUTED));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(text: &str) -> Fields {
        Fields { text: text.to_owned(), ..Fields::default() }
    }

    #[test]
    fn nothing_entered_is_no_search_even_inside_a_folder() {
        assert_eq!(Fields::default().spec(None), None);
        assert_eq!(Fields::default().spec(Some("/photos/a")), None);
        assert_eq!(fields("   ").spec(None), None);
    }

    #[test]
    fn text_is_trimmed_and_the_scope_rides_along() {
        let spec = fields("  beach day ").spec(Some("/photos/a")).unwrap();
        assert_eq!(spec.text.as_deref(), Some("beach day"));
        assert_eq!(spec.folder_prefix.as_deref(), Some("/photos/a"));
        assert_eq!(spec.min_rating, None);
        assert!(!spec.has_location);
        assert_eq!(fields("x").spec(Some("")).unwrap().folder_prefix, None);
    }

    #[test]
    fn starred_is_a_rating_of_one_and_location_is_a_flag() {
        let f = Fields { starred: true, has_location: true, ..Fields::default() };
        let spec = f.spec(None).unwrap();
        assert_eq!(spec.min_rating, Some(1));
        assert!(spec.has_location);
        let filter = spec.filter();
        assert_eq!((filter.min_rating, filter.has_location, filter.text), (Some(1), Some(true), None));
        // Without the toggle the flag is absent, not Some(false): the core treats Some(false) as a filter.
        assert_eq!(fields("x").spec(None).unwrap().filter().has_location, None);
    }

    #[test]
    fn the_to_date_runs_to_the_end_of_that_day() {
        let f = Fields { from: "2020-05-01".into(), to: "2020-05-31".into(), ..Fields::default() };
        let spec = f.spec(None).unwrap();
        // 2020-05-01T00:00:00Z and 2020-05-31T23:59:59.999Z.
        assert_eq!(spec.date_from, Some(1_588_291_200_000));
        assert_eq!(spec.date_to, Some(1_590_883_200_000 + 86_399_999));
    }

    #[test]
    fn a_date_alone_is_a_search() {
        let f = Fields { from: "2021-02-03".into(), ..Fields::default() };
        let spec = f.spec(None).unwrap();
        assert!(spec.date_from.is_some() && spec.date_to.is_none() && spec.text.is_none());
    }

    #[test]
    fn a_date_box_that_is_not_a_day_filters_nothing() {
        for bad in ["", "2020", "2020-5-1", "2020-13-01", "2021-02-30", "20200501", "2020-05-01-02", "abc"] {
            assert_eq!(parse_day(bad), None, "{bad}");
        }
        let f = Fields { from: "2020-1".into(), ..Fields::default() };
        assert_eq!(f.spec(None), None);
        // Still counts as something entered, so the clear button shows.
        assert!(f.is_active());
        assert!(parse_day("2024-02-29").is_some());
        assert_eq!(parse_day("2023-02-29"), None);
    }

    #[test]
    fn the_clear_button_shows_for_any_control() {
        assert!(!Fields::default().is_active());
        assert!(fields("a").is_active());
        assert!(Fields { starred: true, ..Fields::default() }.is_active());
        assert!(Fields { has_location: true, ..Fields::default() }.is_active());
        // The Dates toggle on its own, with both boxes empty, is not an active filter.
        assert!(!Fields { show_dates: true, ..Fields::default() }.is_active());
    }

    fn spec(text: &str) -> Option<Spec> {
        fields(text).spec(None)
    }

    #[test]
    fn typing_waits_for_quiet_then_sends_once() {
        let mut e = Emitter::default();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        // Three keystrokes 100 ms apart: nothing goes out while they keep coming.
        assert_eq!(e.step(ms(0), true, spec("b")), (None, Some(TEXT_DEBOUNCE)));
        assert_eq!(e.step(ms(100), true, spec("be")), (None, Some(TEXT_DEBOUNCE)));
        assert_eq!(e.step(ms(200), true, spec("bea")), (None, Some(TEXT_DEBOUNCE)));
        // Just short of 250 ms after the last one: still waiting, and told how long.
        assert_eq!(e.step(ms(400), false, spec("bea")), (None, Some(Duration::from_millis(50))));
        // Past it: one query, for the last text only.
        assert_eq!(e.step(ms(450), false, spec("bea")), (Some(Change::Run(spec("bea").unwrap())), None));
        // And not again while nothing changes.
        assert_eq!(e.step(ms(500), false, spec("bea")), (None, None));
    }

    #[test]
    fn a_toggle_goes_at_once() {
        let mut e = Emitter::default();
        let t = Instant::now();
        let starred = Fields { starred: true, ..Fields::default() }.spec(None);
        assert_eq!(e.step(t, false, starred.clone()), (Some(Change::Run(starred.unwrap())), None));
    }

    #[test]
    fn a_toggle_waits_behind_a_pending_text_edit_and_goes_with_it() {
        let mut e = Emitter::default();
        let t0 = Instant::now();
        let both = Fields { text: "x".into(), starred: true, ..Fields::default() }.spec(None);
        assert_eq!(e.step(t0, true, spec("x")).0, None);
        // The star is switched on 100 ms later: still held back.
        assert_eq!(e.step(t0 + Duration::from_millis(100), false, both.clone()).0, None);
        let (change, _) = e.step(t0 + Duration::from_millis(300), false, both.clone());
        assert_eq!(change, Some(Change::Run(both.unwrap())));
    }

    #[test]
    fn emptying_the_controls_clears_once_and_only_after_a_search() {
        let mut e = Emitter::default();
        let t = Instant::now();
        assert_eq!(e.step(t, false, None), (None, None));
        e.step(t, false, spec("x"));
        assert_eq!(e.step(t, false, None), (Some(Change::Clear), None));
        assert_eq!(e.step(t, false, None), (None, None));
    }

    #[test]
    fn typing_and_deleting_inside_the_wait_sends_nothing() {
        let mut e = Emitter::default();
        let t0 = Instant::now();
        e.step(t0, true, spec("a"));
        e.step(t0 + Duration::from_millis(50), true, None);
        assert_eq!(e.step(t0 + Duration::from_millis(400), false, None), (None, None));
    }

    #[test]
    fn a_new_scope_is_a_new_query() {
        let mut e = Emitter::default();
        let t = Instant::now();
        e.step(t, false, fields("x").spec(Some("/a")));
        let (change, _) = e.step(t, false, fields("x").spec(Some("/b")));
        assert_eq!(change, Some(Change::Run(fields("x").spec(Some("/b")).unwrap())));
    }

    #[test]
    fn forgetting_makes_the_same_query_new_again() {
        let mut e = Emitter::default();
        let t = Instant::now();
        e.step(t, false, spec("x"));
        e.forget();
        assert!(matches!(e.step(t, false, spec("x")), (Some(Change::Run(_)), None)));
    }
}
