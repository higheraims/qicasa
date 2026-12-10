//! The dialogs of the photo and folder commands, on the shared modal helper:
//! Rename, Caption, Adjust Date and Time, Move to New Folder / Split Folder Here and
//! Folder Properties.
//!
//! Each dialog is drawn every frame while it is open and answers with an `Event`.
//! Rename and Move call core on their own thread and stay open to show its
//! error; the others hand back a `Job` for the app's worker and close.
//! Escape or a click outside closes any of them without doing anything.

use qicasa_core::pathkey::trim_key;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Id, Key, RichText, Vec2};
use qicasa_core::api;
use qicasa_core::api::library::MoveReport;
use qicasa_core::sidecar::FolderMeta;
use qicasa_core::types::FileRow;

use crate::modal::{self, Outcome, Spec};
use crate::ops::{format_taken, parse_taken, DateAction, Env, Job};
use crate::style::*;

pub enum Event {
    Open,
    Close,
    /// Close, and run this.
    Job(Job),
    /// Rename finished: core's updated row.
    Renamed(Box<FileRow>),
    /// Move finished (or was closed after listing what it skipped): the folder the photos went to.
    Moved { dest_dir: String },
}

pub enum PhotoDialog {
    Rename(RenameDlg),
    Caption(CaptionDlg),
    Date(DateDlg),
    Move(MoveDlg),
    Folder(FolderDlg),
}

impl PhotoDialog {
    pub fn show(&mut self, ctx: &egui::Context, env: &Env) -> Event {
        match self {
            PhotoDialog::Rename(d) => d.show(ctx, env),
            PhotoDialog::Caption(d) => d.show(ctx),
            PhotoDialog::Date(d) => d.show(ctx),
            PhotoDialog::Move(d) => d.show(ctx, env),
            PhotoDialog::Folder(d) => d.show(ctx),
        }
    }
}

// ── Pieces shared by the dialogs ────────────────────────────────────────────

const WIDTH: f32 = 360.0;

pub(crate) struct Btn<'a> {
    label: &'a str,
    primary: bool,
    enabled: bool,
}

pub(crate) const fn btn(label: &str, primary: bool, enabled: bool) -> Btn<'_> {
    Btn { label, primary, enabled }
}

/// Settings actions: the buttons in a row, left aligned, 12px above. Returns the one pressed.
pub(crate) fn actions(ui: &mut egui::Ui, buttons: &[Btn]) -> Option<usize> {
    ui.add_space(4.0);
    let mut pressed = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for (i, b) in buttons.iter().enumerate() {
            let fg = if b.primary { TEXT_ON_ACCENT } else { TEXT };
            let mut button = egui::Button::new(RichText::new(b.label).size(12.0).color(fg)).min_size(Vec2::new(0.0, 26.0));
            button = if b.primary { button.fill(ACCENT) } else { button.fill(egui::Color32::TRANSPARENT).stroke(egui::Stroke::new(1.0, BORDER)) };
            if ui.add_enabled(b.enabled, button).clicked() {
                pressed = Some(i);
            }
        }
    });
    pressed
}

/// Settings field label: 11px muted, above its input.
pub(crate) fn label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.0).color(TEXT_MUTED));
}

pub(crate) fn note(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(11.0).color(TEXT_MUTED)).wrap());
}

/// A one-line input of `width`, focused (and, when `select_all`, its text selected) the first time it is drawn.
/// Returns whether Enter was pressed in it.
pub(crate) fn line_edit(ui: &mut egui::Ui, id: Id, text: &mut String, hint: &str, width: f32, first: &mut bool, select_all: bool) -> bool {
    let mut out = egui::TextEdit::singleline(text).id(id).hint_text(hint).font(egui::FontId::proportional(12.0)).desired_width(width).margin(egui::Margin::symmetric(8, 5)).show(ui);
    if std::mem::take(first) {
        out.response.request_focus();
        if select_all {
            let len = text.chars().count();
            out.state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(len))));
            out.state.store(ui.ctx(), id);
        }
    }
    out.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
}

