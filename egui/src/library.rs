//! The library as the UI sees it: sections (folders with files), their file
//! lists, and the events from core that change them.
//!
//! Everything that reads the database runs on a background thread through
//! `qicasa_core::api` and reports back over one channel, which the UI drains
//! once per frame. Scan events from core arrive on the same channel through
//! `EguiEmitter`.

use qicasa_core::pathkey::trim_key;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui;
use qicasa_core::api;
use qicasa_core::db::{AlbumRow, FolderRow, RootRow, SectionRow, TagCount};
use qicasa_core::faces::db::{ManualFacesSummary, PersonRow, UnnamedSummary};
use qicasa_core::scanner::ScanEmitter;
use qicasa_core::types::FileRow;
use qicasa_core::AppState;

use crate::dates::{self, DateGroup, DateOrder, Day, GroupKey};
use crate::order::{self, FlatSort, FolderView};
use crate::search::Spec;

/// How long a `folder_changed` waits for more before its folder is re-listed.
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);

pub enum Msg {
    /// `ids`: the photos the search filter matched, when one is on.
    Sections { epoch: u64, sections: Vec<SectionRow>, folders: Vec<FolderRow>, roots: Vec<RootRow>, ids: Option<Arc<HashSet<i64>>>, took: Duration },
    Files(i64, Vec<FileRow>),
    /// A star write finished: the rows core returned, and the ratings the targets had before.
    Rated { before: Vec<(i64, i64)>, result: Result<Vec<FileRow>, String> },
    Done { epoch: u64, took: Duration },
    Progress { root_id: i64, phase: &'static str, done: usize, total: usize },
    FolderChanged(i64),
    /// Core said people or faces changed (the face pass, a name, a manual face).
    PeopleChanged,
    People(Box<PeopleSnapshot>),
    /// Core said an album was created, renamed, deleted or changed membership.
    AlbumsChanged,
    /// `list_albums`, tagged with the request it answers.
    Albums(u64, Vec<AlbumRow>),
    /// `list_tags`, most used first.
    Tags(u64, Vec<TagCount>),
    /// How many photos the two auto albums hold.
    Auto(u64, AutoCounts),
    /// An export or contact sheet finished another photo: (done, total).
    ExportProgress(usize, usize),
    /// An Immich import downloaded another asset: (done, total).
    ImmichProgress(usize, usize),
}

/// The sizes of Picasa's two built-in albums, the lengths of their searches (`refreshAutoCounts`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoCounts {
    pub starred: usize,
    pub recent: usize,
}

/// How long photos arriving from the loader wait before the Date view is grouped again.
const REGROUP_DELAY: Duration = Duration::from_millis(250);

/// How long a change to a photo waits for more before the auto albums' counts are read again.
const AUTO_DEBOUNCE: Duration = Duration::from_millis(400);

/// What one refresh of the People side reads: the named people and the totals
/// the sidebar rows and the page headers show.
pub struct PeopleSnapshot {
    pub people: Vec<PersonRow>,
    pub unnamed: UnnamedSummary,
    pub suggestions: i64,
    pub manual: ManualFacesSummary,
}

/// Core's event sink for this app: queue the event, wake the UI.
#[derive(Clone)]
pub struct EguiEmitter {
    tx: mpsc::Sender<Msg>,
    ctx: egui::Context,
}

impl ScanEmitter for EguiEmitter {
    fn emit_progress(&self, root_id: i64, phase: &'static str, done: usize, total: usize) {
        let _ = self.tx.send(Msg::Progress { root_id, phase, done, total });
        self.ctx.request_repaint();
    }
    fn emit_folder_changed(&self, folder_id: i64) {
        let _ = self.tx.send(Msg::FolderChanged(folder_id));
        self.ctx.request_repaint();
    }
    fn emit_people_changed(&self) {
        self.send(Msg::PeopleChanged);
    }
    fn emit_albums_changed(&self) {
        self.send(Msg::AlbumsChanged);
    }
    fn emit_export_progress(&self, done: usize, total: usize) {
        self.send(Msg::ExportProgress(done, total));
    }
    fn emit_immich_import_progress(&self, done: usize, total: usize) {
        self.send(Msg::ImmichProgress(done, total));
    }
}

impl EguiEmitter {
    fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_ok() {
            self.ctx.request_repaint();
        }
    }
}

