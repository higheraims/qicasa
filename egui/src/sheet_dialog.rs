//! File > Print Contact Sheet and the album variant: sheet size, columns, margin and
//! label, with a live "N photos to M sheets" line. OK hands the options back; the app
//! then asks for a folder and runs the export. It writes JPEG files into that folder
//! and has no system print step.

use eframe::egui::{self, Id, RichText};
use qicasa_core::contact_sheet::{layout, LabelMode, SheetLayout, SheetOptions};

use crate::export::Source;
use crate::modal::{self, Outcome, Spec};
use crate::photo_dialogs::{actions, btn, label, note};
use crate::people::widgets::thousands;

/// The sheet sizes (`PRESETS`): id, text, width, height. Custom is the entry after them.
const PRESETS: [(&str, &str, u32, u32); 4] = [
    ("a4p", "A4 portrait (1240 \u{d7} 1754)", 1240, 1754),
    ("a4l", "A4 landscape (1754 \u{d7} 1240)", 1754, 1240),
    ("letter", "Letter portrait (1275 \u{d7} 1650)", 1275, 1650),
    ("screen", "Screen (1920 \u{d7} 1080)", 1920, 1080),
];
const CUSTOM: usize = PRESETS.len();

pub enum Answer {
    Open,
    Close,
    /// OK: write sheets with these options.
    Run(SheetOptions),
}

pub struct SheetDlg {
    pub source: Source,
    /// Fixed for the life of the dialog, so its drop-downs keep their open state between frames.
    id: Id,
    preset: usize,
    width: String,
    height: String,
    columns: String,
    margin: String,
    label: LabelMode,
}

/// A whole number from a box, or `None` (an empty or non-numeric box is not a number).
fn whole(text: &str) -> Option<u32> {
    text.trim().parse().ok()
}

impl SheetDlg {
    pub fn new(source: Source) -> Self {
        SheetDlg { source, id: Id::unique("sheet-dialog"), preset: 0, width: "1600".to_owned(), height: "1200".to_owned(), columns: "4".to_owned(), margin: "24".to_owned(), label: LabelMode::Filename }
    }

    /// The options the boxes hold, when every number parses.
    fn options(&self) -> Option<SheetOptions> {
        let (width, height) = match PRESETS.get(self.preset) {
            Some(p) => (p.2, p.3),
            None => (whole(&self.width)?, whole(&self.height)?),
        };
        Some(SheetOptions { width, height, columns: whole(&self.columns)?, margin: whole(&self.margin)?, label: self.label })
    }

    /// The options and their grid, if core would accept them.
    fn valid(&self) -> Option<(SheetOptions, SheetLayout)> {
        let options = self.options()?;
        let grid = layout(&options).ok()?;
        Some((options, grid))
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Answer {
        let valid = self.valid();
        let count = self.source.count;
        let mut answer = Answer::Open;
        let spec = Spec { title: "Print Contact Sheet", width: 360.0, buttons: &[], enter: None };
        let outcome = modal::show(ctx, self.id, &spec, |ui| {
            label(ui, "Sheet size");
            let current = PRESETS.get(self.preset).map_or("Custom\u{2026}", |p| p.1);
            egui::ComboBox::from_id_salt("sheet-preset").selected_text(RichText::new(current).size(12.0)).width(ui.available_width() - 8.0).show_ui(ui, |ui| {
                for (i, p) in PRESETS.iter().enumerate() {
                    ui.selectable_value(&mut self.preset, i, RichText::new(p.1).size(12.0));
                }
                ui.selectable_value(&mut self.preset, CUSTOM, RichText::new("Custom\u{2026}").size(12.0));
            });
            if self.preset == CUSTOM {
                label(ui, "Width \u{d7} height (px)");
                ui.horizontal(|ui| {
                    for text in [&mut self.width, &mut self.height] {
                        ui.add(egui::TextEdit::singleline(text).desired_width(100.0).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)));
                    }
                });
            }
            label(ui, "Columns (1\u{2013}12)");
            ui.add(egui::TextEdit::singleline(&mut self.columns).desired_width(100.0).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)));
            label(ui, "Margin (px)");
            ui.add(egui::TextEdit::singleline(&mut self.margin).desired_width(100.0).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)));
            label(ui, "Labels");
            let names = [(LabelMode::None, "None"), (LabelMode::Filename, "Filename"), (LabelMode::Caption, "Caption (filename if none)")];
            let current = names.iter().find(|n| n.0 == self.label).map_or("", |n| n.1);
            egui::ComboBox::from_id_salt("sheet-label").selected_text(RichText::new(current).size(12.0)).width(ui.available_width() - 8.0).show_ui(ui, |ui| {
                for (mode, text) in names {
                    ui.selectable_value(&mut self.label, mode, RichText::new(text).size(12.0));
                }
            });
            note(ui, &summary(count, valid.as_ref().map(|v| v.1.per_sheet as usize)));
            if let Some(i) = actions(ui, &[btn("OK", true, valid.is_some()), btn("Cancel", false, true)]) {
                match (i, &valid) {
                    (0, Some((options, _))) => answer = Answer::Run(options.clone()),
                    _ => answer = Answer::Close,
                }
            }
        });
        if matches!(answer, Answer::Open) && outcome == Outcome::Dismissed {
            return Answer::Close;
        }
        answer
    }
}

