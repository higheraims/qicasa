//! The viewer's info panel: file name, star, rotate, caption,
//! histogram, EXIF and the trash button.

use eframe::egui::{self, Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, Vec2};
use qicasa_core::api::library::ExifInfo;
use qicasa_core::types::FileRow;

use qicasa_core::edits::EditOp;

use super::actions::Fix;
use super::{ExifData, Viewer};
use crate::library::Library;
use crate::style::*;

/// `#f0c040`, the starred colour of the star toggle.
const STAR_ON: Color32 = Color32::from_rgb(0xf0, 0xc0, 0x40);
/// The delete button colour on hover.
const DANGER: Color32 = Color32::from_rgb(0xd0, 0x40, 0x40);
/// Caption background (input background).
const BG_INPUT: Color32 = Color32::from_rgb(0x2a, 0x2a, 0x2a);
const SECTION_GAP: f32 = 16.0;

impl Viewer {
    pub(super) fn info_panel(&mut self, ui: &mut egui::Ui, lib: &mut Library) {
        let panel = ui.max_rect();
        let writable = self.current_error().is_none();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            let width = ui.available_width();

            // File name: leaves room for the close button.
            ui.scope(|ui| {
                ui.set_max_width(width - 28.0);
                ui.add(egui::Label::new(RichText::new(&self.row.name).size(13.0).strong().color(TEXT)).wrap());
            });
            ui.add_space(SECTION_GAP - 6.0);

            let starred = self.row.rating > 0;
            let tip = if starred { "Unstar (Space)" } else { "Star (Space)" };
            if star_toggle(ui, starred, writable).on_hover_text(tip).clicked() {
                self.toggle_star(lib);
            }
            ui.add_space(SECTION_GAP - 6.0);

            // A video takes only a trim: none of the image edits, and no histogram.
            let is_video = self.video.is_some();
            if is_video {
                self.trim_tools(ui, writable);
            } else {
                self.edit_tools(ui, writable);
            }
            ui.add_space(SECTION_GAP - 6.0);

            self.caption_box(ui, lib, writable && !self.editing());
            ui.add_space(SECTION_GAP - 6.0);

            if !is_video {
                self.histogram_section(ui);
                ui.add_space(SECTION_GAP - 6.0);
            }

            let video_details = is_video.then(|| video_details(&self.row, self.video.as_ref().and_then(|p| p.trim())));
            section_heading(ui, if is_video { "DETAILS" } else { "EXIF" });
            let clicks = exif_rows(ui, &self.row, video_details.as_ref().or(self.exif.as_ref().filter(|e| e.id == self.row.id)));
            if let Some((lat, lon)) = clicks.show_on_map {
                self.show_on_map = Some((self.row.id, lat, lon));
            }
            self.adjust_request |= clicks.adjust;
            ui.add_space(SECTION_GAP - 6.0);

            if outline_button(ui, "Move to Trash", 12.0, writable && !self.editing(), DANGER).on_hover_text("Move to trash (Delete)").clicked() {
                self.confirm_delete = true;
            }
        });

        // Close button: top right, over the scroll area.
        let close = Rect::from_min_size(egui::pos2(panel.right() + 16.0 - 10.0 - 28.0, panel.top() - 16.0 + 6.0), Vec2::new(28.0, 24.0));
        let resp = ui.interact(close, ui.scope_id().with("close"), Sense::click());
        let colour = if resp.hovered() { TEXT } else { TEXT_MUTED };
        ui.painter().text(close.center(), egui::Align2::CENTER_CENTER, "\u{2715}", FontId::proportional(16.0), colour);
        if resp.on_hover_text("Close (Esc)").clicked() {
            // In an edit mode the close button leaves the mode.
            if self.editing() {
                self.cancel_edit();
            } else {
                self.closing = true;
            }
        }
    }

    /// A video's Trim button, and Undo Trim once it has one.
    fn trim_tools(&mut self, ui: &mut egui::Ui, writable: bool) {
        let Some(player) = self.video.as_ref() else { return };
        let free = writable && player.ready() && !player.trimming();
        let trimmed = player.trim().is_some();
        let (mut begin, mut undo) = (false, false);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
            begin = mode_button(ui, "Trim", free).on_hover_text("Choose where the video starts and ends. The file is not changed.").clicked();
            undo = small_button(ui, "Undo trim", free && trimmed).on_hover_text("Play the whole video again").clicked();
        });
        if begin {
            if let Some(player) = self.video.as_mut() {
                player.begin_trim();
            }
        }
        if undo {
            self.save_trim(None);
        }
    }

    /// The rotate, one-tap and undo-all buttons.
    /// The row is rotate, Crop, Straighten, Red-eye, Retouch, Text, Tuning, Effects.
    fn edit_tools(&mut self, ui: &mut egui::Ui, writable: bool) {
        let editing = self.editing();
        let free = writable && !editing;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
            if outline_button(ui, "\u{27f2}", 16.0, free, TEXT).on_hover_text("Rotate counter-clockwise (Ctrl+Shift+R)").clicked() {
                self.rotate(3);
            }
            if outline_button(ui, "\u{27f3}", 16.0, free, TEXT).on_hover_text("Rotate clockwise (Ctrl+R)").clicked() {
                self.rotate(1);
            }
            if mode_button(ui, "Crop", free).on_hover_text("Crop").clicked() {
                self.enter_crop();
            }
            if mode_button(ui, "Straighten", free).on_hover_text("Straighten").clicked() {
                self.enter_tilt();
            }
            if mode_button(ui, "Red-eye", free).on_hover_text("Red-eye").clicked() {
                self.enter_redeye();
            }
            if mode_button(ui, "Retouch", free).on_hover_text("Retouch").clicked() {
                self.enter_retouch();
            }
            if mode_button(ui, "Text", free).on_hover_text("Text").clicked() {
                self.enter_text();
            }
            if mode_button(ui, "Tuning", free).on_hover_text("Tuning").clicked() {
                self.enter_tune();
            }
            if mode_button(ui, "Effects", free).on_hover_text("Effects").clicked() {
                self.enter_effects();
            }
        });
        let has = |op: fn(&EditOp) -> bool| self.edits.iter().any(op);
        let fixes = [
            (Fix::Enhance, "I'm Feeling Lucky", has(|o| matches!(o, EditOp::Enhance))),
            (Fix::AutoLight, "Auto Contrast", has(|o| matches!(o, EditOp::AutoLight))),
            (Fix::AutoColor, "Auto Color", has(|o| matches!(o, EditOp::AutoColor))),
        ];
        let can_fix = free && !self.saving();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
            for (fix, label, on) in fixes {
                let text = if on { format!("Undo {label}") } else { label.to_owned() };
                if small_button(ui, &text, can_fix).clicked() {
                    self.toggle_fix(fix);
                }
            }
        });
        if small_button(ui, "Undo all edits", free && !self.edits.is_empty()).on_hover_text("Remove every edit from this photo").clicked() {
            self.confirm_clear = true;
        }
    }

    fn caption_box(&mut self, ui: &mut egui::Ui, lib: &mut Library, writable: bool) {
        section_heading(ui, "CAPTION");
        let id = egui::Id::unique("viewer_caption");
        let focused = ui.memory(|m| m.has_focus(id));
        // Ctrl+Enter saves and keeps the focus, before the box sees it as a newline.
        if focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)) {
            self.commit_caption(lib);
        }
        let dirty = self.caption_for == Some(self.row.id) && self.caption.trim() != self.row.caption.as_deref().unwrap_or("");
        let border = if focused { ACCENT } else if dirty { ACCENT_LIGHT } else { BORDER };
        let frame = egui::Frame::new().fill(BG_INPUT).stroke(Stroke::new(1.0, border)).corner_radius(CornerRadius::same(4)).inner_margin(egui::Margin::symmetric(8, 6));
        let resp = frame
            .show(ui, |ui| {
                ui.add_enabled(
                    writable,
                    egui::TextEdit::multiline(&mut self.caption)
                        .id(id)
                        .frame(egui::Frame::NONE)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .font(FontId::proportional(12.0))
                        .text_color(TEXT)
                        .hint_text(RichText::new("Add a caption\u{2026}").color(TEXT_MUTED)),
                )
            })
            .inner;
        self.caption_focus = resp.has_focus();
        if resp.lost_focus() {
            self.commit_caption(lib);
        }
    }

    fn histogram_section(&mut self, ui: &mut egui::Ui) {
        // In an edit mode the histogram stays open, with a plain heading (it is the live preview's).
        let open = self.hist_open || self.editing();
        if self.editing() {
            section_heading(ui, "HISTOGRAM");
        } else {
            let label = format!("{} HISTOGRAM", if self.hist_open { "\u{25be}" } else { "\u{25b8}" });
            let resp = ui.add(egui::Label::new(RichText::new(label).size(11.0).extra_letter_spacing(0.55).color(TEXT_MUTED)).sense(Sense::click()));
            if resp.clicked() {
                self.hist_open = !self.hist_open;
            }
        }
        if !open {
            return;
        }
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 82.0), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(0x11, 0x11, 0x11));
        ui.painter().rect_stroke(rect, CornerRadius::same(3), Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
        if let Some((_, _, hist)) = self.display() {
            draw_histogram(ui, rect.shrink(1.0), hist);
        }
        if let Some(e) = self.exif.as_ref().filter(|e| e.id == self.row.id) {
            let b = basics(&e.info);
            let parts: Vec<String> = [b.camera, b.exposure, b.aperture, if b.iso.is_empty() { String::new() } else { format!("ISO {}", b.iso) }, b.focal].into_iter().filter(|p| !p.is_empty()).collect();
            if !parts.is_empty() {
                ui.add(egui::Label::new(RichText::new(parts.join(" \u{b7} ")).size(11.0).color(TEXT_MUTED)).wrap());
            }
        }
    }
}

