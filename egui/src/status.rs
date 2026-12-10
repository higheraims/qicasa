//! The status bar. The left side shows, in
//! order of priority: a running batch ("Rotating 3 photos..."), the
//! selection (name and tags, or a count, with the star toggle and the rotate
//! buttons), the scan's progress bar, or the current folder and its file count.
//! The right side holds the idle chrome: Tags, Places, Slideshow, Folder
//! Manager and Settings. Slideshow is dimmed while the page has no photos.
//!
//! The timing figures the prototype showed live on in `debug_line`, which the
//! app only fills when QICASA_EGUI_DEBUG is set.

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Rect, Sense, Stroke, Ui, Vec2};
use qicasa_core::types::FileRow;

use crate::commands::{Command, NOT_BUILT};
use crate::library::ScanSummary;
use crate::people::widgets::thousands;
use crate::style::*;

/// An action running over a selection.
pub struct Batch {
    pub label: &'static str,
    pub done: usize,
    pub total: usize,
    pub failed: usize,
    /// What `total` counts: "photos", or "folders" for an import.
    pub unit: &'static str,
}

pub struct Input<'a> {
    pub selection: &'a [&'a FileRow],
    pub batch: Option<&'a Batch>,
    /// An Immich import is running: (done, total). It takes the bar before a batch does.
    pub immich_import: Option<(usize, usize)>,
    pub scan: Option<ScanSummary>,
    /// The highlighted folder and how many files it holds.
    pub folder: Option<(&'a str, usize)>,
    pub places_open: bool,
    /// The Tags panel is open, so its button shows pressed.
    pub tags_open: bool,
    /// The page has photos to play, so the Slideshow button works.
    pub can_slideshow: bool,
    pub debug_line: Option<String>,
}

/// The selection row is 32 px tall; the plain row is 24.
pub fn height(selection: usize) -> f32 {
    if selection > 0 { 32.0 } else { 24.0 }
}

/// Draw the bar's contents; returns what the user pressed.
pub fn show(ui: &mut Ui, input: &Input) -> Vec<Command> {
    let mut out = Vec::new();
    let total = ui.max_rect();
    // The right-hand group first, so the left side knows how much room it has.
    let actions_w = 150.0;
    let left = Rect::from_min_max(total.min, egui::pos2(total.right() - actions_w, total.bottom()));
    let right = Rect::from_min_max(egui::pos2(total.right() - actions_w, total.top()), total.max);

    let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::left_to_right(egui::Align::Center)));
    left_side(&mut lui, input, &mut out);
    let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::right_to_left(egui::Align::Center)));
    right_side(&mut rui, input, &mut out);
    out
}

fn text(ui: &mut Ui, s: impl Into<String>, colour: Color32) {
    ui.label(egui::RichText::new(s.into()).size(11.0).color(colour));
}

fn left_side(ui: &mut Ui, input: &Input, out: &mut Vec<Command>) {
    ui.spacing_mut().item_spacing.x = 16.0;
    let n = input.selection.len();
    if let Some((done, total)) = input.immich_import {
        let label = format!("Importing {} of {}\u{2026}", thousands(done as i64), thousands(total as i64));
        progress(ui, done as f32 / total.max(1) as f32, &label);
    } else if let Some(b) = input.batch {
        let label = if b.done == 0 && b.failed == 0 {
            format!("{} {} {}...", b.label, thousands(b.total as i64), b.unit)
        } else {
            format!("{} {} of {}", b.label, thousands(b.done as i64), thousands(b.total as i64))
        };
        let label = if b.failed > 0 { format!("{label}, {} failed", thousands(b.failed as i64)) } else { label };
        progress(ui, b.done as f32 / b.total.max(1) as f32, &label);
    } else if n > 0 {
        let name = if n > 1 { format!("{} photos selected", thousands(n as i64)) } else { input.selection[0].name.clone() };
        let r = ui.label(egui::RichText::new(name.clone()).size(11.0).color(TEXT_DIM));
        r.on_hover_text(name);
        if n == 1 {
            let f = input.selection[0];
            let tags: Vec<&str> = f.file_tags.iter().chain(&f.tags).map(String::as_str).collect();
            if !tags.is_empty() {
                text(ui, format!("Tags: {}", tags.join(", ")), TEXT_MUTED);
            }
        }
        let starred = if n > 1 { input.selection.iter().all(|f| f.rating > 0) } else { input.selection[0].rating > 0 };
        if star_toggle(ui, starred, n).clicked() {
            out.push(Command::ToggleStar);
        }
        ui.spacing_mut().item_spacing.x = 6.0;
        if rotate_button(ui, "\u{27f2}", "Rotate counter-clockwise (Ctrl+Shift+R)").clicked() {
            out.push(Command::RotateCcw);
        }
        if rotate_button(ui, "\u{27f3}", "Rotate clockwise (Ctrl+R)").clicked() {
            out.push(Command::RotateCw);
        }
    } else if let Some(scan) = &input.scan {
        let (fill, label) = scan_label(scan);
        progress(ui, fill, &label);
    } else if let Some((path, files)) = input.folder {
        text(ui, format!("{path} -- {} file{}", thousands(files as i64), if files == 1 { "" } else { "s" }), TEXT_MUTED);
    } else {
        text(ui, "Select a folder to view photos.", TEXT_MUTED);
    }
    if let Some(line) = &input.debug_line {
        text(ui, line.clone(), TEXT_DIM);
    }
}

