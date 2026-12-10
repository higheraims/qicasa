//! Actions over a set of photos that run off the UI thread: rotate (and its
//! undo and redo), move to the trash, undo all edits, caption, hide, adjust
//! date, paste effects, and the folder writes. One worker runs them in
//! the order they were asked for, so two quick Ctrl+R presses reach core in
//! that order, and it reports progress for the status bar. Rows core returns are handed
//! back so the grid shows them at once.

use std::sync::{mpsc, Arc};

use eframe::egui;
use qicasa_core::api;
use qicasa_core::contact_sheet::SheetOptions;
use qicasa_core::edits::EditOp;
use qicasa_core::sidecar::FolderMeta;
use qicasa_core::types::FileRow;
use qicasa_core::AppState;

use crate::library::EguiEmitter;

/// A batch rotate, kept so Edit > Undo Rotate can turn the same photos back (`GridEdit`).
#[derive(Clone, Debug, PartialEq)]
pub struct GridEdit {
    pub ids: Vec<i64>,
    /// Clockwise quarter turns: 1 or 3.
    pub turns: u8,
}

/// How a finished rotate goes on the undo and redo stacks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Record {
    /// A new rotate: push to undo, clear redo.
    New,
    /// An undo: the entry moves to redo.
    Undo,
    /// A redo: the entry moves back to undo.
    Redo,
}

/// What Adjust Date and Time asks for (`AdjustDateAction`).
#[derive(Clone, Debug, PartialEq)]
pub enum DateAction {
    /// Every photo gets this date, `YYYY-MM-DD HH:MM:SS`.
    Set(String),
    /// Every photo with a date moves by this many milliseconds; `(id, taken_at)` of each.
    Shift { delta_ms: i64, photos: Vec<(i64, i64)> },
    /// Back to the camera date.
    Revert,
}