fn section_heading(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.0).extra_letter_spacing(0.55).color(TEXT_MUTED));
}

/// Viewer star toggle: a bare 26px glyph that brightens on hover.
fn star_toggle(ui: &mut egui::Ui, starred: bool, enabled: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(if starred { "\u{2605}" } else { "\u{2606}" }.to_owned(), FontId::proportional(26.0), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size(), if enabled { Sense::click() } else { Sense::hover() });
    let on = starred || (enabled && resp.hovered());
    let mut colour = if on { STAR_ON } else { TEXT_MUTED };
    if !enabled {
        colour = colour.gamma_multiply(0.4);
    }
    ui.painter().galley(rect.min, galley, colour);
    resp
}

/// Viewer edit mode button: an outline button with 11px text and 8px side padding.
fn mode_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    padded_button(ui, text, 11.0, Vec2::new(16.0, 12.0), enabled)
}

/// One-tap and undo-all buttons: 11px text, 5px 10px padding.
fn small_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    padded_button(ui, text, 11.0, Vec2::new(20.0, 10.0), enabled)
}

fn padded_button(ui: &mut egui::Ui, text: &str, size: f32, pad: Vec2, enabled: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(size), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + pad, if enabled { Sense::click() } else { Sense::hover() });
    let lit = enabled && resp.hovered();
    let mut colour = if lit { TEXT } else { TEXT_MUTED };
    let mut border = if lit { TEXT } else { BORDER };
    if !enabled {
        colour = colour.gamma_multiply(0.4);
        border = border.gamma_multiply(0.4);
    }
    ui.painter().rect_stroke(rect, CornerRadius::same(4), Stroke::new(1.0, border), egui::StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, colour);
    resp
}

