//! The Albums and Tags collections of the sidebar (the Immich one is in
//! `crate::immich::sidebar`). Albums lists Picasa's two built-in albums while they
//! hold something, then the user's albums by name, with a + to start a new one in an
//! inline name box; a right-click offers Rename and Delete. Tags lists every tag with
//! its count and is hidden until a photo has one.

use eframe::egui::{self, Align2, CornerRadius, FontId, Id, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2};

use super::{AlbumKey, Auto, Source};
use crate::commands::{Command, Entry};
use crate::library::Library;
use crate::people::widgets::{name_input, NameEvent, NameOpts};
use crate::sidebar::collection_toggle;
use crate::style::*;

/// Sidebar album row: 3 px above and below an 18 px line.
const ROW_H: f32 = 24.0;
/// A list takes at most this share of the pane before it scrolls.
const MAX_SHARE: f32 = 0.45;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Row {
    /// The inline name box of a new album.
    Creating,
    Auto(Auto),
    /// "No albums yet."
    Empty,
    /// An album, by position in the sorted list.
    Album(usize),
}

/// The rows of the Albums list, top to bottom: the new-album box, the auto albums that hold
/// photos (Recently Updated first, as Picasa lists them), the empty note when there is
/// nothing else, then the albums.
pub fn rows(creating: bool, autos: &[Auto], albums: usize) -> Vec<Row> {
    let mut v = Vec::new();
    if creating {
        v.push(Row::Creating);
    }
    v.extend(autos.iter().map(|a| Row::Auto(*a)));
    if albums == 0 && autos.is_empty() && !creating {
        v.push(Row::Empty);
    }
    v.extend((0..albums).map(Row::Album));
    v
}

/// The auto albums with something in them, in list order.
pub fn visible_autos(lib: &Library) -> Vec<Auto> {
    [(Auto::Recent, lib.auto.recent), (Auto::Starred, lib.auto.starred)].into_iter().filter(|(_, n)| *n > 0).map(|(a, _)| a).collect()
}

pub struct AlbumsSection {
    open: bool,
    creating: Option<String>,
    renaming: Option<(String, String)>,
    /// Commands picked from an album row's right-click menu; the app runs them.
    pub commands: Vec<Command>,
}

impl Default for AlbumsSection {
    fn default() -> Self {
        AlbumsSection { open: true, creating: None, renaming: None, commands: Vec::new() }
    }
}

impl AlbumsSection {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// File > New Album and the + button: open the collection and its name box.
    pub fn start_creating(&mut self) {
        self.open = true;
        self.renaming = None;
        self.creating = Some(String::new());
    }

    /// An album's Rename: the row becomes a name box holding the old name.
    pub fn start_renaming(&mut self, id: String, name: String) {
        self.open = true;
        self.creating = None;
        self.renaming = Some((id, name));
    }

    /// Draw the collection. Returns the page the user picked.
    pub fn show(&mut self, ui: &mut Ui, lib: &Library, active: Option<&Source>, menu: &dyn Fn(AlbumKey) -> Vec<Entry>) -> Option<Source> {
        let albums = super::sorted(&lib.albums);
        let autos = visible_autos(lib);
        let mut picked = None;
        ui.add_space(4.0);
        let mut start = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if collection_toggle(ui, "Albums", albums.len() + autos.len(), self.open) {
                self.open = !self.open;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                start = add_button(ui, "New album\u{2026}").clicked();
            });
        });
        ui.add_space(2.0);
        if start {
            self.start_creating();
        }
        if !self.open {
            return None;
        }
        let rows = rows(self.creating.is_some(), &autos, albums.len());
        let height = (rows.len() as f32 * ROW_H + 4.0).min(ui.available_height() * MAX_SHARE).max(ROW_H);
        let (mut create, mut rename, mut cancel) = (None, None, false);
        let mut menu_picks: Vec<Command> = Vec::new();
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().id_salt("albums-list").max_height(height).auto_shrink([false, true]).show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for i in range {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                match rows[i] {
                    Row::Creating => {
                        let text = self.creating.get_or_insert_with(String::new);
                        match name_box(ui, Id::unique("album-new"), rect, text) {
                            NameEvent::Submit(name) => match super::clean_name(&name) {
                                Some(name) => create = Some(name),
                                None => cancel = true,
                            },
                            NameEvent::Cancel => cancel = true,
                            NameEvent::Idle => {}
                        }
                    }
                    Row::Auto(a) => {
                        let count = if a == Auto::Starred { lib.auto.starred } else { lib.auto.recent };
                        let selected = active.is_some_and(|s| s.is(&Source::Auto(a)));
                        paint_row(ui, rect, Look { hovered: resp.hovered(), selected }, Icon::of(a), a.label(), Some(count as i64));
                        if resp.on_hover_text(a.label()).clicked() {
                            picked = Some(Source::Auto(a));
                        }
                    }
                    Row::Empty => {
                        ui.painter().text(rect.left_center() + Vec2::new(12.0, 0.0), Align2::LEFT_CENTER, "No albums yet.", FontId::proportional(12.0), TEXT_MUTED);
                    }
                    Row::Album(n) => {
                        let a = albums[n];
                        if let Some((id, text)) = self.renaming.as_mut().filter(|(id, _)| *id == a.id) {
                            match name_box(ui, Id::unique(("album-rename", id.as_str())), rect, text) {
                                NameEvent::Submit(name) => match super::clean_name(&name) {
                                    Some(name) => rename = Some((id.clone(), name)),
                                    None => cancel = true,
                                },
                                NameEvent::Cancel => cancel = true,
                                NameEvent::Idle => {}
                            }
                            continue;
                        }
                        let selected = active.is_some_and(|s| s.is(&Source::Album { id: a.id.clone(), name: String::new() }));
                        paint_row(ui, rect, Look { hovered: resp.hovered(), selected }, Icon::Album, &a.name, (a.photo_count > 0).then_some(a.photo_count));
                        let key = AlbumKey::of(&a.id);
                        resp.context_menu(|ui| {
                            if let Some(cmd) = crate::menu_ui::show(ui, &menu(key)) {
                                menu_picks.push(cmd);
                            }
                        });
                        if resp.on_hover_text(&a.name).clicked() {
                            picked = Some(Source::Album { id: a.id.clone(), name: a.name.clone() });
                        }
                    }
                }
            }
        });
        ui.add_space(4.0);
        let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);

        self.commands.extend(menu_picks);
        if let Some(name) = create {
            self.creating = None;
            super::create(lib, name);
        }
        if let Some((id, name)) = rename {
            self.renaming = None;
            if lib.albums.iter().find(|a| a.id == id).is_some_and(|a| a.name != name) {
                super::rename(lib, id, name);
            }
        }
        if cancel {
            self.creating = None;
            self.renaming = None;
        }
        picked
    }
}