pub enum Job {
    Rotate { label: &'static str, ids: Vec<i64>, turns: u8, record: Record },
    Trash { ids: Vec<i64> },
    ClearEdits { ids: Vec<i64> },
    /// `None` clears the caption.
    Caption { ids: Vec<i64>, caption: Option<String> },
    Hidden { ids: Vec<i64>, hidden: bool },
    Date { ids: Vec<i64>, action: DateAction },
    PasteEffects { ids: Vec<i64>, ops: Vec<EditOp> },
    /// The Tags panel's box and Quick Tags: add these tags to every photo (`add_tags_many`).
    AddTags { ids: Vec<i64>, tags: Vec<String> },
    /// The Tags panel's x: take this tag off every photo that carries it (`remove_tags_many`).
    RemoveTag { ids: Vec<i64>, tag: String },
    FolderHidden { folder_id: i64, hidden: bool },
    /// The inline description editor: only the description changes, the rest of the folder's meta is kept.
    Description { folder_id: i64, description: String },
    FolderMeta { folder_id: i64, meta: FolderMeta },
    /// Folder > Remove from qicasa: a root is removed, a subfolder is ignored.
    RemoveFolder { root_id: Option<i64>, path: String },
    /// File > Add Folder to qicasa, and the Folder Manager's Add Folder: the scan runs on core's own thread.
    AddRoot { path: String },
    /// Tools > Import Picasa Metadata / Import XMP Face Tags over these roots (id, path); `single` is one named root, not All Folders.
    Import { kind: crate::imports::Kind, roots: Vec<(i64, String)>, single: bool },
    /// File > Export to Folder, and Export Album to Folder: copy or render into `dest`.
    Export { source: crate::export::Source, dest: String },
    /// File > Print Contact Sheet, and of an album: sheets written into `dest`.
    ContactSheet { source: crate::export::Source, dest: String, options: SheetOptions },
}

pub enum Msg {
    Started { label: &'static str, total: usize },
    /// A batch counted in folders, not photos (an import over library roots).
    StartedFolders { label: &'static str, total: usize },
    /// One photo is done; `row` is core's updated row when the job returns one.
    Step { row: Option<Box<FileRow>>, trashed: Option<i64>, failed: bool },
    Rotated { entry: GridEdit, record: Record },
    Finished,
    /// A one-off background task has something to tell the user (a dialog's text).
    Notice { title: &'static str, text: String },
    /// Core changed something that no event names (a date moved a folder, a root went):
    /// read the section list again.
    Relist,
    /// Copy All Effects read this photo's log.
    Copied { source: i64, ops: Vec<EditOp> },
    /// An edit log was replaced on these photos (Paste All Effects).
    Pasted(Vec<i64>),
    /// Tags were written: the tag list and any open tag page are read again.
    TagsChanged,
    /// An export or contact sheet ended, whatever its outcome.
    ExportDone,
}

/// What a background thread needs to call core and wake the UI.
#[derive(Clone)]
pub struct Env {
    pub state: Arc<AppState>,
    pub emitter: EguiEmitter,
    pub ctx: egui::Context,
}

impl Env {
    /// Run `f` on its own thread; the answer arrives on the receiver and the UI is woken.
    pub fn spawn<T: Send + 'static>(&self, f: impl FnOnce(&AppState, &EguiEmitter) -> T + Send + 'static) -> mpsc::Receiver<T> {
        let (tx, rx) = mpsc::channel();
        let env = self.clone();
        std::thread::spawn(move || {
            let _ = tx.send(f(&env.state, &env.emitter));
            env.ctx.request_repaint();
        });
        rx
    }
}

/// The ops Copy All Effects keeps: an allowlist, so an op
/// this build does not know never travels. Red-eye and retouch are position-specific.
pub fn pasteable(ops: Vec<EditOp>) -> Vec<EditOp> {
    ops.into_iter()
        .filter(|o| matches!(o, EditOp::Rotate { .. } | EditOp::Crop { .. } | EditOp::Tilt { .. } | EditOp::AutoLight | EditOp::AutoColor | EditOp::Enhance | EditOp::Tune { .. } | EditOp::Effect { .. } | EditOp::Text { .. }))
        .collect()
}

/// Unix ms to `YYYY-MM-DD HH:MM:SS`, UTC wall clock, the format `set_taken_at` takes.
pub fn format_taken(ms: i64) -> String {
    let d = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", d.year(), u8::from(d.month()), d.day(), d.hour(), d.minute(), d.second())
}

/// `YYYY-MM-DD HH:MM[:SS]` (a `T` works for the space) as Unix ms, UTC wall clock.
pub fn parse_taken(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, clock) = text.split_once([' ', 'T'])?;
    let mut d = date.trim().split('-');
    let (y, mo, da): (i32, u8, u8) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    if d.next().is_some() {
        return None;
    }
    let mut t = clock.trim().split(':');
    let (h, mi): (u8, u8) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    let se: u8 = t.next().map_or(Some(0), |s| s.parse().ok())?;
    if t.next().is_some() {
        return None;
    }
    let date = time::Date::from_calendar_date(y, time::Month::try_from(mo).ok()?, da).ok()?;
    let at = time::PrimitiveDateTime::new(date, time::Time::from_hms(h, mi, se).ok()?);
    Some(at.assume_utc().unix_timestamp() * 1000)
}

pub struct Ops {
    jobs: mpsc::Sender<Job>,
    pub events: mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    ctx: egui::Context,
    state: Arc<AppState>,
    emitter: EguiEmitter,
}

/// The undo and redo stacks of batch rotates; `GRID_UNDO_DEPTH` deep.
#[derive(Default)]
pub struct History {
    undo: Vec<GridEdit>,
    redo: Vec<GridEdit>,
}

const DEPTH: usize = 20;

impl History {
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// The entry Undo would reverse, taken off the stack.
    pub fn pop_undo(&mut self) -> Option<GridEdit> {
        self.undo.pop()
    }

    pub fn pop_redo(&mut self) -> Option<GridEdit> {
        self.redo.pop()
    }

    /// File a finished rotate where its kind says.
    pub fn record(&mut self, entry: GridEdit, record: Record) {
        match record {
            Record::New => {
                self.undo.push(entry);
                if self.undo.len() > DEPTH {
                    self.undo.remove(0);
                }
                self.redo.clear();
            }
            Record::Undo => self.redo.push(entry),
            Record::Redo => self.undo.push(entry),
        }
    }