/// A bordered button, for rotate and delete. `hover` is the
/// border and text colour under the pointer.
fn outline_button(ui: &mut egui::Ui, text: &str, size: f32, enabled: bool, hover: Color32) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(size), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(20.0, 12.0), if enabled { Sense::click() } else { Sense::hover() });
    let lit = enabled && resp.hovered();
    let mut colour = if lit { hover } else { TEXT_MUTED };
    let mut border = if lit { hover } else { BORDER };
    if !enabled {
        colour = colour.gamma_multiply(0.4);
        border = border.gamma_multiply(0.4);
    }
    ui.painter().rect_stroke(rect, CornerRadius::same(4), Stroke::new(1.0, border), egui::StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, colour);
    resp
}

/// Three translucent channel fills added together, as the canvas version does.
fn draw_histogram(ui: &egui::Ui, rect: Rect, hist: &[[u32; 256]; 3]) {
    // Scale to the tallest interior bin so clipped black and white spikes at the ends do not flatten the rest.
    let max = hist.iter().flat_map(|c| c[1..255].iter()).copied().max().unwrap_or(1).max(1) as f32;
    // Alpha 0 on a premultiplied colour adds to what is underneath.
    let tints = [(255.0, 60.0, 60.0), (60.0, 220.0, 60.0), (70.0, 110.0, 255.0)];
    let mut mesh = egui::Mesh::default();
    let bar_w = rect.width() / 256.0;
    for (c, (r, g, b)) in tints.into_iter().enumerate() {
        let colour = Color32::from_rgba_premultiplied((r * 0.55) as u8, (g * 0.55) as u8, (b * 0.55) as u8, 0);
        for (i, &n) in hist[c].iter().enumerate() {
            let h = (n as f32 / max).min(1.0) * rect.height();
            if h < 0.5 {
                continue;
            }
            let x = rect.left() + i as f32 * bar_w;
            mesh.add_colored_rect(Rect::from_min_max(egui::pos2(x, rect.bottom() - h), egui::pos2(x + bar_w, rect.bottom())), colour);
        }
    }
    ui.painter().add(egui::Shape::mesh(mesh));
}

