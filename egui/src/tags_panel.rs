//! Picasa's right-hand Tags panel: a "Type in a tag to add:" box, the tags on the
//! selection, and a Quick Tags grid.
//!
//! Sidecar tags (`FileRow::tags`) can be removed; keywords embedded in the file
//! (`FileRow::file_tags`, IPTC and XMP) are shown with a lock and cannot. The panel only
//! draws and reports what was asked (`Event`); the app owns the selection and runs the writes.
//!
//! Quick Tags: Picasa let users pin slots; this panel does not. The slots
//! fill from the most used tags.

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};
use qicasa_core::db::TagCount;
use qicasa_core::types::FileRow;

use crate::style::*;

pub const QUICK_SLOTS: usize = 8;
/// Tags panel width.
pub const WIDTH: f32 = 220.0;
/// The add button's green.
const GREEN: Color32 = Color32::from_rgb(0x3a, 0x9a, 0x3a);
/// The remove button colour on hover.
const RED: Color32 = Color32::from_rgb(0xcc, 0x33, 0x33);
const ROW_H: f32 = 22.0;
const QUICK_H: f32 = 22.0;

/// A tag on the selection: on every photo or only some, and whether only the file holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagEntry {
    pub tag: String,
    pub locked: bool,
    pub some: bool,
}

/// What the panel asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Add(Vec<String>),
    Remove(String),
    Close,
}

/// The tags of `files` for the list: those on every photo first, then those on only some, each
/// group in the order first met (the file's own keywords before a photo's sidecar tags). Tags are
/// told apart without regard to case (`collectTags`).
pub fn collect_tags(files: &[FileRow]) -> Vec<TagEntry> {
    struct Tally {
        tag: String,
        user: usize,
        all: usize,
    }
    let mut order: Vec<String> = Vec::new();
    let mut tally: HashMap<String, Tally> = HashMap::new();
    for f in files {
        let mut seen: HashSet<String> = HashSet::new();
        let tags = f.file_tags.iter().map(|t| (t, false)).chain(f.tags.iter().map(|t| (t, true)));
        for (tag, user) in tags {
            let key = tag.to_lowercase();
            if !tally.contains_key(&key) {
                order.push(key.clone());
                tally.insert(key.clone(), Tally { tag: tag.clone(), user: 0, all: 0 });
            }
            let Some(e) = tally.get_mut(&key) else { continue };
            if user {
                e.user += 1;
            }
            if seen.insert(key) {
                e.all += 1;
            }
        }
    }
    let n = files.len();
    let entries: Vec<TagEntry> = order.iter().filter_map(|k| tally.get(k)).map(|e| TagEntry { tag: e.tag.clone(), locked: e.user == 0, some: e.all < n }).collect();
    let (all, some): (Vec<TagEntry>, Vec<TagEntry>) = entries.into_iter().partition(|e| !e.some);
    all.into_iter().chain(some).collect()
}

/// What the box holds as tags: split at commas, trimmed, blanks dropped.
pub fn parse_draft(draft: &str) -> Vec<String> {
    draft.split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned).collect()
}

/// "Tags in name.jpg:" for one photo, "Tags in 3 photos:" for more.
pub fn heading(files: &[FileRow]) -> String {
    match files {
        [one] => format!("Tags in {}:", one.name),
        _ => format!("Tags in {} photos:", crate::people::widgets::thousands(files.len() as i64)),
    }
}

#[derive(Default)]
pub struct TagsPanel {
    draft: String,
}