    /// Forget photos that no longer exist.
    pub fn forget(&mut self, gone: &[i64]) {
        for stack in [&mut self.undo, &mut self.redo] {
            for e in stack.iter_mut() {
                e.ids.retain(|id| !gone.contains(id));
            }
            stack.retain(|e| !e.ids.is_empty());
        }
    }
}

/// Undoing a batch rotate is the complementary rotation over the same photos: a
/// photo that already carried a rotate has it merged by core, so popping the
/// trailing op would take the photo's own rotation with it.
pub fn inverse(turns: u8) -> u8 {
    (4 - turns % 4) % 4
}

impl Ops {
    pub fn new(ctx: &egui::Context, state: Arc<AppState>, emitter: EguiEmitter) -> Self {
        let (tx, events) = mpsc::channel();
        let (jobs, job_rx) = mpsc::channel::<Job>();
        {
            let (tx, ctx, state, em) = (tx.clone(), ctx.clone(), Arc::clone(&state), emitter.clone());
            std::thread::spawn(move || {
                for job in job_rx {
                    run(&state, &em, &tx, &ctx, job);
                    let _ = tx.send(Msg::Finished);
                    ctx.request_repaint();
                }
            });
        }
        Ops { jobs, events, tx, ctx: ctx.clone(), state, emitter }
    }

    pub fn env(&self) -> Env {
        Env { state: Arc::clone(&self.state), emitter: self.emitter.clone(), ctx: self.ctx.clone() }
    }