/// What the status bar is told about a scan.
pub enum ScanSummary {
    Single { phase: &'static str, done: usize, total: usize },
    /// Two or more roots at work: (phase, done, total) summed per phase, and overall.
    Multi { roots: usize, phases: Vec<(&'static str, usize, usize)>, done: usize, total: usize },
}

pub struct Section {
    pub row: SectionRow,
    /// `None` until the loader reaches this folder; the layout uses `count` till then.
    pub files: Option<Vec<FileRow>>,
    /// The parent folder's name; `None` for a root.
    pub parent: Option<String>,
}

impl Section {
    pub fn len(&self) -> usize {
        self.files.as_ref().map_or(self.row.count.max(0) as usize, Vec::len)
    }
    pub fn name(&self) -> &str {
        self.row
            .display_name
            .as_deref()
            .unwrap_or_else(|| qicasa_core::pathkey::key_name(&self.row.path))
    }
}

/// Name of the folder holding `path`, or `None` when `path` is one of the
/// roots (its parent is outside the library).
fn parent_name(path: &str, root_paths: &[String]) -> Option<String> {
    let norm = trim_key(path);
    if root_paths.iter().any(|r| trim_key(r) == norm) {
        return None;
    }
    let parent = qicasa_core::pathkey::key_parent(norm)?;
    Some(qicasa_core::pathkey::key_name(parent).to_owned())
}

pub struct Library {
    state: Arc<AppState>,
    emitter: EguiEmitter,
    rx: mpsc::Receiver<Msg>,
    pub sections: Vec<Section>,
    index: HashMap<i64, usize>,
    /// The Date view's groups; empty in the folder views, whose groups are the sections.
    dates: Vec<DateGroup>,
    pub date_order: DateOrder,
    date_index: HashMap<GroupKey, usize>,
    /// When to group again for photos that arrived since the last time.
    regroup_due: Option<Instant>,
    /// Every folder id core listed, hidden or empty ones included. A
    /// `folder_changed` for an id not in here means a folder appeared.
    known: HashSet<i64>,
    pub roots: Vec<RootRow>,
    /// Every folder row, hidden ones included; the sidebar tree filters on `hidden`.
    pub folders: Vec<FolderRow>,
    pub view: FolderView,
    pub flat_sort: FlatSort,
    pub reverse: bool,
    /// View > Hidden Pictures: core's process-wide switch, mirrored so the UI can draw hidden folders too.
    pub show_hidden: bool,
    /// Bumped when the section list or its order changes, not on every file list.
    pub structure_version: usize,
    /// Bumped when the user changes the view or sort, so the grid goes back to the top.
    pub order_epoch: usize,
    /// Bumped when the photos turn round inside their groups, so the grid shows the same group from its start.
    pub flip_epoch: usize,
    pub loaded_files: usize,
    /// Bumped whenever the sections or any file list changes, so the layout rebuilds.
    pub version: usize,
    epoch: u64,
    listing: bool,
    relist_again: bool,
    pub sections_in: Option<Duration>,
    pub load_done_in: Option<Duration>,
    dirty: HashMap<i64, Instant>,
    progress: HashMap<i64, (&'static str, usize, usize)>,
    /// Files whose hash, edit digest or thumbnail state changed in a refresh.
    invalidated: Vec<i64>,
    /// The named people, alphabetical, as `list_named_people` returns them.
    pub people: Vec<PersonRow>,
    /// Bumped when `people` is replaced.
    pub people_version: usize,
    /// Bumped on every `people:changed` from core, before the list is re-read.
    /// Anything showing faces (the viewer's boxes, a People page) re-reads on a change.
    pub people_events: usize,
    /// Totals for the unnamed set, the suggestion queue and the manual faces,
    /// read together with `people` so they never disagree.
    pub unnamed: UnnamedSummary,
    pub suggestion_total: i64,
    pub manual: ManualFacesSummary,
    people_listing: bool,
    people_again: bool,
    /// Every album, as `list_albums` returns them (the sidebar sorts by name).
    pub albums: Vec<AlbumRow>,
    pub albums_loaded: bool,
    /// Bumped when `albums` is replaced.
    pub albums_version: usize,
    /// Bumped on every `albums:changed` from core: an open album page re-reads.
    pub albums_events: usize,
    /// Every tag with its photo count, most used first.
    pub tags: Vec<TagCount>,
    pub tags_loaded: bool,
    pub tags_version: usize,
    pub auto: AutoCounts,
    pub auto_loaded: bool,
    /// Bumped when the auto albums' counts are re-read: an open auto album page re-reads too.
    pub auto_version: usize,
    auto_due: Option<Instant>,
    /// The latest export progress event, until the app takes it.
    export_progress: Option<(usize, usize)>,
    /// The latest Immich import progress event, until the app takes it.
    immich_progress: Option<(usize, usize)>,
    /// Request counters, so an answer that arrives after a newer one is dropped.
    seq: (u64, u64, u64),
    applied: (u64, u64, u64),
    /// The header search's filter. While one is on the folder views show only the photos it
    /// matches, and only the folders holding any of them.
    filter: Option<Spec>,
    /// The photos `filter` matched at the last listing.
    filter_ids: Option<Arc<HashSet<i64>>>,
    /// `epoch`, readable by the loader thread so a listing that has been replaced stops sending.
    live_epoch: Arc<AtomicU64>,
}

impl Library {
    pub fn new(state: Arc<AppState>, ctx: &egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let emitter = EguiEmitter { tx, ctx: ctx.clone() };
        let mut lib = Library {
            state,
            emitter,
            rx,
            sections: Vec::new(),
            index: HashMap::new(),
            dates: Vec::new(),
            date_order: DateOrder::default(),
            date_index: HashMap::new(),
            regroup_due: None,
            known: HashSet::new(),
            roots: Vec::new(),
            folders: Vec::new(),
            view: FolderView::Tree,
            flat_sort: FlatSort::Date,
            reverse: false,
            show_hidden: api_show_hidden(),
            structure_version: 0,
            order_epoch: 0,
            flip_epoch: 0,
            loaded_files: 0,
            version: 0,
            epoch: 0,
            listing: false,
            relist_again: false,
            sections_in: None,
            load_done_in: None,
            dirty: HashMap::new(),
            progress: HashMap::new(),
            invalidated: Vec::new(),
            people: Vec::new(),
            people_version: 0,
            people_events: 0,
            unnamed: UnnamedSummary { face_total: 0, multi_total: 0, single_total: 0 },
            suggestion_total: 0,
            manual: ManualFacesSummary { total: 0, files: 0 },
            people_listing: false,
            people_again: false,
            albums: Vec::new(),
            albums_loaded: false,
            albums_version: 0,
            albums_events: 0,
            tags: Vec::new(),
            tags_loaded: false,
            tags_version: 0,
            auto: AutoCounts::default(),
            auto_loaded: false,
            auto_version: 0,
            auto_due: None,
            export_progress: None,
            immich_progress: None,
            seq: (0, 0, 0),
            applied: (0, 0, 0),
            filter: None,
            filter_ids: None,
            live_epoch: Arc::new(AtomicU64::new(0)),
        };
        lib.start_listing(false);
        lib.refresh_people();
        lib.refresh_albums();
        lib.refresh_tags();
        lib
    }

    pub fn state(&self) -> Arc<AppState> {
        Arc::clone(&self.state)
    }

    pub fn emitter(&self) -> EguiEmitter {
        self.emitter.clone()
    }

    /// True once the first listing has finished and none is running.
    pub fn listed(&self) -> bool {
        self.load_done_in.is_some() && !self.listing
    }

    /// The scan as the status bar shows it: one root's own
    /// phase, or per-phase sums when several roots are working.
    pub fn scan_summary(&self) -> Option<ScanSummary> {
        let mut entries = self.progress.values();
        let first = entries.next()?;
        if self.progress.len() == 1 {
            return Some(ScanSummary::Single { phase: first.0, done: first.1, total: first.2 });
        }
        let mut phases: Vec<(&'static str, usize, usize)> = Vec::new();
        let (mut done, mut total) = (0, 0);
        for (phase, d, t) in self.progress.values() {
            done += d;
            total += t;
            match phases.iter_mut().find(|p| p.0 == *phase) {
                Some(p) => {
                    p.1 += d;
                    p.2 += t;
                }
                None => phases.push((phase, *d, *t)),
            }
        }
        Some(ScanSummary::Multi { roots: self.progress.len(), phases, done, total })
    }

    pub fn section_index(&self, folder_id: i64) -> Option<usize> {
        self.index.get(&folder_id).copied()
    }

    /// Roots in the sidebar's order: by `compare_segments` on the path.
    pub fn roots_in_order(&self) -> Vec<&RootRow> {
        let mut roots: Vec<&RootRow> = self.roots.iter().collect();
        roots.sort_by(|a, b| order::compare_segments(&a.path, &b.path));
        roots
    }

    /// Sort `sections` for the current view and sort setting, and rebuild the index.
    fn sort_sections(&mut self) {
        let (ord, reverse) = order::effective(self.view, self.flat_sort, self.reverse);
        let roots: Vec<String> = self.roots_in_order().into_iter().map(|r| r.path.clone()).collect();
        let rows: Vec<&SectionRow> = self.sections.iter().map(|s| &s.row).collect();
        let perm = order::sorted_indices(&rows, ord, reverse, &roots);
        let mut slots: Vec<Option<Section>> = std::mem::take(&mut self.sections).into_iter().map(Some).collect();
        self.sections = perm.into_iter().filter_map(|i| slots[i].take()).collect();
        self.index = self.sections.iter().enumerate().map(|(i, s)| (s.row.folder_id, i)).collect();
        self.regroup();
    }

    /// Build the Date view's groups again, or drop them in the folder views.
    fn regroup(&mut self) {
        self.regroup_due = None;
        self.dates = if self.view == FolderView::Date { dates::group(&self.sections, self.date_order) } else { Vec::new() };
        self.index_dates();
        self.structure_version += 1;
        self.version += 1;
    }

    fn index_dates(&mut self) {
        self.date_index = self.dates.iter().enumerate().map(|(i, g)| (g.key, i)).collect();
    }

    // ── Groups: what the grid shows under one header each ───────────────────
    // The folder views have a group per section, the Date view the ones in `dates`.

    pub fn by_date(&self) -> bool {
        self.view == FolderView::Date
    }

    /// The Date view's groups, for the sidebar.
    pub fn date_groups(&self) -> &[DateGroup] {
        &self.dates
    }

    pub fn group_count(&self) -> usize {
        if self.by_date() { self.dates.len() } else { self.sections.len() }
    }

    pub fn group_key(&self, group: usize) -> Option<GroupKey> {
        if self.by_date() {
            self.dates.get(group).map(|g| g.key)
        } else {
            self.sections.get(group).map(|s| GroupKey::Folder(s.row.folder_id))
        }
    }

    pub fn group_index(&self, key: GroupKey) -> Option<usize> {
        match key {
            GroupKey::Folder(id) if !self.by_date() => self.section_index(id),
            _ => self.date_index.get(&key).copied(),
        }
    }

    /// The days to head inside the group, when the view shows them.
    pub fn group_days(&self, group: usize) -> &[Day] {
        let shown = self.by_date() && self.date_order.by_day;
        self.dates.get(group).filter(|_| shown).map_or(&[], |g| &g.days)
    }

    /// How many photos the group has; for a folder still loading, how many it will have.
    pub fn group_len(&self, group: usize) -> usize {
        if self.by_date() { self.dates.get(group).map_or(0, |g| g.photos.len()) } else { self.sections.get(group).map_or(0, Section::len) }
    }

    /// How many of the group's `group_len` are videos. A folder's count comes from the
    /// database, since its rows may not be loaded yet; a month's rows always are.
    pub fn group_videos(&self, group: usize) -> usize {
        if self.by_date() {
            self.group_photos(group).filter(|f| f.kind == qicasa_core::types::FileKind::Video).count()
        } else {
            self.sections.get(group).map_or(0, |s| s.row.videos.max(0) as usize)
        }
    }

    /// How many photos of the group are loaded.
    pub fn group_loaded(&self, group: usize) -> usize {
        if self.by_date() { self.group_len(group) } else { self.sections.get(group).and_then(|s| s.files.as_ref()).map_or(0, Vec::len) }
    }

    /// The section a group's photo is in, and its index there.
    fn group_place(&self, group: usize, at: usize) -> Option<(usize, usize)> {
        if self.by_date() {
            self.dates.get(group)?.photos.get(at).map(|&(s, f)| (s as usize, f as usize))
        } else {
            Some((group, at))
        }
    }

    pub fn group_photo(&self, group: usize, at: usize) -> Option<&FileRow> {
        let (s, f) = self.group_place(group, at)?;
        self.sections.get(s)?.files.as_ref()?.get(f)
    }

    /// The folder holding a group's photo.
    pub fn group_folder(&self, group: usize, at: usize) -> Option<i64> {
        self.group_place(group, at).and_then(|(s, _)| self.sections.get(s)).map(|s| s.row.folder_id)
    }

    /// The group's loaded photos, in display order.
    pub fn group_photos(&self, group: usize) -> impl Iterator<Item = &FileRow> {
        (0..self.group_loaded(group)).filter_map(move |at| self.group_photo(group, at))
    }

    /// (group, index in the group) of the loaded photo with `id`.
    pub fn locate(&self, id: i64) -> Option<(usize, usize)> {
        (0..self.group_count()).find_map(|g| self.group_photos(g).position(|f| f.id == id).map(|at| (g, at)))
    }

    /// Change the view or the flat sort. The grid follows the sidebar's order.
    pub fn set_order(&mut self, view: FolderView, flat_sort: FlatSort, reverse: bool) {
        let before = (self.by_date(), order::effective(self.view, self.flat_sort, self.reverse));
        (self.view, self.flat_sort, self.reverse) = (view, flat_sort, reverse);
        if (self.by_date(), order::effective(view, flat_sort, reverse)) != before {
            self.sort_sections();
            self.order_epoch += 1;
        } else {
            // Only the view's own setting moved (the tree ignores the flat sort); the sidebar redraws.
            self.structure_version += 1;
        }
    }

    /// Change how the Date view is laid out.
    pub fn set_date_order(&mut self, to: DateOrder) {
        let from = std::mem::replace(&mut self.date_order, to);
        if to == from || !self.by_date() {
            return;
        }
        if to.oldest_first != from.oldest_first {
            self.order_epoch += 1;
        } else if to.reverse != from.reverse {
            self.flip_epoch += 1;
        }
        self.regroup();
    }

    /// Whether Reverse Sort is on for the view showing. The Date view keeps its own.
    pub fn reversed(&self) -> bool {
        if self.by_date() { self.date_order.reverse } else { self.reverse }
    }

    /// View > Folder View > Reverse Sort, for the view showing.
    pub fn toggle_reverse(&mut self) {
        if self.by_date() {
            self.set_date_order(DateOrder { reverse: !self.date_order.reverse, ..self.date_order });
        } else {
            self.set_order(self.view, self.flat_sort, !self.reverse);
        }
    }

    /// Every loaded file id that can be selected, in display order across groups (unsupported
    /// formats left out): the order a shift-click range runs over.
    pub fn selectable_order(&self) -> Vec<i64> {
        (0..self.group_count()).flat_map(|g| self.group_photos(g)).filter(|r| crate::grid::selectable(r)).map(|r| r.id).collect()
    }

    /// The loaded rows for `ids`, in no particular order.
    pub fn files_by_id(&self, ids: &[i64]) -> Vec<&FileRow> {
        let want: HashSet<i64> = ids.iter().copied().collect();
        self.sections.iter().filter_map(|s| s.files.as_ref()).flat_map(|f| f.iter()).filter(|r| want.contains(&r.id)).collect()
    }

    /// Star or unstar `ids` (rating 5 or 0, the boolean star). The
    /// rows change at once; core writes the sidecar on a background thread and
    /// the folder_changed that follows confirms it. A failure puts the old ratings back.
    pub fn set_star(&mut self, ids: &[i64], rating: u8) {
        let before: Vec<(i64, i64)> = self.files_by_id(ids).into_iter().map(|f| (f.id, f.rating)).collect();
        if before.is_empty() {
            return;
        }
        self.patch_ratings(before.iter().map(|(id, _)| (*id, i64::from(rating))));
        let targets: Vec<i64> = before.iter().map(|(id, _)| *id).collect();
        let state = Arc::clone(&self.state);
        let emitter = self.emitter.clone();
        std::thread::spawn(move || {
            // One photo goes through set_rating, a selection through set_rating_many.
            let result = if let [id] = targets[..] {
                api::metadata::set_rating(&state, &emitter, id, rating).map(|row| vec![row])
            } else {
                api::metadata::set_rating_many(&state, &emitter, targets, rating)
            };
            emitter.send(Msg::Rated { before, result });
        });
    }

    fn patch_ratings(&mut self, changes: impl Iterator<Item = (i64, i64)>) {
        let changes: HashMap<i64, i64> = changes.collect();
        for s in &mut self.sections {
            if let Some(files) = &mut s.files {
                for f in files.iter_mut() {
                    if let Some(&r) = changes.get(&f.id) {
                        f.rating = r;
                    }
                }
            }
        }
    }

    fn finish_rating(&mut self, before: Vec<(i64, i64)>, result: Result<Vec<FileRow>, String>) {
        match result {
            Ok(rows) => {
                self.schedule_auto();
                let done: HashSet<i64> = rows.iter().map(|r| r.id).collect();
                // Photos core skipped keep the star they never got, so put them back.
                self.patch_ratings(before.iter().filter(|(id, _)| !done.contains(id)).copied());
                self.patch_ratings(rows.iter().map(|r| (r.id, r.rating)));
            }
            Err(e) => {
                eprintln!("[egui] set_rating failed: {e}");
                self.patch_ratings(before.into_iter());
            }
        }
    }

    /// Change one loaded row in place. A new hash, edit digest or thumbnail
    /// state sends the file's grid thumbnail back to the decoder.
    pub fn patch_file(&mut self, id: i64, change: impl FnOnce(&mut FileRow)) {
        let Some(row) = self.sections.iter_mut().filter_map(|s| s.files.as_mut()).flat_map(|f| f.iter_mut()).find(|r| r.id == id) else { return };
        let before = (row.hash.clone(), row.edit_digest.clone(), row.thumb_state);
        let taken = row.taken_at;
        change(row);
        let moved = row.taken_at != taken;
        if before != (row.hash.clone(), row.edit_digest.clone(), row.thumb_state) {
            self.invalidated.push(id);
        }
        if moved && self.by_date() {
            // Its position still holds, only the month is wrong; the next poll groups a whole batch once.
            self.regroup_due = Some(Instant::now());
        }
        self.version += 1;
        self.schedule_auto();
    }

    /// Drop a file that core has moved to the trash, without waiting for the
    /// `folder_changed` that follows.
    pub fn remove_file(&mut self, id: i64) {
        for (si, s) in self.sections.iter_mut().enumerate() {
            let Some(files) = s.files.as_mut() else { continue };
            if let Some(at) = files.iter().position(|r| r.id == id) {
                files.remove(at);
                self.loaded_files -= 1;
                if self.view == FolderView::Date {
                    if dates::remove(&mut self.dates, si, at) {
                        self.index_dates();
                    }
                    self.structure_version += 1;
                }
                self.version += 1;
                return;
            }
        }
    }

    /// The newest (done, total) an export or contact sheet reported since the last call.
    pub fn take_export_progress(&mut self) -> Option<(usize, usize)> {
        self.export_progress.take()
    }

    /// The newest (done, total) an Immich import reported since the last call.
    pub fn take_immich_progress(&mut self) -> Option<(usize, usize)> {
        self.immich_progress.take()
    }

    pub fn take_invalidated(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.invalidated)
    }

    /// Re-list the sections (and the files of folders that are new), keeping the loaded
    /// file lists of the rest. For a change core makes without telling us which folder:
    /// a root removed, a folder ignored, a folder or photo date moved.
    pub fn relist(&mut self) {
        if self.listing {
            self.relist_again = true;
        } else {
            self.start_listing(false);
        }
    }

    /// The header search changed: list everything again through the new filter (or none).
    pub fn set_filter(&mut self, filter: Option<Spec>) {
        if filter == self.filter {
            return;
        }
        self.filter = filter;
        self.start_listing(true);
    }

    pub fn filtered(&self) -> bool {
        self.filter.is_some()
    }

    /// View > Hidden Pictures: flip core's switch, then read everything again, since
    /// every listing differs. Old lists stay on screen until the new ones arrive.
    pub fn set_show_hidden(&mut self, show: bool) {
        if show == self.show_hidden {
            return;
        }
        self.show_hidden = show;
        if let Err(e) = api::library::set_show_hidden(show) {
            eprintln!("[egui] set_show_hidden failed: {e}");
        }
        self.start_listing(true);
    }

    /// List sections, then the files of every section not already loaded (all of
    /// them when `all`). Used at startup, when a folder appears, and when the
    /// hidden switch flips.
    fn start_listing(&mut self, all: bool) {
        self.epoch += 1;
        self.listing = true;
        let epoch = self.epoch;
        self.live_epoch.store(epoch, Ordering::Relaxed);
        let live = Arc::clone(&self.live_epoch);
        let filter = self.filter.clone();
        let show_hidden = self.show_hidden;
        let have: HashSet<i64> = if all { HashSet::new() } else { self.sections.iter().filter(|s| s.files.is_some()).map(|s| s.row.folder_id).collect() };
        let state = Arc::clone(&self.state);
        let tx = self.emitter.tx.clone();
        let ctx = self.emitter.ctx.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            // Core's order is a byte order by path; the UI sorts when it applies this.
            let sections: Vec<SectionRow> = api::library::list_library_sections(&state).unwrap_or_default().into_iter().filter(|s| show_hidden || !s.hidden).collect();
            let folders = api::library::list_folders(&state).unwrap_or_default();
            let roots = api::library::list_roots(&state).unwrap_or_default();
            if let Some(filter) = filter {
                // Filtered: read every folder first, then send only the folders with a match,
                // so a folder with none never appears.
                let mut search = filter.filter();
                search.limit = Some(i64::MAX);
                let matched: HashSet<i64> = api::library::search_files(&state, search)
                    .unwrap_or_else(|e| {
                        eprintln!("[egui] search_files failed: {e}");
                        Vec::new()
                    })
                    .into_iter()
                    .map(|f| f.id)
                    .collect();
                let mut kept = Vec::new();
                let mut lists = Vec::new();
                for row in sections {
                    if live.load(Ordering::Relaxed) != epoch {
                        return;
                    }
                    let files: Vec<FileRow> = if matched.is_empty() { Vec::new() } else { api::library::list_files_ordered(&state, row.folder_id).unwrap_or_default().into_iter().filter(|f| matched.contains(&f.id)).collect() };
                    if !files.is_empty() {
                        lists.push((row.folder_id, files));
                        kept.push(row);
                    }
                }
                // The folder tree keeps the folders with a match and the folders above them.
                let folders: Vec<FolderRow> = folders.into_iter().filter(|f| kept.iter().any(|k| qicasa_core::pathkey::strip_root(&k.path, &f.path).is_some())).collect();
                if tx.send(Msg::Sections { epoch, sections: kept, folders, roots, ids: Some(Arc::new(matched)), took: started.elapsed() }).is_err() {
                    return;
                }
                for (folder_id, files) in lists {
                    if tx.send(Msg::Files(folder_id, files)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Msg::Done { epoch, took: started.elapsed() });
                ctx.request_repaint();
                return;
            }
            let ids: Vec<i64> = sections.iter().map(|s| s.folder_id).filter(|id| !have.contains(id)).collect();
            if tx.send(Msg::Sections { epoch, sections, folders, roots, ids: None, took: started.elapsed() }).is_err() {
                return;
            }
            ctx.request_repaint();
            for (n, folder_id) in ids.into_iter().enumerate() {
                if live.load(Ordering::Relaxed) != epoch {
                    return;
                }
                let files = api::library::list_files_ordered(&state, folder_id).unwrap_or_default();
                if tx.send(Msg::Files(folder_id, files)).is_err() {
                    return;
                }
                if n % 50 == 0 {
                    ctx.request_repaint();
                }
            }
            let _ = tx.send(Msg::Done { epoch, took: started.elapsed() });
            ctx.request_repaint();
        });
    }

    /// Re-read the named people on a background thread; one read at a time, and
    /// an event that arrives meanwhile asks for one more.
    fn refresh_people(&mut self) {
        if self.people_listing {
            self.people_again = true;
            return;
        }
        self.people_listing = true;
        let state = Arc::clone(&self.state);
        let emitter = self.emitter.clone();
        std::thread::spawn(move || {
            let people = api::faces::list_named_people(&state).unwrap_or_else(|e| {
                eprintln!("[egui] list_named_people failed: {e}");
                Vec::new()
            });
            let unnamed = api::faces::unnamed_summary(&state).unwrap_or_else(|e| {
                eprintln!("[egui] unnamed_summary failed: {e}");
                UnnamedSummary { face_total: 0, multi_total: 0, single_total: 0 }
            });
            let suggestions = api::faces::suggestion_summary(&state).map(|s| s.total).unwrap_or_else(|e| {
                eprintln!("[egui] suggestion_summary failed: {e}");
                0
            });
            let manual = api::faces::manual_faces_summary(&state).unwrap_or_else(|e| {
                eprintln!("[egui] manual_faces_summary failed: {e}");
                ManualFacesSummary { total: 0, files: 0 }
            });
            emitter.send(Msg::People(Box::new(PeopleSnapshot { people, unnamed, suggestions, manual })));
        });
    }

    /// Re-read the album list on a background thread.
    pub fn refresh_albums(&mut self) {
        self.seq.0 += 1;
        let (seq, state, emitter) = (self.seq.0, Arc::clone(&self.state), self.emitter.clone());
        std::thread::spawn(move || {
            let rows = api::albums::list_albums(&state).unwrap_or_else(|e| {
                eprintln!("[egui] list_albums failed: {e}");
                Vec::new()
            });
            emitter.send(Msg::Albums(seq, rows));
        });
    }

    /// Re-read the tag list (`refreshTags`).
    pub fn refresh_tags(&mut self) {
        self.seq.1 += 1;
        let (seq, state, emitter) = (self.seq.1, Arc::clone(&self.state), self.emitter.clone());
        std::thread::spawn(move || {
            let rows = api::library::list_tags(&state).unwrap_or_else(|e| {
                eprintln!("[egui] list_tags failed: {e}");
                Vec::new()
            });
            emitter.send(Msg::Tags(seq, rows));
        });
    }

    /// Read the auto albums' counts once changes have settled (`scheduleAutoCounts`): a rating
    /// batch or a burst of edits asks many times.
    pub fn schedule_auto(&mut self) {
        self.auto_due = Some(Instant::now() + AUTO_DEBOUNCE);
    }

    fn refresh_auto(&mut self) {
        self.seq.2 += 1;
        let (seq, state, emitter) = (self.seq.2, Arc::clone(&self.state), self.emitter.clone());
        std::thread::spawn(move || {
            let count = |auto: crate::albums::Auto| {
                api::library::search_files(&state, auto.filter()).map(|r| r.len()).unwrap_or_else(|e| {
                    eprintln!("[egui] auto album search failed: {e}");
                    0
                })
            };
            let counts = AutoCounts { starred: count(crate::albums::Auto::Starred), recent: count(crate::albums::Auto::Recent) };
            emitter.send(Msg::Auto(seq, counts));
        });
    }

    fn refresh_folder(&self, folder_id: i64) {
        let ids = self.filter_ids.clone();
        let state = Arc::clone(&self.state);
        let tx = self.emitter.tx.clone();
        let ctx = self.emitter.ctx.clone();
        std::thread::spawn(move || {
            if let Ok(mut files) = api::library::list_files_ordered(&state, folder_id) {
                if let Some(ids) = &ids {
                    files.retain(|f| ids.contains(&f.id));
                }
                if tx.send(Msg::Files(folder_id, files)).is_ok() {
                    ctx.request_repaint();
                }
            }
        });
    }

    /// True when the Date view's positions into the folder no longer hold, so the groups must be
    /// built again before anything reads them.
    fn set_files(&mut self, folder_id: i64, files: Vec<FileRow>) -> bool {
        let Some(&idx) = self.index.get(&folder_id) else { return false };
        let mut stale = false;
        let s = &mut self.sections[idx];
        if let Some(old) = &s.files {
            stale = old.len() != files.len() || old.iter().zip(&files).any(|(a, b)| (a.id, a.taken_at, &a.name) != (b.id, b.taken_at, &b.name));
            // Files that need another decode: a new hash, edit digest or thumbnail state.
            let before: HashMap<i64, (&Option<String>, &Option<String>, _)> = old.iter().map(|f| (f.id, (&f.hash, &f.edit_digest, f.thumb_state))).collect();
            for f in &files {
                if let Some((hash, digest, state)) = before.get(&f.id) {
                    if *hash != &f.hash || *digest != &f.edit_digest || *state != f.thumb_state {
                        self.invalidated.push(f.id);
                    }
                }
            }
            self.loaded_files -= old.len();
        } else if self.view == FolderView::Date {
            // Nothing points into this folder yet, so its photos can wait for more to arrive.
            self.regroup_due.get_or_insert_with(|| Instant::now() + REGROUP_DELAY);
        }
        self.loaded_files += files.len();
        s.files = Some(files);
        self.version += 1;
        stale
    }

    /// Apply everything queued since the last frame, and start the refreshes
    /// whose debounce has run out.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let mut stale = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Sections { epoch, sections, folders, roots, ids, took } => {
                    if epoch != self.epoch {
                        continue;
                    }
                    // Lists read through a different filter (or none) are not this listing's.
                    let reuse = ids.is_none() && self.filter_ids.is_none();
                    self.filter_ids = ids;
                    let mut known: HashSet<i64> = folders.iter().map(|f| f.id).collect();
                    known.extend(sections.iter().map(|s| s.folder_id));
                    let root_paths: Vec<String> = roots.iter().map(|r| r.path.clone()).collect();
                    let mut old: HashMap<i64, Vec<FileRow>> = self.sections.drain(..).filter(|_| reuse).filter_map(|s| s.files.map(|f| (s.row.folder_id, f))).collect();
                    self.sections = sections
                        .into_iter()
                        .map(|row| {
                            let files = old.remove(&row.folder_id);
                            let parent = parent_name(&row.path, &root_paths);
                            Section { row, files, parent }
                        })
                        .collect();
                    self.loaded_files = self.sections.iter().filter_map(|s| s.files.as_ref()).map(Vec::len).sum();
                    self.known = known;
                    self.roots = roots;
                    self.folders = folders;
                    self.sort_sections();
                    if self.sections_in.is_none() {
                        self.sections_in = Some(took);
                        eprintln!("[egui] {} sections in {} ms", self.sections.len(), took.as_millis());
                    }
                    self.version += 1;
                }
                Msg::Files(folder_id, files) => stale |= self.set_files(folder_id, files),
                Msg::Rated { before, result } => self.finish_rating(before, result),
                Msg::Done { epoch, took } => {
                    if epoch != self.epoch {
                        continue;
                    }
                    self.listing = false;
                    // The last photos are in: no reason to wait for more.
                    self.regroup_due = self.regroup_due.map(|_| Instant::now());
                    if self.load_done_in.is_none() {
                        eprintln!("[egui] {} files listed in {} ms", self.loaded_files, took.as_millis());
                        self.load_done_in = Some(took);
                    }
                    if std::mem::take(&mut self.relist_again) {
                        self.start_listing(false);
                    }
                    self.schedule_auto();
                }
                Msg::Progress { root_id, phase, done, total } => {
                    // (0, 0) and done == total both mean this root's phase is over.
                    if total == 0 || done >= total {
                        self.progress.remove(&root_id);
                    } else {
                        self.progress.insert(root_id, (phase, done, total));
                    }
                }
                Msg::FolderChanged(folder_id) => {
                    self.dirty.entry(folder_id).or_insert_with(Instant::now);
                }
                Msg::PeopleChanged => {
                    self.people_events += 1;
                    self.refresh_people();
                }
                Msg::AlbumsChanged => {
                    self.albums_events += 1;
                    self.refresh_albums();
                }
                Msg::Albums(seq, rows) => {
                    if seq >= self.applied.0 {
                        self.applied.0 = seq;
                        self.albums = rows;
                        self.albums_loaded = true;
                        self.albums_version += 1;
                        self.schedule_auto();
                    }
                }
                Msg::Tags(seq, rows) => {
                    if seq >= self.applied.1 {
                        self.applied.1 = seq;
                        self.tags = rows;
                        self.tags_loaded = true;
                        self.tags_version += 1;
                    }
                }
                Msg::Auto(seq, counts) => {
                    if seq >= self.applied.2 {
                        self.applied.2 = seq;
                        self.auto = counts;
                        self.auto_loaded = true;
                        self.auto_version += 1;
                    }
                }
                Msg::ExportProgress(done, total) => self.export_progress = Some((done, total)),
                Msg::ImmichProgress(done, total) => self.immich_progress = Some((done, total)),
                Msg::People(snap) => {
                    let PeopleSnapshot { people, unnamed, suggestions, manual } = *snap;
                    self.people = people;
                    self.unnamed = unnamed;
                    self.suggestion_total = suggestions;
                    self.manual = manual;
                    self.people_version += 1;
                    self.people_listing = false;
                    if std::mem::take(&mut self.people_again) {
                        self.refresh_people();
                    }
                }
            }
        }