fn spec(title: &str) -> Spec<'_> {
    Spec { title, width: WIDTH, buttons: &[], enter: None }
}

fn what(count: usize) -> String {
    if count > 1 { format!("{} photos", crate::people::widgets::thousands(count as i64)) } else { "1 photo".to_owned() }
}

/// "a.b.jpg" as ("a.b", ".jpg"); a leading dot alone is not an extension (`splitExtension`).
pub fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

// ── Rename ──────────────────────────────────────────────────────────────────

pub struct RenameDlg {
    id: i64,
    name: String,
    stem: String,
    ext: String,
    error: Option<String>,
    busy: Option<Receiver<Result<FileRow, String>>>,
    first: bool,
}

impl RenameDlg {
    pub fn new(row: &FileRow) -> Self {
        let (stem, ext) = split_extension(&row.name);
        RenameDlg { id: row.id, name: row.name.clone(), stem: stem.to_owned(), ext: ext.to_owned(), error: None, busy: None, first: true }
    }

    fn submit(&mut self, env: &Env) {
        if self.busy.is_some() {
            return;
        }
        let stem = self.stem.trim();
        if stem.is_empty() {
            self.error = Some("The name cannot be empty.".to_owned());
            return;
        }
        let (id, new_name) = (self.id, format!("{stem}{}", self.ext));
        self.error = None;
        self.busy = Some(env.spawn(move |state, em| api::library::rename_file(state, em, id, new_name)));
    }

    fn show(&mut self, ctx: &egui::Context, env: &Env) -> Event {
        if let Some(rx) = &self.busy {
            match rx.try_recv() {
                Ok(Ok(row)) => return Event::Renamed(Box::new(row)),
                Ok(Err(e)) => {
                    self.error = Some(e);
                    self.busy = None;
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(30)),
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("The rename did not finish.".to_owned());
                    self.busy = None;
                }
            }
        }
        let title = format!("Rename: {}", self.name);
        let (mut submit, mut cancel) = (false, false);
        let outcome = modal::show(ctx, Id::unique("rename-dialog"), &spec(&title), |ui| {
            label(ui, "New name");
            ui.horizontal(|ui| {
                let ext_w = if self.ext.is_empty() { 0.0 } else { ui.painter().layout_no_wrap(self.ext.clone(), egui::FontId::proportional(11.0), TEXT_MUTED).size().x + 8.0 };
                submit |= line_edit(ui, Id::unique("rename-stem"), &mut self.stem, "", ui.available_width() - ext_w - 4.0, &mut self.first, true);
                if !self.ext.is_empty() {
                    label(ui, &self.ext);
                }
            });
            if let Some(e) = &self.error {
                ui.label(RichText::new(e).size(11.0).color(ERROR));
            }
            match actions(ui, &[btn("Rename", true, self.busy.is_none()), btn("Cancel", false, true)]) {
                Some(0) => submit = true,
                Some(_) => cancel = true,
                None => {}
            }
        });
        if submit {
            self.submit(env);
        }
        if cancel || outcome == Outcome::Dismissed {
            return Event::Close;
        }
        Event::Open
    }
}

// ── Caption ─────────────────────────────────────────────────────────────────

pub struct CaptionDlg {
    ids: Vec<i64>,
    text: String,
    /// How many of the photos already have a caption that applying overwrites.
    replacing: usize,
    first: bool,
}

impl CaptionDlg {
    pub fn new(rows: &[&FileRow]) -> Self {
        let text = match rows {
            [one] => one.caption.clone().unwrap_or_default(),
            _ => String::new(),
        };
        CaptionDlg { ids: rows.iter().map(|r| r.id).collect(), text, replacing: rows.iter().filter(|r| r.caption.as_deref().is_some_and(|c| !c.is_empty())).count(), first: true }
    }

