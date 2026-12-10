//! The People page: one
//! named person's faces, the unnamed clusters (Groups and Single faces), the
//! suggestion queue, and the manual faces review list.
//!
//! Every list that can be long is virtual: only the rows on screen are laid out, rows
//! come from core 50 at a time on background threads (`Pager`), and face crops share
//! the grid's decode workers and texture cache (`Textures`, keyed by the negated face
//! id). Writes go through `ops::spawn_core`; the page never waits on core.

mod apply;
mod cards;
mod grid;
mod modes;
pub mod ops;
mod pager;
mod picker;
pub mod sidebar;
pub mod widgets;

use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, FontFamily, FontId, Margin, Pos2, Ui, Vec2};
use qicasa_core::api::faces::{ClusterPreviewRow, SuggestionRow};
use qicasa_core::faces::db::{FaceRow, PersonRow};
use qicasa_core::types::FileRow;
use qicasa_core::AppState;

use crate::library::Library;
use crate::style::*;
use crate::thumbs::{Job, Textures};
use pager::{FaceFetch, Pager};

/// What the People page is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Person(i64),
    Unnamed,
    Suggestions,
    Manual,
}

impl Selection {
    pub fn label(&self) -> String {
        match self {
            Selection::Person(id) => format!("person {id}"),
            Selection::Unnamed => "unnamed".to_owned(),
            Selection::Suggestions => "suggestions".to_owned(),
            Selection::Manual => "manual".to_owned(),
        }
    }
}

/// Faces on a cluster card's preview strip (`CLUSTER_PREVIEW_LIMIT`).
const PREVIEW: i64 = 18;
/// The windowed card list's row height (`CLUSTER_CARD_HEIGHT`) and the manual list's (`MANUAL_ROW_HEIGHT`).
const CARD_ROW: f32 = 190.0;
const MANUAL_ROW: f32 = 84.0;

/// A manual face with the name of its photo, for the review list.
pub struct ManualItem {
    pub face: FaceRow,
    pub file_name: Option<String>,
}

/// A photo ready to open in the viewer, from a face tile.
pub struct OpenReady {
    pub rows: Vec<FileRow>,
    pub index: usize,
    pub face_id: i64,
}

/// Something the user did, collected while drawing and applied once the frame's drawing is done.
pub enum Ev {
    Open { face: FaceRow, siblings: Vec<i64>, cluster: Option<i64> },
    Confirm(Vec<i64>),
    Ignore(Vec<i64>),
    /// "Ignore all" on a card: every face of the cluster, not just the preview.
    IgnoreCluster(i64),
    /// Close the focused cluster after ignoring all of it.
    IgnoreFocused(Vec<i64>),
    Move { face: i64, to: Option<i64> },
    PickMove { face: i64, at: Pos2, exclude: Option<i64> },
    Name { cluster: i64, name: String, close_focus: bool },
    Focus(i64),
    Back,
    Decide { accept: bool, cluster: i64, person: i64 },
    Rename(i64, String),
}

/// Draw state shared by the drawing helpers.
pub struct Cx<'a> {
    pub tex: &'a mut Textures,
    pub frame: u64,
    pub people: &'a [PersonRow],
    pub visible: Vec<Job>,
    pub prefetch: Vec<Job>,
    pub events: Vec<Ev>,
}

impl Cx<'_> {
    /// The decode queue for this frame: the nearest on-screen crops pop first, the
    /// prefetch behind them.
    fn wanted(&mut self) -> Vec<Job> {
        let mut seen = HashSet::new();
        let mut out: Vec<Job> = std::mem::take(&mut self.prefetch);
        out.reverse();
        let mut vis = std::mem::take(&mut self.visible);
        vis.reverse();
        out.extend(vis);
        // A crop asked for twice (an avatar that is also a tile) decodes once.
        out.reverse();
        out.retain(|j| seen.insert(j.id));
        out.reverse();
        out
    }
}

enum Reply {
    Open(Result<OpenReady, String>),
    /// An accept or reject finished: the cluster to stop marking busy, and whether it went through.
    Decided { cluster: i64, ok: bool },
    CloseFocus,
}

struct PersonState {
    faces: FaceFetch,
    only_new: bool,
    show_queue: bool,
    /// The title is being renamed.
    editing: Option<String>,
    /// The person's own suggestion queue, built when first shown.
    queue: Option<(i64, Pager<SuggestionRow>)>,
}

pub struct PeoplePage {
    state: Arc<AppState>,
    ctx: egui::Context,
    pub sel: Selection,
    seen_version: usize,
    person: PersonState,
    /// A cluster opened over the list it came from; its faces.
    focus: Option<i64>,
    focus_faces: FaceFetch,
    /// Groups, Single faces.
    unnamed: [Pager<ClusterPreviewRow>; 2],
    tab: usize,
    queue_all: Pager<SuggestionRow>,
    manual: Pager<ManualItem>,
    /// The "Name this person" text of each card, by cluster id.
    names: HashMap<i64, String>,
    busy: HashSet<i64>,
    /// Cards decided here that the refreshed total does not count yet.
    decided: i64,
    picker: Option<picker::Picker>,
    notice: Option<(String, Instant)>,
    open_ready: Option<OpenReady>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
}