/// The line under the boxes: how many sheets the photos fill, or why none can be made.
pub fn summary(count: usize, per_sheet: Option<usize>) -> String {
    match per_sheet {
        Some(per) => {
            let sheets = if count > 0 { count.div_ceil(per) } else { 0 };
            format!("{} photo{} \u{2192} {} sheet{} of {} per sheet", thousands(count as i64), if count == 1 { "" } else { "s" }, thousands(sheets as i64), if sheets == 1 { "" } else { "s" }, per)
        }
        None => "These settings do not leave room for photos.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dlg(count: usize) -> SheetDlg {
        SheetDlg::new(Source::photos((0..count as i64).collect()))
    }

    #[test]
    fn the_defaults_are_a4_portrait_four_columns() {
        let d = dlg(10);
        let (o, grid) = d.valid().unwrap();
        assert_eq!((o.width, o.height, o.columns, o.margin, o.label), (1240, 1754, 4, 24, LabelMode::Filename));
        // 4 columns on 1240 px with 24 px margins: 280 px cells, and 5 rows fit with their label bands.
        assert_eq!((grid.cell, grid.rows, grid.per_sheet), (280, 5, 20));
    }

    #[test]
    fn a_custom_size_reads_its_boxes() {
        let mut d = dlg(1);
        d.preset = CUSTOM;
        d.width = "800".into();
        d.height = "600".into();
        d.columns = "2".into();
        let (o, _) = d.valid().unwrap();
        assert_eq!((o.width, o.height), (800, 600));
        d.width = "".into();
        assert!(d.valid().is_none());
        d.width = "abc".into();
        assert!(d.valid().is_none());
        d.width = "-5".into();
        assert!(d.valid().is_none());
    }

    #[test]
    fn settings_core_rejects_leave_ok_off() {
        let mut d = dlg(1);
        d.columns = "0".into();
        assert!(d.valid().is_none());
        d.columns = "13".into();
        assert!(d.valid().is_none());
        d.columns = "4".into();
        d.margin = "400".into();
        assert!(d.valid().is_none(), "a margin over a quarter of the width");
        d.margin = "2.5".into();
        assert!(d.valid().is_none());
        // Cells under 32 px.
        d.margin = "0".into();
        d.preset = CUSTOM;
        d.width = "200".into();
        d.columns = "12".into();
        assert!(d.valid().is_none());
    }

    #[test]
    fn the_summary_counts_sheets() {
        assert_eq!(summary(1, Some(20)), "1 photo \u{2192} 1 sheet of 20 per sheet");
        assert_eq!(summary(41, Some(20)), "41 photos \u{2192} 3 sheets of 20 per sheet");
        assert_eq!(summary(0, Some(20)), "0 photos \u{2192} 0 sheets of 20 per sheet");
        assert_eq!(summary(5, None), "These settings do not leave room for photos.");
    }
}