        if self.by_date() {
            match self.regroup_due {
                _ if stale => self.regroup(),
                Some(due) if Instant::now() >= due => self.regroup(),
                Some(due) => ctx.request_repaint_after(due.saturating_duration_since(Instant::now())),
                None => {}
            }
        }
        if let Some(due) = self.auto_due {
            if Instant::now() >= due {
                self.auto_due = None;
                self.refresh_auto();
            } else {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
        }
        if self.dirty.is_empty() {
            return;
        }
        let now = Instant::now();
        let ready: Vec<i64> = self.dirty.iter().filter(|(_, t)| now.duration_since(**t) >= REFRESH_DEBOUNCE).map(|(id, _)| *id).collect();
        for id in ready {
            self.dirty.remove(&id);
            match self.index.get(&id) {
                // Only loaded sections are refreshed; the loader reaches the rest.
                Some(&i) if self.sections[i].files.is_some() => self.refresh_folder(id),
                Some(_) => {}
                // A folder we have never seen (a root or folder was added): list again.
                None if !self.known.contains(&id) => {
                    if self.listing {
                        self.relist_again = true;
                    } else {
                        self.start_listing(false);
                    }
                    // Remember it so one new folder is one relist, not one per event.
                    self.known.insert(id);
                }
                None => {}
            }
        }
        if !self.dirty.is_empty() {
            ctx.request_repaint_after(REFRESH_DEBOUNCE);
        }
    }
}

/// The switch's value in core, which starts off unless the app set it first.
fn api_show_hidden() -> bool {
    qicasa_core::db::show_hidden()
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn parent_name_handles_drive_and_share_roots() {
        let roots = vec!["C:/".to_owned(), "//srv/share".to_owned(), "/lib".to_owned()];
        assert_eq!(parent_name("C:/", &roots), None);
        assert_eq!(parent_name("//srv/share/", &roots), None);
        assert_eq!(parent_name("C:/a", &roots).as_deref(), Some("C:"));
        assert_eq!(parent_name("C:/a/b", &roots).as_deref(), Some("a"));
        assert_eq!(parent_name("//srv/share/a", &roots).as_deref(), Some("share"));
        assert_eq!(parent_name("/lib/a/b/", &roots).as_deref(), Some("a"));
        assert_eq!(parent_name("/lib/a", &roots).as_deref(), Some("lib"));
    }
}