struct Basics {
    camera: String,
    exposure: String,
    aperture: String,
    iso: String,
    focal: String,
}

/// The EXIF fields the panel shows up front.
fn basics(e: &ExifInfo) -> Basics {
    Basics {
        camera: [e.make.as_deref(), e.model.as_deref()].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" "),
        exposure: e.exposure.as_ref().map(|x| format!("{x} s")).unwrap_or_default(),
        aperture: e.aperture.clone().unwrap_or_default(),
        iso: e.iso.map(|i| i.to_string()).unwrap_or_default(),
        focal: e.focal_length.clone().unwrap_or_default(),
    }
}

enum Value {
    Text(String),
    Muted(String),
    /// A date followed by the Adjust link (`viewer-exif-adjust`).
    Dated(String),
    Location { text: String, coords: String, lat: f64, lon: f64 },
}

/// The rows `ExifPanel` builds, minus the Show on map link.
fn rows(row: &FileRow, exif: &ExifInfo, place: Option<&str>) -> Vec<(String, Value)> {
    let mut rows: Vec<(String, Value)> = Vec::new();
    if row.date_override.is_some() && row.taken_at.is_some() {
        // The sidecar date wins everywhere; the camera's own value stays visible.
        rows.push(("Date taken (adjusted)".to_owned(), Value::Dated(row.taken_at.map(format_taken).unwrap_or_default())));
        if let Some(d) = &exif.datetime {
            rows.push(("Camera date".to_owned(), Value::Muted(d.clone())));
        }
    } else {
        rows.push(("Date".to_owned(), Value::Dated(exif.datetime.clone().unwrap_or_else(|| "None".to_owned()))));
    }
    let b = basics(exif);
    if !b.camera.is_empty() {
        rows.push(("Camera".to_owned(), Value::Text(b.camera)));
    }
    if let Some(l) = exif.lens.as_ref().filter(|l| !l.is_empty()) {
        rows.push(("Lens".to_owned(), Value::Text(l.clone())));
    }
    for (label, value) in [("Exposure", b.exposure), ("Aperture", b.aperture), ("ISO", b.iso), ("Focal length", b.focal)] {
        if !value.is_empty() {
            rows.push((label.to_owned(), Value::Text(value)));
        }
    }
    // The row's effective location (a user-set one wins over EXIF), else the EXIF value.
    let loc = row.lat.zip(row.lon).or(exif.gps);
    if let Some((lat, lon)) = loc {
        let coords = format!("{lat:.5}, {lon:.5}");
        let text = place.map(|p| format!("{p} \u{b7} {coords}")).unwrap_or_else(|| coords.clone());
        rows.push(("Location".to_owned(), Value::Location { text, coords, lat, lon }));
    }
    for (label, value) in exif.other.iter().take(10) {
        rows.push((label.clone(), Value::Text(value.clone())));
    }
    rows
}

/// A video's rows, from what the scan read with ffprobe: the file itself is not read again.
fn video_details(row: &FileRow, trim: Option<(i64, i64)>) -> ExifData {
    let mut other = Vec::new();
    if let (Some(w), Some(h)) = (row.width, row.height) {
        other.push(("Dimensions".to_owned(), format!("{w} \u{d7} {h}")));
    }
    if let Some(d) = row.duration_ms {
        let text = match trim {
            Some((i, o)) => format!("{}, trimmed to {}", crate::style::format_duration(d), crate::style::format_duration(o.min(d) - i)),
            None => crate::style::format_duration(d),
        };
        other.push(("Length".to_owned(), text));
    }
    let info = ExifInfo {
        make: None,
        model: None,
        lens: None,
        exposure: None,
        aperture: None,
        iso: None,
        focal_length: None,
        datetime: row.taken_at.map(format_taken),
        gps: None,
        other,
    };
    ExifData { id: row.id, info: Box::new(info), place: None }
}

/// `ms` as `YYYY-MM-DD HH:MM:SS`.
fn format_taken(ms: i64) -> String {
    use time::format_description::{self, BorrowedFormatItem};
    let fmt: Vec<BorrowedFormatItem<'_>> = format_description::parse_borrowed::<2>("[year]-[month]-[day] [hour]:[minute]:[second]").unwrap_or_default();
    time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok().and_then(|d| d.format(&fmt).ok()).unwrap_or_default()
}