    fn apply(&self) -> Event {
        let text = self.text.trim();
        Event::Job(Job::Caption { ids: self.ids.clone(), caption: (!text.is_empty()).then(|| text.to_owned()) })
    }

    fn show(&mut self, ctx: &egui::Context) -> Event {
        let title = format!("Caption {}", what(self.ids.len()));
        let mut event = Event::Open;
        let outcome = modal::show(ctx, Id::unique("caption-dialog"), &spec(&title), |ui| {
            label(ui, "Caption");
            if line_edit(ui, Id::unique("caption-text"), &mut self.text, "Leave empty to clear", ui.available_width(), &mut self.first, true) {
                event = self.apply();
            }
            if self.replacing > 0 {
                let n = self.ids.len();
                let warning = if self.replacing == n {
                    format!("Overwrites the existing caption on {}.", if n == 1 { "this photo".to_owned() } else { format!("all {}", crate::people::widgets::thousands(n as i64)) })
                } else {
                    format!("Overwrites the existing caption on {} of them.", crate::people::widgets::thousands(self.replacing as i64))
                };
                note(ui, &warning);
            }
            match actions(ui, &[btn("Apply", true, true), btn("Cancel", false, true)]) {
                Some(0) => event = self.apply(),
                Some(_) => event = Event::Close,
                None => {}
            }
        });
        if matches!(event, Event::Open) && outcome == Outcome::Dismissed {
            return Event::Close;
        }
        event
    }
}

// ── Adjust Date and Time ────────────────────────────────────────────────────

pub struct DateDlg {
    /// Each photo's id and date, in selection order.
    photos: Vec<(i64, Option<i64>)>,
    any_override: bool,
    text: String,
    shift: bool,
    first: bool,
}

impl DateDlg {
    pub fn new(rows: &[&FileRow]) -> Self {
        let first = rows.first();
        let start = first.and_then(|f| f.taken_at).or(first.map(|f| f.mtime)).unwrap_or(0);
        DateDlg { photos: rows.iter().map(|r| (r.id, r.taken_at)).collect(), any_override: rows.iter().any(|r| r.date_override.is_some()), text: format_taken(start), shift: false, first: true }
    }

    fn first_taken(&self) -> Option<i64> {
        self.photos.first().and_then(|p| p.1)
    }

    fn apply(&self) -> Option<Event> {
        let parsed = parse_taken(&self.text)?;
        let ids: Vec<i64> = self.photos.iter().map(|p| p.0).collect();
        let action = match self.first_taken().filter(|_| self.shift && self.photos.len() > 1) {
            Some(first) => DateAction::Shift { delta_ms: parsed - first, photos: self.photos.iter().filter_map(|(id, t)| t.map(|t| (*id, t))).collect() },
            None => DateAction::Set(format_taken(parsed)),
        };
        Some(Event::Job(Job::Date { ids, action }))
    }