fn phase_label(phase: &str) -> &'static str {
    match phase {
        "stat" => "Indexing",
        "quick" => "Quick thumbnails",
        "faces" => "Finding faces",
        _ => "Generating thumbnails",
    }
}

/// The bar's fill (0..1) and its words.
fn scan_label(scan: &ScanSummary) -> (f32, String) {
    match scan {
        ScanSummary::Single { phase, done, total } => (*done as f32 / (*total).max(1) as f32, format!("{}... {}/{}", phase_label(phase), thousands(*done as i64), thousands(*total as i64))),
        ScanSummary::Multi { roots, phases, done, total } => {
            let order = ["stat", "quick", "ingest", "faces"];
            let mut segments = Vec::new();
            for phase in order {
                if let Some((_, d, t)) = phases.iter().find(|p| p.0 == phase) {
                    let name = match phase {
                        "stat" => "index",
                        "quick" => "quick",
                        "faces" => "faces",
                        _ => "thumbs",
                    };
                    segments.push(format!("{name} {}/{}", thousands(*d as i64), thousands(*t as i64)));
                }
            }
            (*done as f32 / (*total).max(1) as f32, format!("Indexing {roots} folders -- {}", segments.join(" \u{b7} ")))
        }
    }
}

/// Status progress: a translucent fill behind the label, as wide as the bar.
fn progress(ui: &mut Ui, fraction: f32, label: &str) {
    let rect = Rect::from_min_size(ui.max_rect().min, Vec2::new(ui.available_width().max(0.0), ui.max_rect().height()));
    ui.allocate_rect(rect, Sense::hover());
    let fill = Rect::from_min_size(rect.min, Vec2::new(rect.width() * fraction.clamp(0.0, 1.0), rect.height()));
    ui.painter().rect_filled(fill, 0.0, Color32::from_rgba_unmultiplied(0, 122, 204, 89));
    ui.painter().text(egui::pos2(rect.left() + 6.0, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(11.0), TEXT);
}

/// Status selection star toggle: a 16 px star, gold when on.
fn star_toggle(ui: &mut Ui, starred: bool, count: usize) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::click());
    let colour = if starred || resp.hovered() { Color32::from_rgb(0xf0, 0xc0, 0x40) } else { TEXT_MUTED };
    let c = rect.center();
    let r = if resp.hovered() { 8.0 } else { 7.0 };
    let pts: Vec<egui::Pos2> = (0..10)
        .map(|i| {
            let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
            let rr = if i % 2 == 0 { r } else { r * 0.42 };
            egui::pos2(c.x + rr * a.cos(), c.y + rr * a.sin() + 0.5)
        })
        .collect();
    if starred {
        // A star is concave, which `convex_polygon` can't fill cleanly: fan triangles
        // out from the centre, then a thin outline for the anti-aliased edge.
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(c + Vec2::new(0.0, 0.5), colour);
        for p in &pts {
            mesh.colored_vertex(*p, colour);
        }
        for i in 0..10u32 {
            mesh.add_triangle(0, 1 + i, 1 + (i + 1) % 10);
        }
        ui.painter().add(mesh);
        ui.painter().add(egui::Shape::closed_line(pts, Stroke::new(0.8, colour)));
    } else {
        ui.painter().add(egui::Shape::closed_line(pts, Stroke::new(1.2, colour)));
    }
    let what = if count > 1 { format!("{} photos", thousands(count as i64)) } else { "photo".to_owned() };
    resp.on_hover_text(if starred { format!("Unstar {what} (Space)") } else { format!("Star {what} (Space)") })
}