fn cluster_fetch(state: &Arc<AppState>, kind: &'static str) -> pager::Fetch<ClusterPreviewRow> {
    let state = Arc::clone(state);
    Arc::new(move |offset, limit| {
        let rows = qicasa_core::api::faces::unnamed_clusters(&state, kind.to_owned(), offset as i64, limit as i64, PREVIEW)?;
        prioritise(&state, rows.iter().flat_map(|r| r.faces.iter().map(|f| f.id)).collect());
        Ok(rows)
    })
}

fn suggestion_fetch(state: &Arc<AppState>, person: Option<i64>) -> pager::Fetch<SuggestionRow> {
    let state = Arc::clone(state);
    Arc::new(move |offset, limit| {
        let rows = qicasa_core::api::faces::suggestions(&state, offset as i64, limit as i64, PREVIEW, person)?;
        prioritise(&state, rows.iter().flat_map(|r| r.cluster.faces.iter().map(|f| f.id)).collect());
        Ok(rows)
    })
}

/// The photos behind faces on screen go to the front of the face pass.
fn prioritise(state: &Arc<AppState>, ids: Vec<i64>) {
    if ids.is_empty() {
        return;
    }
    let state = Arc::clone(state);
    std::thread::spawn(move || {
        if let Err(e) = qicasa_core::api::faces::faces_prioritise(&state, ids) {
            eprintln!("[egui] faces_prioritise failed: {e}");
        }
    });
}

fn manual_fetch(state: &Arc<AppState>) -> pager::Fetch<ManualItem> {
    let state = Arc::clone(state);
    Arc::new(move |offset, limit| {
        let rows = qicasa_core::api::faces::list_manual_faces(&state, offset as i64, limit as i64)?;
        // File names are best effort: a failure leaves the rows nameless rather than the page unloaded.
        let ids: Vec<i64> = rows.iter().filter_map(|r| r.file_id).collect();
        let names: HashMap<i64, String> = if ids.is_empty() {
            HashMap::new()
        } else {
            qicasa_core::api::library::files_by_id(&state, ids).map(|f| f.into_iter().map(|r| (r.id, r.name)).collect()).unwrap_or_default()
        };
        Ok(rows.into_iter().map(|face| ManualItem { file_name: face.file_id.and_then(|id| names.get(&id).cloned()), face }).collect())
    })
}

impl PeoplePage {
    pub fn new(ctx: &egui::Context, lib: &Library) -> Self {
        let state = lib.state();
        let (tx, rx) = mpsc::channel();
        PeoplePage {
            ctx: ctx.clone(),
            sel: Selection::Unnamed,
            seen_version: lib.people_version,
            person: PersonState { faces: FaceFetch::new(ctx, Arc::clone(&state)), only_new: false, show_queue: false, editing: None, queue: None },
            focus: None,
            focus_faces: FaceFetch::new(ctx, Arc::clone(&state)),
            unnamed: [Pager::new(ctx, cluster_fetch(&state, "multi")), Pager::new(ctx, cluster_fetch(&state, "single"))],
            tab: 0,
            queue_all: Pager::new(ctx, suggestion_fetch(&state, None)),
            manual: Pager::new(ctx, manual_fetch(&state)),
            names: HashMap::new(),
            busy: HashSet::new(),
            decided: 0,
            picker: None,
            notice: None,
            open_ready: None,
            state,
            tx,
            rx,
        }
    }

    /// Switch to `sel`. Everything that belonged to the page before is dropped.
    pub fn select(&mut self, sel: Selection) {
        if sel == self.sel {
            return;
        }
        self.sel = sel;
        self.focus = None;
        self.focus_faces.clear();
        self.picker = None;
        self.decided = 0;
        self.busy.clear();
        self.person.only_new = false;
        self.person.show_queue = false;
        self.person.editing = None;
        self.person.queue = None;
        self.person.faces.clear();
        match sel {
            Selection::Person(id) => self.person.faces.select(id),
            Selection::Suggestions => self.queue_all.reset(),
            Selection::Manual => self.manual.reset(),
            Selection::Unnamed => self.unnamed.iter_mut().for_each(Pager::reset),
        }
    }

    /// A photo opened from a face tile, ready for the viewer.
    pub fn take_open(&mut self) -> Option<OpenReady> {
        self.open_ready.take()
    }