    fn show(&mut self, ctx: &egui::Context) -> Event {
        let count = self.photos.len();
        let title = format!("Adjust Date and Time: {}", what(count));
        let can_shift = self.first_taken().is_some();
        let shifting = self.shift && can_shift;
        let skipped = self.photos.iter().filter(|p| p.1.is_none()).count();
        let valid = parse_taken(&self.text).is_some();
        let mut event = Event::Open;
        let outcome = modal::show(ctx, Id::unique("date-dialog"), &spec(&title), |ui| {
            let current = match self.first_taken() {
                Some(t) => format!("{}: {}", if count > 1 { "First photo" } else { "Current date" }, format_taken(t)),
                None => "This photo has no date.".to_owned(),
            };
            ui.label(RichText::new(current).size(12.0).color(TEXT_MUTED));
            label(ui, "New date and time");
            if line_edit(ui, Id::unique("date-text"), &mut self.text, "YYYY-MM-DD HH:MM:SS", ui.available_width(), &mut self.first, false) {
                if let Some(e) = self.apply() {
                    event = e;
                }
            }
            if !valid && !self.text.is_empty() {
                note(ui, "Use the form YYYY-MM-DD HH:MM:SS (UTC, as photo dates are read).");
            }
            if count > 1 {
                let choose = |ui: &mut egui::Ui, selected: bool, enabled: bool, text: &str| -> bool {
                    ui.horizontal_top(|ui| {
                        let r = ui.add_enabled(enabled, egui::RadioButton::new(selected, ""));
                        let l = ui.add_enabled(enabled, egui::Label::new(RichText::new(text).size(12.0)).wrap().sense(egui::Sense::click()));
                        r.clicked() || l.clicked()
                    })
                    .inner
                };
                if choose(ui, !shifting, true, "Set all selected photos to this date and time") {
                    self.shift = false;
                }
                if choose(ui, shifting, can_shift, "Shift all selected photos by the same amount (keeps their relative order)") {
                    self.shift = true;
                }
                if shifting && skipped > 0 {
                    note(ui, &format!("{} photo{} no date and will be skipped.", crate::people::widgets::thousands(skipped as i64), if skipped == 1 { " has" } else { "s have" }));
                }
                if !can_shift {
                    note(ui, "Shifting needs a date on the first photo.");
                }
            }
            let mut buttons = vec![btn("Apply", true, valid)];
            if self.any_override {
                buttons.push(btn("Revert to camera date", false, true));
            }
            buttons.push(btn("Cancel", false, true));
            let revert_at = self.any_override.then_some(1);
            match actions(ui, &buttons) {
                Some(0) => {
                    if let Some(e) = self.apply() {
                        event = e;
                    }
                }
                Some(i) if Some(i) == revert_at => event = Event::Job(Job::Date { ids: self.photos.iter().map(|p| p.0).collect(), action: DateAction::Revert }),
                Some(_) => event = Event::Close,
                None => {}
            }
        });
        if matches!(event, Event::Open) && outcome == Outcome::Dismissed {
            return Event::Close;
        }
        event
    }
}

// ── Move to New Folder / Split Folder Here ──────────────────────────────────

pub struct MoveDlg {
    ids: Vec<i64>,
    /// The directory the new folder is created in.
    parent: String,
    name: String,
    split: bool,
    error: Option<String>,
    busy: Option<Receiver<Result<MoveReport, String>>>,
    /// Files core left where they were, once the move has run.
    skipped: Option<Vec<(String, String)>>,
    first: bool,
}

/// The name cannot be empty, hold a slash, or be `.` or `..`.
pub fn invalid_folder_name(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n.contains('/') || n.contains('\\') || n == "." || n == ".."
}

impl MoveDlg {
    pub fn new(ids: Vec<i64>, parent: String, default_name: String, split: bool) -> Self {
        MoveDlg { ids, parent: trim_key(&parent).to_owned(), name: default_name, split, error: None, busy: None, skipped: None, first: true }
    }

    fn dest(&self) -> String {
        qicasa_core::pathkey::join_key(&self.parent, self.name.trim())
    }

    fn submit(&mut self, env: &Env) {
        if self.busy.is_some() || invalid_folder_name(&self.name) {
            return;
        }
        let (ids, dest) = (self.ids.clone(), self.dest());
        self.error = None;
        self.busy = Some(env.spawn(move |state, em| api::library::move_files(state, em, ids, dest)));
    }