impl TagsPanel {
    /// Draw the panel over `files` (the selection) and the library's tags, most used first.
    pub fn show(&mut self, ui: &mut Ui, files: &[FileRow], all_tags: &[TagCount]) -> Option<Event> {
        let mut event = None;
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        // Tags panel header: the title left, a close box right, a line under.
        let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::hover());
        ui.painter().rect_filled(header, CornerRadius::ZERO, BG_HEADER);
        ui.painter().hline(header.x_range(), header.bottom() - 0.5, Stroke::new(1.0, BORDER));
        ui.painter().text(header.left_center() + Vec2::new(8.0, 0.0), Align2::LEFT_CENTER, "Tags", FontId::new(11.0, FontFamily::Name(WORDMARK.into())), TEXT);
        let close = Rect::from_center_size(header.right_center() - Vec2::new(14.0, 0.0), Vec2::new(20.0, 20.0));
        let resp = ui.interact(close, ui.scope_id().with("tags-close"), Sense::click());
        let colour = if resp.hovered() { TEXT } else { TEXT_MUTED };
        let (c, s) = (close.center(), Stroke::new(1.2, colour));
        ui.painter().line_segment([c + Vec2::new(-3.5, -3.5), c + Vec2::new(3.5, 3.5)], s);
        ui.painter().line_segment([c + Vec2::new(-3.5, 3.5), c + Vec2::new(3.5, -3.5)], s);
        if resp.on_hover_text("Close").clicked() {
            event = Some(Event::Close);
        }

        egui::Frame::new().inner_margin(Margin::symmetric(8, 0)).show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            let has = !files.is_empty();
            label(ui, "Type in a tag to add:");
            if let Some(tags) = self.add_row(ui, has) {
                event = Some(Event::Add(tags));
            }

            let quick_h = QUICK_H * 4.0 + 4.0 * 3.0 + 40.0;
            let list_h = (ui.available_height() - quick_h).max(40.0);
            if !has {
                ui.add_space(4.0);
                ui.label(egui::RichText::new("Select photos to tag them.").size(11.0).color(TEXT_MUTED));
                ui.add_space((list_h - 26.0).max(0.0));
            } else {
                label(ui, &heading(files));
                if let Some(tag) = tag_list(ui, &collect_tags(files), list_h - 22.0) {
                    event = Some(Event::Remove(tag));
                }
            }

            label(ui, "Quick Tags:");
            if let Some(tag) = quick_grid(ui, all_tags, has) {
                event = Some(Event::Add(vec![tag]));
            }
        });
        event
    }

    /// The input and its + button. Returns the tags to add when Enter or + is pressed.
    fn add_row(&mut self, ui: &mut Ui, enabled: bool) -> Option<Vec<String>> {
        let mut out = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let w = ui.available_width() - 26.0 - 4.0;
            let edit = egui::TextEdit::singleline(&mut self.draft)
                .id(egui::Id::unique("tags-panel-input"))
                .font(FontId::proportional(12.0))
                .desired_width(w)
                .margin(Margin::symmetric(5, 3))
                .text_color(TEXT)
                .background_color(BG_MAIN);
            let resp = ui.add_enabled(enabled, edit);
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can = enabled && !self.draft.trim().is_empty();
            let (rect, plus) = ui.allocate_exact_size(Vec2::new(26.0, resp.rect.height().max(22.0)), if can { Sense::click() } else { Sense::hover() });
            ui.painter().rect(rect, CornerRadius::same(3), BG_MAIN, Stroke::new(1.0, BORDER), StrokeKind::Inside);
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, "+", FontId::proportional(16.0), if can { GREEN } else { TEXT_MUTED });
            let plus = plus.on_hover_text("Add tag");
            if enabled && (enter || plus.clicked()) {
                let tags = parse_draft(&self.draft);
                if !tags.is_empty() {
                    self.draft.clear();
                    out = Some(tags);
                }
                if enter {
                    resp.request_focus();
                }
            }
        });
        out
    }
}

fn label(ui: &mut Ui, text: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(text).size(11.0).color(TEXT_DIM));
}