    /// One line for the smoke script's `log`.
    pub fn summary(&self, lib: &Library) -> String {
        let faces = self.person.faces.faces().map(|f| f.len());
        format!(
            "people sel={} tab={} faces={:?} only_new={} queue={} focus={:?} pages={}/{}/{}/{} total=multi {} single {} sugg {} manual {} named={} picker={} notice={:?}",
            self.sel.label(),
            self.tab,
            faces,
            self.person.only_new,
            self.person.show_queue,
            self.focus,
            self.unnamed[0].loaded_pages(),
            self.unnamed[1].loaded_pages(),
            self.queue_all.loaded_pages(),
            self.manual.loaded_pages(),
            lib.unnamed.multi_total,
            lib.unnamed.single_total,
            lib.suggestion_total,
            lib.manual.total,
            lib.people.len(),
            self.picker.is_some(),
            self.notice.as_ref().map(|n| n.0.as_str()),
        )
    }

    /// Take in replies and re-read what is on screen after a people change.
    fn poll(&mut self, lib: &Library, tex: &mut Textures) {
        while let Ok(r) = self.rx.try_recv() {
            match r {
                Reply::Open(Ok(ready)) => self.open_ready = Some(ready),
                Reply::Open(Err(msg)) => self.notice = Some((msg, Instant::now())),
                Reply::Decided { cluster, ok } => {
                    self.busy.remove(&cluster);
                    if ok {
                        // The card goes at once; the refresh that follows puts the counts right.
                        let removed = self.queue_pager().and_then(|p| {
                            let at = p.position(|s| s.cluster.id == cluster)?;
                            p.remove_at(at);
                            Some(())
                        });
                        if removed.is_some() {
                            self.decided += 1;
                        }
                    }
                }
                Reply::CloseFocus => {
                    self.focus = None;
                    self.focus_faces.clear();
                }
            }
        }
        self.person.faces.poll();
        self.focus_faces.poll();
        for p in &mut self.unnamed {
            p.poll();
        }
        self.queue_all.poll();
        self.manual.poll();
        if let Some((_, q)) = &mut self.person.queue {
            q.poll();
        }
        if self.notice.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(8)) {
            self.notice = None;
        }
        if lib.people_version != self.seen_version {
            self.seen_version = lib.people_version;
            self.decided = 0;
            tex.retry_faces();
            self.person.faces.refresh();
            self.focus_faces.refresh();
            self.unnamed.iter_mut().for_each(Pager::refresh);
            self.queue_all.refresh();
            self.manual.refresh();
            if let Some((_, q)) = &mut self.person.queue {
                q.refresh();
            }
        }
    }

    /// The suggestion list the page currently shows, if it shows one.
    fn queue_pager(&mut self) -> Option<&mut Pager<SuggestionRow>> {
        match self.sel {
            Selection::Suggestions => Some(&mut self.queue_all),
            Selection::Person(_) if self.person.show_queue => self.person.queue.as_mut().map(|(_, q)| q),
            _ => None,
        }
    }

    /// Draw the page in `ui`, which is the whole central area.
    pub fn show(&mut self, ui: &mut Ui, lib: &mut Library, tex: &mut Textures, frame: u64) {
        self.poll(lib, tex);
        let totals = Totals {
            multi: lib.unnamed.multi_total,
            single: lib.unnamed.single_total,
            suggestions: lib.suggestion_total,
            manual: lib.manual.total,
            manual_files: lib.manual.files,
        };
        let people = lib.people.clone();
        let mut cx = Cx { tex, frame, people: &people, visible: Vec::new(), prefetch: Vec::new(), events: Vec::new() };
        let notice = self.notice.as_ref().map(|n| n.0.clone());
        egui::Frame::new().fill(BG_MAIN).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            self.draw(ui, &mut cx, &totals, notice.as_deref());
        });
        if let Some(pick) = self.picker.as_mut() {
            match picker::show(ui.ctx(), pick, &people) {
                picker::Outcome::Open => {}
                picker::Outcome::Close => self.picker = None,
                picker::Outcome::Chose(to) => {
                    let face = pick.face;
                    self.picker = None;
                    cx.events.push(Ev::Move { face, to });
                }
            }
        }
        let events = std::mem::take(&mut cx.events);
        let wanted = cx.wanted();
        cx.tex.set_wanted(wanted);
        for ev in events {
            self.apply(ev, lib);
        }
        if self.notice.is_some() {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    }
}

struct Totals {
    multi: i64,
    single: i64,
    suggestions: i64,
    manual: i64,
    manual_files: i64,
}

/// People view header: 16 px above, 12 below, 20 either side, items 12 px apart.
pub fn header(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    egui::Frame::new().inner_margin(Margin { left: 20, right: 20, top: 16, bottom: 12 }).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            add(ui);
        });
    });
}

/// A heading that is a label, not a rename target.
pub fn static_title(ui: &mut Ui, text: &str) {
    ui.label(egui::RichText::new(text).font(title_font()).color(TEXT));
}

pub fn title_font() -> FontId {
    FontId::new(18.0, FontFamily::Name(WORDMARK.into()))
}

/// People view count: 12 px, muted.
pub fn count_label(ui: &mut Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(12.0).color(TEXT_MUTED));
}

/// A line centred in the space left.
pub fn empty_message(ui: &mut Ui, text: &str) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(13.0), TEXT_MUTED);
}