    fn show(&mut self, ctx: &egui::Context, env: &Env) -> Event {
        if let Some(rx) = &self.busy {
            match rx.try_recv() {
                Ok(Ok(report)) if report.skipped.is_empty() => return Event::Moved { dest_dir: self.dest() },
                Ok(Ok(report)) => {
                    self.skipped = Some(report.skipped);
                    self.busy = None;
                }
                Ok(Err(e)) => {
                    self.error = Some(e);
                    self.busy = None;
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(30)),
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("The move did not finish.".to_owned());
                    self.busy = None;
                }
            }
        }
        let n = self.ids.len();
        let title = if self.split { "Split folder here".to_owned() } else { format!("Move {} to a new folder", what(n)) };
        let (mut submit, mut cancel, mut close_list) = (false, false, false);
        let outcome = modal::show(ctx, Id::unique("move-dialog"), &spec(&title), |ui| {
            if let Some(skipped) = &self.skipped {
                note(ui, &format!("Some photos could not be moved ({}):", crate::people::widgets::thousands(skipped.len() as i64)));
                egui::ScrollArea::vertical().max_height(160.0).auto_shrink([false, true]).show(ui, |ui| {
                    for (file, reason) in skipped {
                        // A bullet, then the file and why; `--` in place of a dash.
                        ui.add(egui::Label::new(RichText::new(format!("\u{2022} {file} -- {reason}")).size(11.0).color(TEXT_MUTED)).wrap());
                    }
                });
                if actions(ui, &[btn("Close", true, true)]).is_some() {
                    close_list = true;
                }
                return;
            }
            label(ui, "Folder name");
            submit |= line_edit(ui, Id::unique("move-name"), &mut self.name, "", ui.available_width(), &mut self.first, true);
            note(ui, &format!("Created in {}", self.parent));
            let invalid = invalid_folder_name(&self.name);
            if !self.name.is_empty() && invalid {
                note(ui, "The name cannot be empty or contain a slash.");
            }
            if let Some(e) = &self.error {
                note(ui, e);
            }
            match actions(ui, &[btn("Move", true, !invalid && self.busy.is_none()), btn("Cancel", false, true)]) {
                Some(0) => submit = true,
                Some(_) => cancel = true,
                None => {}
            }
        });
        if close_list {
            return Event::Moved { dest_dir: self.dest() };
        }
        if submit {
            self.submit(env);
        }
        if cancel || outcome == Outcome::Dismissed {
            // Closing the list of skipped files is still a finished move.
            return if self.skipped.is_some() { Event::Moved { dest_dir: self.dest() } } else { Event::Close };
        }
        Event::Open
    }
}

// ── Folder Properties ───────────────────────────────────────────────────────

pub struct FolderDlg {
    folder_id: i64,
    path: String,
    on_disk_name: String,
    initial: FolderMeta,
    name: String,
    date: String,
    description: String,
    first: bool,
}

/// Blank, or a calendar day as `YYYY-MM-DD`.
pub fn valid_folder_date(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    let mut p = t.split('-');
    let (Some(y), Some(m), Some(d), None) = (p.next(), p.next(), p.next(), p.next()) else { return false };
    let (Ok(y), Ok(m), Ok(d)) = (y.parse::<i32>(), m.parse::<u8>(), d.parse::<u8>()) else { return false };
    y.to_string().len() == 4 && time::Month::try_from(m).ok().is_some_and(|m| time::Date::from_calendar_date(y, m, d).is_ok())
}

impl FolderDlg {
    pub fn new(folder_id: i64, path: String, initial: FolderMeta) -> Self {
        let on_disk_name = qicasa_core::pathkey::key_name(&path).to_owned();
        FolderDlg {
            folder_id,
            name: initial.name.clone().unwrap_or_default(),
            date: initial.date.clone().unwrap_or_default(),
            description: initial.description.clone().unwrap_or_default(),
            path,
            on_disk_name,
            initial,
            first: true,
        }
    }

    fn save(&self) -> Event {
        // Fields the dialog does not edit (hidden) travel from `initial`. A blank field
        // goes out as an empty string, which core reads as "clear the override".
        let meta = FolderMeta { name: Some(self.name.trim().to_owned()), date: Some(self.date.trim().to_owned()), description: Some(self.description.clone()), ..self.initial.clone() };
        Event::Job(Job::FolderMeta { folder_id: self.folder_id, meta })
    }