/// Tags panel list: a bordered box, one row per tag. Returns the tag whose x was pressed.
fn tag_list(ui: &mut Ui, entries: &[TagEntry], height: f32) -> Option<String> {
    let mut removed = None;
    let (frame, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height.max(ROW_H)), Sense::hover());
    ui.painter().rect(frame, CornerRadius::same(3), BG_MAIN, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    let inner = frame.shrink(2.0);
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        egui::ScrollArea::vertical().id_salt("tags-panel-list").auto_shrink([false, false]).show_rows(ui, ROW_H, entries.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for i in range {
                let e = &entries[i];
                let (row, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::hover());
                if resp.hovered() {
                    ui.painter().rect_filled(row, CornerRadius::ZERO, BG_HOVER);
                }
                let right = row.right() - 4.0 - 10.0;
                let mut name = egui::text::LayoutJob::default();
                name.append(&e.tag, 0.0, egui::TextFormat::simple(FontId::proportional(12.0), TEXT));
                if e.some {
                    name.append(" (some)", 0.0, egui::TextFormat::simple(FontId::proportional(12.0), TEXT_MUTED));
                }
                name.wrap.max_width = (right - row.left() - 4.0 - 8.0).max(10.0);
                name.wrap.max_rows = 1;
                name.wrap.break_anywhere = true;
                name.wrap.overflow_character = Some('\u{2026}');
                let galley = ui.painter().layout_job(name);
                ui.painter().galley(egui::pos2(row.left() + 4.0, row.center().y - galley.size().y / 2.0), galley, Color32::PLACEHOLDER);
                let slot = Rect::from_center_size(egui::pos2(row.right() - 4.0 - 7.0, row.center().y), Vec2::new(16.0, 16.0));
                if e.locked {
                    paint_lock(ui.painter(), slot.center());
                    ui.interact(slot, ui.scope_id().with(("lock", i)), Sense::hover()).on_hover_text("Embedded in the file; cannot be removed");
                } else {
                    let r = ui.interact(slot, ui.scope_id().with(("remove", i)), Sense::click());
                    let colour = if r.hovered() { RED } else { TEXT_MUTED };
                    let (c, s) = (slot.center(), Stroke::new(1.3, colour));
                    ui.painter().line_segment([c + Vec2::new(-3.5, -3.5), c + Vec2::new(3.5, 3.5)], s);
                    ui.painter().line_segment([c + Vec2::new(-3.5, 3.5), c + Vec2::new(3.5, -3.5)], s);
                    if r.on_hover_text("Remove tag").clicked() {
                        removed = Some(e.tag.clone());
                    }
                }
            }
        });
    });
    removed
}

/// A padlock, 10 px, standing in for a lock emoji.
fn paint_lock(painter: &egui::Painter, c: egui::Pos2) {
    let colour = TEXT_DIM.gamma_multiply(0.7);
    let s = Stroke::new(1.2, colour);
    let body = Rect::from_center_size(c + Vec2::new(0.0, 2.0), Vec2::new(8.0, 6.0));
    painter.rect_filled(body, CornerRadius::same(1), colour);
    painter.line(vec![c + Vec2::new(-2.5, -1.0), c + Vec2::new(-2.5, -3.0), c + Vec2::new(-1.0, -4.5), c + Vec2::new(1.0, -4.5), c + Vec2::new(2.5, -3.0), c + Vec2::new(2.5, -1.0)], s);
}