/// Status selection rotate button: a bordered 13 px glyph.
fn rotate_button(ui: &mut Ui, glyph: &str, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 20.0), Sense::click());
    let colour = if resp.hovered() { TEXT } else { TEXT_MUTED };
    ui.painter().rect_stroke(rect, CornerRadius::same(3), Stroke::new(1.0, if resp.hovered() { TEXT } else { BORDER }), egui::StrokeKind::Inside);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(13.0), colour);
    resp.on_hover_text(tip)
}

/// A 24 x 22 flat button with a painted or lettered face.
fn flat(ui: &mut Ui, enabled: bool, active: bool, tip: &str, paint: impl FnOnce(&egui::Painter, Rect, Color32)) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 20.0), sense);
    let hovered = enabled && resp.hovered();
    if hovered {
        ui.painter().rect_filled(rect, CornerRadius::same(3), BG_HOVER);
    }
    let colour = if !enabled { TEXT_MUTED.gamma_multiply(0.5) } else if hovered || active { TEXT } else { TEXT_MUTED };
    paint(ui.painter(), rect, colour);
    resp.on_hover_text(if enabled { tip.to_owned() } else { format!("{tip}: no photos to show") })
}

fn right_side(ui: &mut Ui, input: &Input, out: &mut Vec<Command>) {
    ui.spacing_mut().item_spacing.x = 2.0;
    // Right to left: Settings, Folder Manager, Slideshow, Places, Tags.
    if flat(ui, true, false, "Settings", |p, r, c| {
        p.text(r.center(), Align2::CENTER_CENTER, "\u{2699}", FontId::proportional(13.0), c);
    })
    .clicked()
    {
        out.push(Command::Settings);
    }
    if flat(ui, true, false, "Folder Manager", |p, r, c| {
        let o = r.center() - Vec2::new(7.0, 5.0);
        let s = Stroke::new(1.2, c);
        p.line(vec![o + Vec2::new(0.0, 1.5), o + Vec2::new(0.0, 10.0), o + Vec2::new(14.0, 10.0), o + Vec2::new(14.0, 3.0), o + Vec2::new(6.0, 3.0), o + Vec2::new(4.5, 0.0), o + Vec2::new(1.5, 0.0), o + Vec2::new(0.0, 1.5)], s);
    })
    .clicked()
    {
        out.push(Command::FolderManager);
    }
    if flat(ui, input.can_slideshow, false, "Slideshow (Ctrl+4)", |p, r, c| {
        let m = r.center();
        p.add(egui::Shape::convex_polygon(vec![m + Vec2::new(-3.5, -5.0), m + Vec2::new(-3.5, 5.0), m + Vec2::new(5.0, 0.0)], c, Stroke::NONE));
    })
    .clicked()
    {
        out.push(Command::Slideshow);
    }
    let wide = |ui: &mut Ui, label: &str, enabled: bool, active: bool, tip: &str| {
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(11.0), TEXT);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(galley.size().x + 12.0, 20.0), sense);
        let hovered = enabled && resp.hovered();
        if hovered || active {
            ui.painter().rect_filled(rect, CornerRadius::same(3), if active { BG_SELECTED } else { BG_HOVER });
        }
        let colour = if !enabled { TEXT_MUTED.gamma_multiply(0.5) } else if hovered || active { TEXT } else { TEXT_MUTED };
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.0), colour);
        resp.on_hover_text(if enabled { tip.to_owned() } else { format!("{tip}: {NOT_BUILT}") })
    };
    if wide(ui, "Places", true, input.places_open, "Places").clicked() {
        out.push(Command::ShowPlaces);
    }
    if wide(ui, "Tags", true, input.tags_open, "Tags (Ctrl+T)").clicked() {
        out.push(Command::ToggleTags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_root_shows_its_phase() {
        let (fill, label) = scan_label(&ScanSummary::Single { phase: "faces", done: 1500, total: 3000 });
        assert_eq!(fill, 0.5);
        assert_eq!(label, "Finding faces... 1,500/3,000");
        assert_eq!(scan_label(&ScanSummary::Single { phase: "ingest", done: 1, total: 4 }).1, "Generating thumbnails... 1/4");
    }

    #[test]
    fn several_roots_show_per_phase_sums_in_a_fixed_order() {
        let scan = ScanSummary::Multi { roots: 2, phases: vec![("ingest", 5, 10), ("stat", 3, 3)], done: 8, total: 13 };
        let (fill, label) = scan_label(&scan);
        assert!((fill - 8.0 / 13.0).abs() < 1e-6);
        assert_eq!(label, "Indexing 2 folders -- index 3/3 \u{b7} thumbs 5/10");
    }

    #[test]
    fn a_selection_makes_the_bar_taller() {
        assert_eq!(height(0), 24.0);
        assert_eq!(height(3), 32.0);
    }
}