    fn show(&mut self, ctx: &egui::Context) -> Event {
        let shown = self.initial.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&self.on_disk_name);
        let title = format!("Folder Properties: {shown}");
        let valid = valid_folder_date(&self.date);
        let mut event = Event::Open;
        let outcome = modal::show(ctx, Id::unique("folder-dialog"), &spec(&title), |ui| {
            label(ui, "Name");
            if line_edit(ui, Id::unique("folder-name"), &mut self.name, &self.on_disk_name, ui.available_width(), &mut self.first, false) && valid {
                event = self.save();
            }
            label(ui, "Date (blank = from the photos)");
            if line_edit(ui, Id::unique("folder-date"), &mut self.date, "YYYY-MM-DD", ui.available_width(), &mut false, false) && valid {
                event = self.save();
            }
            if !valid {
                note(ui, "Use the form YYYY-MM-DD.");
            }
            label(ui, "Description");
            ui.add(egui::TextEdit::multiline(&mut self.description).id(Id::unique("folder-description")).font(egui::FontId::proportional(12.0)).desired_rows(4).desired_width(ui.available_width()).margin(egui::Margin::symmetric(8, 5)));
            note(ui, &self.path);
            match actions(ui, &[btn("Save", true, valid), btn("Cancel", false, true)]) {
                Some(0) => event = self.save(),
                Some(_) => event = Event::Close,
                None => {}
            }
        });
        if matches!(event, Event::Open) && outcome == Outcome::Dismissed {
            return Event::Close;
        }
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date_dlg(photos: Vec<(i64, Option<i64>)>, text: &str, shift: bool) -> DateDlg {
        DateDlg { photos, any_override: false, text: text.into(), shift, first: false }
    }

    #[test]
    fn adjust_date_sets_shifts_or_refuses() {
        let day = 86_400_000;
        let base = parse_taken("2015-06-01 10:00:00").unwrap();
        // Set: every photo gets the typed date.
        let Some(Event::Job(Job::Date { ids, action })) = date_dlg(vec![(1, Some(base)), (2, None)], "2015-06-05 12:00:00", false).apply() else { panic!("no job") };
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(action, DateAction::Set("2015-06-05 12:00:00".into()));
        // Shift: the typed date is where the first photo goes; photos without a date are left out.
        let Some(Event::Job(Job::Date { action, .. })) = date_dlg(vec![(1, Some(base)), (2, None), (3, Some(base - day))], "2015-06-02 10:00:00", true).apply() else { panic!("no job") };
        assert_eq!(action, DateAction::Shift { delta_ms: day, photos: vec![(1, base), (3, base - day)] });
        // A shift with no date on the first photo falls back to set.
        let Some(Event::Job(Job::Date { action, .. })) = date_dlg(vec![(1, None), (2, Some(base))], "2015-06-02 10:00:00", true).apply() else { panic!("no job") };
        assert!(matches!(action, DateAction::Set(_)));
        // Nonsense applies nothing.
        assert!(date_dlg(vec![(1, None)], "soon", false).apply().is_none());
    }

    #[test]
    fn extensions_split_at_the_last_dot() {
        assert_eq!(split_extension("a.b.jpg"), ("a.b", ".jpg"));
        assert_eq!(split_extension(".hidden"), (".hidden", ""));
        assert_eq!(split_extension("plain"), ("plain", ""));
    }

    #[test]
    fn folder_names_may_not_be_empty_or_hold_a_slash() {
        assert!(invalid_folder_name(""));
        assert!(invalid_folder_name("  "));
        assert!(invalid_folder_name("a/b"));
        assert!(invalid_folder_name("a\\b"));
        assert!(invalid_folder_name(".."));
        assert!(!invalid_folder_name("2009-03-04"));
    }

    #[test]
    fn folder_dates_are_blank_or_a_real_day() {
        assert!(valid_folder_date(""));
        assert!(valid_folder_date("2009-03-04"));
        assert!(!valid_folder_date("2009-02-30"));
        assert!(!valid_folder_date("09-3-4"));
        assert!(!valid_folder_date("soon"));
    }
}