/// Quick tags: two columns of buttons, the most used tags then "?" for an empty slot.
fn quick_grid(ui: &mut Ui, tags: &[TagCount], enabled: bool) -> Option<String> {
    let mut picked = None;
    let w = (ui.available_width() - 4.0) / 2.0;
    for row in 0..QUICK_SLOTS / 2 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for col in 0..2 {
                let t = tags.get(row * 2 + col);
                let on = enabled && t.is_some();
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, QUICK_H), if on { Sense::click() } else { Sense::hover() });
                let fill = if on && resp.hovered() { BG_HOVER } else { BG_MAIN };
                ui.painter().rect(rect, CornerRadius::same(3), fill, Stroke::new(1.0, BORDER), StrokeKind::Inside);
                let text = t.map_or("?", |t| t.tag.as_str());
                let mut job = egui::text::LayoutJob::simple(text.to_owned(), FontId::proportional(11.0), if on { TEXT } else { TEXT_MUTED }, w - 8.0);
                job.wrap.max_rows = 1;
                job.wrap.break_anywhere = true;
                job.wrap.overflow_character = Some('\u{2026}');
                let galley = ui.painter().layout_job(job);
                ui.painter().galley(rect.center() - galley.size() / 2.0, galley, Color32::PLACEHOLDER);
                if let (Some(t), true) = (t, on) {
                    if resp.on_hover_text(format!("Add \"{}\" to the selection", t.tag)).clicked() {
                        picked = Some(t.tag.clone());
                    }
                }
            }
        });
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use qicasa_core::types::{FileKind, ThumbState};

    fn photo(name: &str, tags: &[&str], file_tags: &[&str]) -> FileRow {
        FileRow {
            duration_ms: None,
            id: 1,
            name: name.to_owned(),
            mtime: 0,
            taken_at: None,
            rating: 0,
            caption: None,
            kind: FileKind::SupportedImage,
            thumb_state: ThumbState::Generated,
            hash: None,
            width: None,
            height: None,
            orientation: None,
            edit_digest: None,
            lat: None,
            lon: None,
            hidden: false,
            date_override: None,
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            file_tags: file_tags.iter().map(|t| (*t).to_owned()).collect(),
            location_source: None,
        }
    }

    fn names(e: &[TagEntry]) -> Vec<(&str, bool, bool)> {
        e.iter().map(|e| (e.tag.as_str(), e.locked, e.some)).collect()
    }

    #[test]
    fn a_tag_on_one_photo_is_removable_and_not_partial() {
        let e = collect_tags(&[photo("a.jpg", &["beach"], &[])]);
        assert_eq!(names(&e), [("beach", false, false)]);
    }

    #[test]
    fn an_embedded_keyword_is_locked_until_a_sidecar_tag_matches_it() {
        let e = collect_tags(&[photo("a.jpg", &[], &["camera"])]);
        assert_eq!(names(&e), [("camera", true, false)]);
        // The same word as a sidecar tag on the photo makes it removable.
        let e = collect_tags(&[photo("a.jpg", &["Camera"], &["camera"])]);
        assert_eq!(names(&e), [("camera", false, false)]);
    }

    #[test]
    fn tags_on_every_photo_come_before_those_on_some() {
        let files = [photo("a.jpg", &["only-a", "both"], &[]), photo("b.jpg", &["both", "only-b"], &[])];
        let e = collect_tags(&files);
        assert_eq!(names(&e), [("both", false, false), ("only-a", false, true), ("only-b", false, true)]);
    }

    #[test]
    fn tags_are_told_apart_without_regard_to_case() {
        let files = [photo("a.jpg", &["Beach"], &[]), photo("b.jpg", &["beach"], &[])];
        let e = collect_tags(&files);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].tag, "Beach");
        assert!(!e[0].some);
    }

    #[test]
    fn a_repeated_tag_on_one_photo_counts_that_photo_once() {
        // A keyword and a sidecar tag of the same word on one of two photos: still only some.
        let files = [photo("a.jpg", &["x"], &["x"]), photo("b.jpg", &[], &[])];
        assert_eq!(names(&collect_tags(&files)), [("x", false, true)]);
    }

    #[test]
    fn no_photos_no_tags() {
        assert!(collect_tags(&[]).is_empty());
    }

    #[test]
    fn the_box_splits_at_commas_and_drops_blanks() {
        assert_eq!(parse_draft(" beach , sun,, "), ["beach", "sun"]);
        assert!(parse_draft("  ,").is_empty());
        assert_eq!(parse_draft("one"), ["one"]);
    }

    #[test]
    fn the_heading_names_one_photo_or_counts_many() {
        assert_eq!(heading(&[photo("a.jpg", &[], &[])]), "Tags in a.jpg:");
        let many = [photo("a.jpg", &[], &[]), photo("b.jpg", &[], &[])];
        assert_eq!(heading(&many), "Tags in 2 photos:");
    }
}