/// An inline name box over a list row: accent border, no suggestions.
fn name_box(ui: &mut Ui, id: Id, row: Rect, text: &mut String) -> NameEvent {
    let opts = NameOpts { hint: "", font: 12.0, border: ACCENT, focus_on_open: true, blur_cancels: true };
    name_input(ui, id, row.shrink2(Vec2::new(8.0, 1.0)), text, &[], &opts)
}

/// Sidebar add button: a small accent-outlined button; the fill and white text on hover.
fn add_button(ui: &mut Ui, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 20.0), Sense::click());
    let (fill, fg) = if resp.hovered() { (ACCENT, TEXT_ON_ACCENT) } else { (egui::Color32::TRANSPARENT, ACCENT_LIGHT) };
    ui.painter().rect(rect, CornerRadius::same(3), fill, Stroke::new(1.0, ACCENT), egui::StrokeKind::Inside);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, "+", FontId::proportional(13.0), fg);
    resp.on_hover_text(tip)
}

pub(crate) struct Look {
    pub hovered: bool,
    pub selected: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Icon {
    Album,
    Tag,
    Star,
    Clock,
    Cloud,
}

impl Icon {
    fn of(a: Auto) -> Icon {
        match a {
            Auto::Starred => Icon::Star,
            Auto::Recent => Icon::Clock,
        }
    }
}

/// One sidebar album row: icon, name clipped on the left, the count flush right.
pub(crate) fn paint_row(ui: &Ui, rect: Rect, look: Look, icon: Icon, name: &str, count: Option<i64>) {
    let Look { hovered, selected } = look;
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::ZERO, BG_SELECTED);
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::ZERO, BG_HOVER);
    }
    let fg = if selected { TEXT_ON_ACCENT } else if hovered { TEXT } else { TEXT_DIM };
    paint_icon(painter, icon, egui::pos2(rect.left() + 8.0 + 6.0, rect.center().y), fg);
    let mut right = rect.right() - 10.0;
    if let Some(count) = count {
        let g = painter.layout_no_wrap(format!("({})", crate::people::widgets::thousands(count)), folder_count_font(), TEXT_MUTED);
        let w = g.size().x;
        painter.galley(egui::pos2(right - w, rect.center().y - g.size().y / 2.0), g, TEXT_MUTED);
        right -= w + 6.0;
    }
    let clip = painter.with_clip_rect(Rect::from_min_max(egui::pos2(rect.left() + 26.0, rect.top()), egui::pos2(right.max(rect.left() + 26.0), rect.bottom())));
    clip.text(egui::pos2(rect.left() + 26.0, rect.center().y), Align2::LEFT_CENTER, name, FontId::proportional(12.0), fg);
}