/// What the EXIF rows were clicked for this frame.
#[derive(Default)]
struct ExifClicks {
    /// "Show on map": the location.
    show_on_map: Option<(f64, f64)>,
    /// "Adjust...", beside the date.
    adjust: bool,
}

/// Draws the rows.
fn exif_rows(ui: &mut egui::Ui, row: &FileRow, exif: Option<&ExifData>) -> ExifClicks {
    let mut clicks = ExifClicks::default();
    let Some(exif) = exif else {
        ui.label(RichText::new("Loading EXIF\u{2026}").size(11.0).italics().color(TEXT_MUTED));
        return clicks;
    };
    let rows = rows(row, &exif.info, exif.place.as_deref());
    if rows.is_empty() {
        ui.label(RichText::new("No EXIF data").size(11.0).italics().color(TEXT_MUTED));
        return clicks;
    }
    for (label, value) in rows {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.allocate_ui(Vec2::new(90.0, 14.0), |ui| {
                ui.set_width(90.0);
                ui.add(egui::Label::new(RichText::new(&label).size(11.0).color(TEXT_MUTED)).truncate());
            });
            match value {
                Value::Text(t) => {
                    ui.add(egui::Label::new(RichText::new(t).size(11.0).color(TEXT)).wrap());
                }
                Value::Dated(t) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.add(egui::Label::new(RichText::new(t).size(11.0).color(TEXT)).wrap());
                        let link = ui.add(egui::Label::new(RichText::new("Adjust\u{2026}").size(11.0).color(ACCENT).underline()).sense(Sense::click()));
                        if link.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            clicks.adjust = true;
                        }
                    });
                }
                Value::Muted(t) => {
                    ui.add(egui::Label::new(RichText::new(t).size(11.0).color(TEXT_MUTED)).wrap());
                }
                Value::Location { text, coords, lat, lon } => {
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(RichText::new(text).size(11.0).color(TEXT)).wrap());
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if outline_button(ui, "Copy", 10.0, true, TEXT).on_hover_text("Copy coordinates").clicked() {
                                ui.ctx().copy_text(coords);
                            }
                            if outline_button(ui, "Show on map", 10.0, true, TEXT).on_hover_text("Show on the Places map").clicked() {
                                clicks.show_on_map = Some((lat, lon));
                            }
                        });
                    });
                }
            }
        });
        let y = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0, Color32::from_white_alpha(10)));
    }
    clicks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taken_date_formats_as_utc() {
        assert_eq!(format_taken(0), "1970-01-01 00:00:00");
        assert_eq!(format_taken(1_700_000_000_123), "2023-11-14 22:13:20");
    }

    fn plain_row() -> FileRow {
        FileRow {
            duration_ms: None,
            id: 1,
            name: "a.jpg".into(),
            mtime: 0,
            taken_at: None,
            rating: 0,
            caption: None,
            kind: qicasa_core::types::FileKind::SupportedImage,
            thumb_state: qicasa_core::types::ThumbState::Generated,
            hash: None,
            width: None,
            height: None,
            orientation: None,
            edit_digest: None,
            lat: None,
            lon: None,
            hidden: false,
            date_override: None,
            tags: vec![],
            file_tags: vec![],
            location_source: None,
        }
    }

    fn bare_exif(datetime: Option<&str>) -> ExifInfo {
        ExifInfo { make: None, model: None, lens: None, exposure: None, aperture: None, iso: None, focal_length: None, datetime: datetime.map(str::to_owned), gps: None, other: vec![] }
    }

    #[test]
    fn the_date_row_always_carries_the_adjust_link() {
        let first = |r: &[(String, Value)]| match &r[0] {
            (label, Value::Dated(text)) => Some((label.clone(), text.clone())),
            _ => None,
        };
        let none = rows(&plain_row(), &bare_exif(None), None);
        assert_eq!(first(&none), Some(("Date".to_owned(), "None".to_owned())));
        let dated = rows(&plain_row(), &bare_exif(Some("2024:07:17 14:30:00")), None);
        assert_eq!(first(&dated), Some(("Date".to_owned(), "2024:07:17 14:30:00".to_owned())));
        let adjusted = FileRow { date_override: Some(1), taken_at: Some(0), ..plain_row() };
        let r = rows(&adjusted, &bare_exif(Some("2024:07:17 14:30:00")), None);
        assert_eq!(first(&r), Some(("Date taken (adjusted)".to_owned(), "1970-01-01 00:00:00".to_owned())));
        assert!(matches!(r[1].1, Value::Muted(_)));
    }
}