    /// Copy All Effects: read `source`'s edit log and keep the pasteable part; it comes back as `Msg::Copied`.
    pub fn copy_effects(&self, source: i64) {
        let (state, tx, ctx) = (Arc::clone(&self.state), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let msg = match api::edits::get_edits(&state, source) {
                Ok(ops) => Msg::Copied { source, ops: pasteable(ops) },
                Err(e) => Msg::Notice { title: "Copy All Effects", text: format!("Copy failed: {e}") },
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    pub fn submit(&self, job: Job) {
        let _ = self.jobs.send(job);
        self.ctx.request_repaint();
    }

    /// Rescan some library roots, each on its own thread so the queue is not held up.
    pub fn rescan(&self, root_ids: Vec<i64>) {
        for id in root_ids {
            let (state, em) = (Arc::clone(&self.state), self.emitter.clone());
            std::thread::spawn(move || {
                if let Err(e) = api::library::rescan_root(&state, &em, id) {
                    eprintln!("[egui] rescan_root failed: {e}");
                }
            });
        }
    }

    /// Tools > Re-cluster Unnamed Faces; the outcome comes back as a notice.
    pub fn recluster(&self) {
        let (state, em, tx, ctx) = (Arc::clone(&self.state), self.emitter.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let msg = match api::faces::recluster_unnamed(&state, &em) {
                Ok(r) => Msg::Notice {
                    title: "Re-cluster Unnamed Faces",
                    text: format!(
                        "Reassigned {} faces. Unnamed people: {} before, {} after.",
                        crate::people::widgets::thousands(r.reassigned),
                        crate::people::widgets::thousands(r.people_before),
                        crate::people::widgets::thousands(r.people_after)
                    ),
                },
                Err(e) => Msg::Notice { title: "Re-cluster Unnamed Faces", text: format!("Re-clustering failed: {e}") },
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }
}

fn run(state: &AppState, em: &EguiEmitter, tx: &mpsc::Sender<Msg>, ctx: &egui::Context, job: Job) {
    let step = |row: Option<FileRow>, trashed: Option<i64>, failed: bool| {
        let _ = tx.send(Msg::Step { row: row.map(Box::new), trashed, failed });
        ctx.request_repaint();
    };
    match job {
        Job::Rotate { label, ids, turns, record } => {
            let _ = tx.send(Msg::Started { label, total: ids.len() });
            let mut done = Vec::new();
            for id in ids {
                match api::edits::rotate_file(state, em, id, turns) {
                    Ok(row) => {
                        done.push(id);
                        step(Some(row), None, false);
                    }
                    Err(e) => {
                        eprintln!("[egui] rotate_file failed: {e}");
                        step(None, None, true);
                    }
                }
            }
            if !done.is_empty() {
                let entry = match record {
                    // An undo or redo reports the entry as it was first made, so the stacks line up.
                    Record::New => GridEdit { ids: done, turns },
                    _ => GridEdit { ids: done, turns: if record == Record::Undo { inverse(turns) } else { turns } },
                };
                let _ = tx.send(Msg::Rotated { entry, record });
            }
        }
        Job::Trash { ids } => {
            let _ = tx.send(Msg::Started { label: "Deleting", total: ids.len() });
            for id in ids {
                match api::library::delete_file(state, em, id) {
                    Ok(()) => step(None, Some(id), false),
                    Err(e) => {
                        eprintln!("[egui] delete_file failed: {e}");
                        step(None, None, true);
                    }
                }
            }
        }
        Job::Caption { ids, caption } => {
            let label = if caption.is_none() { "Clearing captions on" } else { "Captioning" };
            let _ = tx.send(Msg::Started { label, total: ids.len() });
            let result = match ids[..] {
                [id] => api::metadata::set_caption(state, em, id, caption).map(|row| vec![row]),
                _ => api::metadata::set_caption_many(state, em, ids.clone(), caption),
            };
            rows_done(&step, &ids, result, "set_caption");
        }
        Job::Hidden { ids, hidden } => {
            let _ = tx.send(Msg::Started { label: if hidden { "Hiding" } else { "Unhiding" }, total: ids.len() });
            let result = match ids[..] {
                [id] => api::metadata::set_hidden(state, em, id, hidden).map(|row| vec![row]),
                _ => api::metadata::set_hidden_many(state, em, ids.clone(), hidden),
            };
            rows_done(&step, &ids, result, "set_hidden");
            // A newly hidden photo leaves the lists unless Hidden Pictures is on.
            let _ = tx.send(Msg::Relist);
        }
        Job::Date { ids, action } => match action {
            DateAction::Shift { delta_ms, photos } => {
                let _ = tx.send(Msg::Started { label: "Shifting dates on", total: photos.len() });
                for (id, taken) in photos {
                    match api::metadata::set_taken_at(state, em, id, Some(format_taken(taken + delta_ms))) {
                        Ok(row) => step(Some(row), None, false),
                        Err(e) => {
                            eprintln!("[egui] set_taken_at failed: {e}");
                            step(None, None, true);
                        }
                    }
                }
                let _ = tx.send(Msg::Relist);
            }
            set_or_revert => {
                let taken = match set_or_revert {
                    DateAction::Set(t) => Some(t),
                    _ => None,
                };
                let _ = tx.send(Msg::Started { label: if taken.is_some() { "Setting dates on" } else { "Reverting dates on" }, total: ids.len() });
                let result = api::metadata::set_taken_at_many(state, em, ids.clone(), taken);
                rows_done(&step, &ids, result, "set_taken_at_many");
                let _ = tx.send(Msg::Relist);
            }
        },
        Job::PasteEffects { ids, ops } => {
            let _ = tx.send(Msg::Started { label: "Pasting effects", total: ids.len() });
            let mut done = Vec::new();
            for id in ids {
                match api::edits::set_edits(state, em, id, ops.clone()) {
                    Ok(row) => {
                        done.push(id);
                        step(Some(row), None, false);
                    }
                    Err(e) => {
                        eprintln!("[egui] set_edits failed: {e}");
                        step(None, None, true);
                    }
                }
            }
            let _ = tx.send(Msg::Pasted(done));
        }
        Job::AddTags { ids, tags } => {
            // No progress bar: the rows are patched and the tag list refreshed, nothing more.
            let result = api::metadata::add_tags_many(state, em, ids.clone(), tags);
            rows_done(&step, &ids, result, "add_tags_many");
            let _ = tx.send(Msg::TagsChanged);
        }
        Job::RemoveTag { ids, tag } => {
            let result = api::metadata::remove_tags_many(state, em, ids.clone(), vec![tag]);
            rows_done(&step, &ids, result, "remove_tags_many");
            let _ = tx.send(Msg::TagsChanged);
        }
        Job::Description { folder_id, description } => {
            // set_folder_meta replaces the whole object, so start from what the folder has now.
            let result = api::library::get_folder_meta(state, folder_id).and_then(|meta| api::library::set_folder_meta(state, em, folder_id, FolderMeta { description: Some(description), ..meta }));
            if let Err(e) = result {
                eprintln!("[egui] set description failed: {e}");
                let _ = tx.send(Msg::Notice { title: "Folder description", text: format!("Could not save the description: {e}") });
            }
            let _ = tx.send(Msg::Relist);
        }
        Job::FolderHidden { folder_id, hidden } => {
            if let Err(e) = api::library::set_folder_hidden(state, em, folder_id, hidden) {
                eprintln!("[egui] set_folder_hidden failed: {e}");
            }
            let _ = tx.send(Msg::Relist);
        }
        Job::FolderMeta { folder_id, meta } => {
            if let Err(e) = api::library::set_folder_meta(state, em, folder_id, meta) {
                eprintln!("[egui] set_folder_meta failed: {e}");
                let _ = tx.send(Msg::Notice { title: "Folder Properties", text: format!("Could not save folder properties: {e}") });
            }
            let _ = tx.send(Msg::Relist);
        }
        Job::RemoveFolder { root_id, path } => {
            let result = match root_id {
                Some(id) => api::library::remove_root(state, id),
                None => api::library::set_folder_ignored(state, em, path, true),
            };
            if let Err(e) = result {
                eprintln!("[egui] remove folder failed: {e}");
                let _ = tx.send(Msg::Notice { title: "Remove from qicasa", text: format!("Could not remove the folder: {e}") });
            }
            let _ = tx.send(Msg::Relist);
        }
        Job::AddRoot { path } => {
            if let Err(e) = api::library::add_root(state, em, path) {
                eprintln!("[egui] add_root failed: {e}");
                let _ = tx.send(Msg::Notice { title: "Add Folder", text: format!("Could not add the folder: {e}") });
            }
            // The new root and its folders reach the library once it lists again; the scan's events do the rest.
            let _ = tx.send(Msg::Relist);
        }
        Job::Import { kind, roots, single } => run_import(state, em, tx, ctx, kind, &roots, single),
        Job::Export { source, dest } => {
            let _ = tx.send(Msg::Started { label: "Exporting", total: source.count });
            let text = match api::export::export_photos(state, em, source.ids, source.album_id, dest) {
                Ok(report) => crate::export::export_text(&report),
                Err(e) => {
                    eprintln!("[egui] export_photos failed: {e}");
                    format!("Export failed: {e}")
                }
            };
            let _ = tx.send(Msg::Notice { title: "Export", text });
            let _ = tx.send(Msg::ExportDone);
        }
        Job::ContactSheet { source, dest, options } => {
            let _ = tx.send(Msg::Started { label: "Exporting", total: source.count });
            let text = match api::export::export_contact_sheet(state, em, source.ids, source.album_id, dest.clone(), options) {
                Ok(report) => crate::export::sheet_text(&report, &dest),
                Err(e) => {
                    eprintln!("[egui] export_contact_sheet failed: {e}");
                    format!("Contact sheet failed: {e}")
                }
            };
            let _ = tx.send(Msg::Notice { title: "Contact Sheet", text });
            let _ = tx.send(Msg::ExportDone);
        }
        Job::ClearEdits { ids } => {
            let _ = tx.send(Msg::Started { label: "Undoing edits", total: ids.len() });
            for id in ids {
                match api::edits::clear_edits(state, em, id) {
                    Ok(row) => step(Some(row), None, false),
                    Err(e) => {
                        eprintln!("[egui] clear_edits failed: {e}");
                        step(None, None, true);
                    }
                }
            }
        }
    }
}

/// Run an import over each root in turn, then tell the user what it found. A root that fails does not stop the others.
fn run_import(state: &AppState, em: &EguiEmitter, tx: &mpsc::Sender<Msg>, ctx: &egui::Context, kind: crate::imports::Kind, roots: &[(i64, String)], single: bool) {
    use crate::imports::{self, Kind};
    let _ = tx.send(Msg::StartedFolders { label: kind.label(), total: roots.len() });
    let (mut picasa, mut xmp, mut failures) = (Vec::new(), Vec::new(), Vec::new());
    for (id, path) in roots {
        let result = match kind {
            Kind::Picasa => api::library::import_picasa(state, em, *id).map(|r| picasa.push(r)),
            Kind::XmpFaces => api::faces::import_xmp_faces(state, em, *id).map(|r| xmp.push(r)),
        };
        let failed = result.is_err();
        if let Err(e) = result {
            eprintln!("[egui] import failed for a root: {e}");
            failures.push(if single { format!("{} failed: {e}", kind.title()) } else { format!("{path}: {e}") });
        }
        let _ = tx.send(Msg::Step { row: None, trashed: None, failed });
        ctx.request_repaint();
    }
    let report = match kind {
        Kind::Picasa if !picasa.is_empty() => Some(imports::format_picasa(&imports::sum_picasa(&picasa))),
        Kind::XmpFaces if !xmp.is_empty() => Some(imports::format_xmp(&imports::sum_xmp(&xmp))),
        _ => None,
    };
    let text = imports::outcome_text(single, roots.len(), report.as_deref(), &failures);
    let _ = tx.send(Msg::Notice { title: kind.title(), text });
}

/// Report a batch write's rows as finished steps, and each id core left out as a failed one.
fn rows_done(step: &dyn Fn(Option<FileRow>, Option<i64>, bool), ids: &[i64], result: Result<Vec<FileRow>, String>, what: &str) {
    match result {
        Ok(rows) => {
            let missing = ids.len().saturating_sub(rows.len());
            for row in rows {
                step(Some(row), None, false);
            }
            for _ in 0..missing {
                step(None, None, true);
            }
        }
        Err(e) => {
            eprintln!("[egui] {what} failed: {e}");
            for _ in ids {
                step(None, None, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taken_dates_round_trip_and_reject_nonsense() {
        let ms = parse_taken("2009-03-04 05:06:07").unwrap();
        assert_eq!(format_taken(ms), "2009-03-04 05:06:07");
        assert_eq!(parse_taken("2009-03-04T05:06"), parse_taken("2009-03-04 05:06:00"));
        assert_eq!(parse_taken("2009-02-30 00:00:00"), None);
        assert_eq!(parse_taken("2009-03-04"), None);
        assert_eq!(parse_taken("hello"), None);
        assert_eq!(parse_taken("2009-03-04 25:00:00"), None);
    }

    #[test]
    fn only_the_pasteable_ops_travel() {
        let kept = pasteable(vec![
            EditOp::Rotate { turns: 1 },
            EditOp::Redeye { rects: vec![] },
            EditOp::Retouch { strokes: vec![] },
            EditOp::Tilt { angle: 2.0 },
            EditOp::Unknown(serde_json::json!({"op": "future"})),
            EditOp::Enhance,
        ]);
        assert_eq!(kept, vec![EditOp::Rotate { turns: 1 }, EditOp::Tilt { angle: 2.0 }, EditOp::Enhance]);
    }

    #[test]
    fn inverse_turns_complement_to_a_full_circle() {
        assert_eq!(inverse(1), 3);
        assert_eq!(inverse(3), 1);
        assert_eq!(inverse(2), 2);
    }

    #[test]
    fn a_new_rotate_clears_redo_and_undo_moves_between_stacks() {
        let mut h = History::default();
        h.record(GridEdit { ids: vec![1, 2], turns: 1 }, Record::New);
        assert!(h.can_undo() && !h.can_redo());
        let e = h.pop_undo().unwrap();
        h.record(e, Record::Undo);
        assert!(!h.can_undo() && h.can_redo());
        let e = h.pop_redo().unwrap();
        h.record(e, Record::Redo);
        assert!(h.can_undo() && !h.can_redo());
        h.record(GridEdit { ids: vec![3], turns: 3 }, Record::Undo);
        h.record(GridEdit { ids: vec![4], turns: 1 }, Record::New);
        assert!(!h.can_redo());
    }

    #[test]
    fn depth_is_capped_and_gone_photos_are_forgotten() {
        let mut h = History::default();
        for i in 0..30 {
            h.record(GridEdit { ids: vec![i], turns: 1 }, Record::New);
        }
        assert_eq!(h.undo.len(), 20);
        h.forget(&[29, 28]);
        assert_eq!(h.undo.len(), 18);
    }
}