/// The row icons, drawn as shapes: a picture, a tag, a star, a clock.
fn paint_icon(painter: &egui::Painter, icon: Icon, c: Pos2, colour: egui::Color32) {
    let s = Stroke::new(1.1, colour);
    match icon {
        Icon::Album => {
            let r = Rect::from_center_size(c, Vec2::new(12.0, 10.0));
            painter.rect_stroke(r, CornerRadius::same(1), s, egui::StrokeKind::Middle);
            painter.line(vec![c + Vec2::new(-5.0, 3.5), c + Vec2::new(-1.5, -1.0), c + Vec2::new(1.0, 2.0), c + Vec2::new(2.5, 0.5), c + Vec2::new(5.0, 3.5)], s);
            painter.circle_filled(c + Vec2::new(2.5, -2.0), 1.1, colour);
        }
        Icon::Tag => {
            let pts = vec![c + Vec2::new(-6.0, -2.0), c + Vec2::new(-1.0, -5.5), c + Vec2::new(6.0, -5.5), c + Vec2::new(6.0, 0.5), c + Vec2::new(1.0, 5.5), c + Vec2::new(-6.0, 0.5)];
            painter.add(Shape::closed_line(pts, s));
            painter.circle_filled(c + Vec2::new(2.5, -2.5), 1.1, colour);
        }
        Icon::Star => {
            let pts: Vec<Pos2> = (0..10)
                .map(|i| {
                    let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                    let r = if i % 2 == 0 { 6.5 } else { 2.7 };
                    c + Vec2::new(r * a.cos(), r * a.sin() + 0.5)
                })
                .collect();
            painter.add(Shape::convex_polygon(pts, colour, Stroke::NONE));
        }
        Icon::Clock => {
            painter.circle_stroke(c, 5.5, s);
            painter.line(vec![c + Vec2::new(0.0, -3.0), c, c + Vec2::new(2.5, 1.5)], s);
        }
        Icon::Cloud => {
            // U+2601 as three overlapping discs on a flat base.
            painter.circle_filled(c + Vec2::new(-3.0, 1.0), 3.2, colour);
            painter.circle_filled(c + Vec2::new(0.0, -1.5), 4.0, colour);
            painter.circle_filled(c + Vec2::new(3.2, 1.0), 3.0, colour);
            painter.rect_filled(Rect::from_min_max(c + Vec2::new(-3.0, 1.0), c + Vec2::new(3.2, 4.0)), CornerRadius::ZERO, colour);
        }
    }
}

// ── Tags ────────────────────────────────────────────────────────────────────

pub struct TagsSection {
    open: bool,
}

impl Default for TagsSection {
    fn default() -> Self {
        TagsSection { open: true }
    }
}

impl TagsSection {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// Draw the collection; nothing until some photo has a tag. Returns the tag the user picked.
    pub fn show(&mut self, ui: &mut Ui, lib: &Library, active: Option<&Source>) -> Option<Source> {
        if lib.tags.is_empty() {
            return None;
        }
        let mut picked = None;
        ui.add_space(4.0);
        if collection_toggle(ui, "Tags", lib.tags.len(), self.open) {
            self.open = !self.open;
        }
        ui.add_space(2.0);
        if !self.open {
            return None;
        }
        let rows = lib.tags.len();
        let height = (rows as f32 * ROW_H + 4.0).min(ui.available_height() * MAX_SHARE).max(ROW_H);
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().id_salt("tags-list").max_height(height).auto_shrink([false, true]).show_rows(ui, ROW_H, rows, |ui, range| {
            for i in range {
                let t = &lib.tags[i];
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_H), Sense::click());
                let selected = active.is_some_and(|s| s.is(&Source::Tag(t.tag.clone())));
                paint_row(ui, rect, Look { hovered: resp.hovered(), selected }, Icon::Tag, &t.tag, Some(t.count));
                if resp.on_hover_text(&t.tag).clicked() {
                    picked = Some(Source::Tag(t.tag.clone()));
                }
            }
        });
        ui.add_space(4.0);
        let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);
        picked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_starts_with_the_new_album_box_then_the_auto_albums_then_the_albums() {
        let r = rows(true, &[Auto::Recent, Auto::Starred], 2);
        assert_eq!(r, [Row::Creating, Row::Auto(Auto::Recent), Row::Auto(Auto::Starred), Row::Album(0), Row::Album(1)]);
    }

    #[test]
    fn an_empty_list_says_so_unless_a_name_is_being_typed() {
        assert_eq!(rows(false, &[], 0), [Row::Empty]);
        assert_eq!(rows(true, &[], 0), [Row::Creating]);
        // An auto album counts as something to show.
        assert_eq!(rows(false, &[Auto::Starred], 0), [Row::Auto(Auto::Starred)]);
    }

    #[test]
    fn editing_opens_a_shut_collection() {
        let mut s = AlbumsSection { open: false, ..AlbumsSection::default() };
        s.start_creating();
        assert!(s.is_open() && s.creating.is_some());
        s.open = false;
        s.start_renaming("id".into(), "Old".into());
        assert!(s.is_open() && s.creating.is_none() && s.renaming.is_some());
        s.start_creating();
        // One box at a time.
        assert!(s.renaming.is_none());
    }
}
