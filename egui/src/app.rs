//! The application: owns the library, the textures and the grid, and lays out
//! the window each frame.

use qicasa_core::pathkey::trim_key;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Stroke};
use qicasa_core::AppState;

use qicasa_core::api;
use qicasa_core::contact_sheet::SheetOptions;
use qicasa_core::db::RootRow;
use qicasa_core::edits::EditOp;
use qicasa_core::sidecar::FolderMeta;
use qicasa_core::types::FileRow;

use crate::albums::surface::{self, SurfacePage};
use crate::albums::{self, AlbumKey, Source};
use crate::bench::Bench;
use crate::chrome;
use crate::commands::{self, Avail, Command, FolderCtx, MenuCtx, RootItem, ThumbCaption};
use crate::dialogs;
use crate::export::Source as ExportSource;
use crate::grid::{self, Grid};
use crate::library::Library;
use crate::immich::{self, Immich};
use crate::imports;
use crate::manager::{self, FolderManager};
use crate::menu_keys::MenuKeys;
use crate::menu_ui;
use crate::modal::{self, Outcome};
use crate::ops::{self, History, Job, Ops, Record};
use crate::people::PeoplePage;
use crate::photo_dialogs::{self, PhotoDialog};
use crate::picker::{Picker, Purpose};
use crate::places::{self, PaneIn, PinPage, PlacesPane};
use crate::restore;
use crate::search::{self, SearchBar};
use crate::selection::Held;
use crate::settings::SettingsDlg;
use crate::sheet_dialog::{self, SheetDlg};
use crate::sidebar::{Action, Active, Goto, Menus, Sidebar};
use crate::status::{self, Batch};
use crate::smoke::Smoke;
use crate::style::*;
use crate::tags_panel::{self, TagsPanel};
use crate::thumbs::{Requests, Textures};
use crate::tray;
use crate::dates::{month_title, DateOrder, GroupKey};
use crate::uistate::{LastSelection, Store, ThumbSize};
use crate::viewer::Viewer;

const FRAME_WINDOW: usize = 60;

/// How long the grid's top section must stay put before the sidebar follows it.
const SYNC_DELAY: Duration = Duration::from_millis(150);

/// What the main area shows when no photo is open. The grid keeps its scroll and
/// selection while another page is up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    People,
    /// An album, an auto album, a tag, a place or search results.
    Surface,
    /// A remote Immich album.
    Immich,
}

/// A dialog the app owns: the informational ones, and the questions the grid-level
/// actions ask before they run (the viewer asks its own).
enum Dialog {
    About,
    Shortcuts,
    Trash { ids: Vec<i64>, name: Option<String> },
    ClearEdits { ids: Vec<i64>, name: Option<String> },
    /// A background task's outcome, with an OK button.
    Notice { title: &'static str, text: String },
    /// Paste All Effects over photos that already have edits: ask first.
    Paste { ids: Vec<i64>, ops: Vec<EditOp>, edited: usize },
    /// Folder > Remove from qicasa: a root is removed, a subfolder ignored.
    RemoveFolder { root_id: Option<i64>, path: String },
    /// The photo and folder dialogs with fields (Rename, Caption, Adjust Date, Move, Properties).
    Photo(PhotoDialog),
    /// Tools > Folder Manager.
    FolderManager(Box<FolderManager>),
    /// Tools > Settings.
    Settings(Box<SettingsDlg>),
    /// File > Print Contact Sheet: the options, before the folder is asked for.
    Sheet(SheetDlg),
    /// An album's Delete Album: ask first.
    DeleteAlbum { id: String, name: String },
}

/// Something read in the background that opens a dialog when it arrives.
struct Loading {
    rx: std::sync::mpsc::Receiver<Result<FolderMeta, String>>,
    folder_id: i64,
    path: String,
}

/// A request waiting for the folder the picker is asking for.
enum Pending {
    /// The Import buttons of a remote album: the album and the assets to bring in.
    Immich(String, Vec<String>),
    Export(ExportSource),
    Sheet(ExportSource, SheetOptions),
}

/// Where the open viewer came from, so closing it goes back there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Grid,
    People,
    Surface,
}

/// Where the user was when a search began, so clearing the search goes back there.
#[derive(Clone)]
enum Return {
    Library,
    People,
    Surface(Source),
}

pub struct App {
    lib: Library,
    tex: Textures,
    reqs: Requests,
    grid: Grid,
    /// Open while a photo is being viewed; it covers the sidebar and grid and owns the keyboard.
    viewer: Option<Viewer>,
    viewer_origin: Origin,
    page: Page,
    /// The page of the last frame, to notice a change of page.
    prev_page: Page,
    /// The photos held in the selection tray, shared by the grid's and the surface page's selections.
    held: Held,
    people: PeoplePage,
    /// View > Places: the map pane beside whichever page is up.
    places: PlacesPane,
    /// What the pane's pins were last built from: the page, the library's and the page's versions.
    pins_stamp: Option<(String, usize, usize)>,
    pins_built: Instant,
    /// The album, auto album or tag page.
    flat: SurfacePage,
    /// The server's albums for the sidebar, and the remote album page.
    immich: Immich,
    /// The header search box. While it holds a query the surface page shows its matches.
    search: SearchBar,
    /// The page to return to when the search is cleared.
    search_from: Option<Return>,
    /// The saved page still to reopen, and when the wait for it began.
    restore: Option<LastSelection>,
    restore_since: Instant,
    /// View > Tags: the right-hand panel is open.
    tags_open: bool,
    tags_panel: TagsPanel,
    cache_dir: PathBuf,
    /// View settings kept across runs, saved a moment after they change.
    ui_store: Store,
    thumb_size: ThumbSize,
    thumb_caption: ThumbCaption,
    /// Copy All Effects: the photo the log came from and the ops that travel, for this session.
    copied: Option<(i64, Vec<EditOp>)>,
    loading: Option<Loading>,
    /// A folder to show once the library lists it (after a move into a new one).
    pending_goto: Option<(String, Instant)>,
    ops: Ops,
    /// The native folder picker (Add Folder, the Picasa data folder).
    picker: Picker,
    /// The export or contact sheet the open picker is choosing a folder for.
    pending: Option<Pending>,
    /// An export or contact sheet is queued or running: a second request is ignored (`exportRunningRef`).
    export_busy: bool,
    history: History,
    batch: Option<Batch>,
    dialog: Option<Dialog>,
    /// The selected photos' rows, read from the library when it or the selection changes.
    selected_rows: Vec<FileRow>,
    selected_key: (usize, usize, u64, Vec<i64>),
    /// QICASA_EGUI_DEBUG is set: the status bar keeps the timing figures the bench and smoke runs read.
    debug: bool,
    sidebar: Sidebar,
    /// The top section the sidebar last followed, and one waiting out `SYNC_DELAY`.
    synced: Option<GroupKey>,
    pending_sync: Option<(GroupKey, Instant)>,
    seen_order_epoch: usize,
    frame: u64,
    /// Time spent inside `ui` for the last frames (ms), a ring of `FRAME_WINDOW`.
    frame_ms: Vec<f32>,
    bench: Option<Bench>,
    smoke: Option<Smoke>,
    menu_keys: MenuKeys,
    /// Set by `single::listen` when a second launch asks for the window.
    raise: Option<Arc<AtomicBool>>,
    /// A move or resize was handed to the compositor last frame; see `chrome::release_after_handoff`.
    handed_off: bool,
    /// While a slideshow runs: whether the window was already full screen when it
    /// started, so ending the show puts it back as it was.
    before_slideshow: Option<bool>,
    /// The window was full screen at the start of this frame, for the View menu's check mark.
    fullscreen: bool,
}

impl App {
    /// Raise the window whenever `flag` is set (see `single`).
    pub fn raise_on(&mut self, flag: Option<Arc<AtomicBool>>) {
        self.raise = flag;
    }

    pub fn new(ctx: &egui::Context, state: Arc<AppState>, data_dir: PathBuf, cache_dir: PathBuf) -> Self {
        apply_style(ctx);
        let ui_store = Store::load(&data_dir);
        let saved = ui_store.state.clone();
        // Core's switch starts off; the saved choice goes in before the first listing.
        qicasa_core::db::set_show_hidden(saved.show_hidden);
        let mut lib = Library::new(Arc::clone(&state), ctx);
        lib.date_order = saved.date_order;
        lib.set_order(saved.folder_view, saved.flat_sort, saved.flat_sort_reverse);
        crate::viewer::restore_crop_preset(&saved.crop_preset);
        crate::viewer::restore_slideshow(saved.slideshow_interval, saved.slideshow_captions);
        // Starts the rescan, watchers and face pass; their events reach the
        // library through its emitter.
        state.resume(lib.emitter());
        let people = PeoplePage::new(ctx, &lib);
        let ops = Ops::new(ctx, Arc::clone(&state), lib.emitter());
        let places = PlacesPane::new(ctx, &lib, saved.places_pane, saved.places_width);
        let mut sidebar = Sidebar::default();
        sidebar.apply_saved(&saved);
        let held = Held::default();
        let mut grid = Grid::new(Instant::now(), held.clone());
        grid.thumb_px = saved.thumb_size.px();
        App {
            lib,
            held: held.clone(),
            tex: Textures::new(ctx, cache_dir.clone()),
            reqs: Requests::default(),
            grid,
            viewer: None,
            viewer_origin: Origin::Grid,
            page: Page::Library,
            prev_page: Page::Library,
            people,
            places,
            pins_stamp: None,
            pins_built: Instant::now(),
            flat: SurfacePage::new(held.clone()),
            immich: Immich::new(ctx, Arc::clone(&state)),
            search: SearchBar::default(),
            search_from: None,
            restore: saved.last_selection.clone(),
            restore_since: Instant::now(),
            tags_open: saved.tags_panel,
            tags_panel: TagsPanel::default(),
            cache_dir,
            ui_store,
            thumb_size: saved.thumb_size,
            thumb_caption: saved.thumb_caption,
            copied: None,
            loading: None,
            pending_goto: None,
            ops,
            picker: Picker::default(),
            pending: None,
            export_busy: false,
            history: History::default(),
            batch: None,
            dialog: None,
            selected_rows: Vec::new(),
            selected_key: (0, 0, 0, Vec::new()),
            debug: std::env::var_os("QICASA_EGUI_DEBUG").is_some_and(|v| !v.is_empty() && v != "0"),
            sidebar,
            synced: None,
            pending_sync: None,
            seen_order_epoch: 0,
            frame: 0,
            frame_ms: Vec::with_capacity(FRAME_WINDOW),
            bench: Bench::from_env(),
            smoke: Smoke::from_env(),
            menu_keys: MenuKeys::default(),
            raise: None,
            handed_off: false,
            before_slideshow: None,
            fullscreen: false,
        }
    }

    /// Scroll the grid to a clicked folder: its own section, or for a folder with no
    /// photos of its own, the first section below it in the grid's order.
    fn go_to(&mut self, goto: Goto) {
        self.page = Page::Library;
        self.scroll_to(goto);
    }

    fn scroll_to(&mut self, goto: Goto) {
        let own = goto.folder_id.filter(|id| self.lib.section_index(*id).is_some());
        let below = || {
            self.lib.sections.iter().find(|s| qicasa_core::pathkey::strip_root(&s.row.path, &goto.path).is_some()).map(|s| s.row.folder_id)
        };
        if let Some(id) = own.or_else(below) {
            // In the Date view a folder has a place only for its photos with no date.
            self.grid.scroll_to_group(if self.lib.by_date() { GroupKey::Undated(id) } else { GroupKey::Folder(id) });
        }
    }

    /// The folder the folder commands act on without a row or header to go by. The Date view
    /// highlights none, and the one last highlighted elsewhere must not be acted on unseen.
    fn folder_highlight(&self) -> Option<&str> {
        self.sidebar.highlighted().filter(|_| !self.lib.by_date())
    }

    fn date_highlight(&self) -> Option<GroupKey> {
        self.sidebar.highlighted_date().filter(|_| self.lib.by_date())
    }

    fn sync_sidebar(&mut self, key: GroupKey) {
        self.synced = Some(key);
        self.pending_sync = None;
        let GroupKey::Folder(folder_id) = key else {
            self.sidebar.sync_to_date(key);
            return;
        };
        if let Some(path) = self.lib.section_index(folder_id).map(|i| self.lib.sections[i].row.path.clone()) {
            self.sidebar.sync_to(&self.lib, &path);
        }
    }

    /// Keep the sidebar on the section at the top of the grid, once it has stayed there
    /// a moment. A jump the app made itself (a click, an arrow key) does not count.
    fn follow_grid(&mut self, ctx: &egui::Context) {
        if self.page != Page::Library {
            return;
        }
        let Some(top) = self.grid.top_group else { return };
        // The first section, and the top of a new sort order, are followed at once;
        // a jump to a clicked folder is not (the clicked folder stays highlighted).
        let new_order = self.seen_order_epoch != self.lib.order_epoch;
        if self.synced.is_none() || new_order {
            self.seen_order_epoch = self.lib.order_epoch;
            self.sync_sidebar(top);
            return;
        }
        if self.grid.jumped {
            self.synced = Some(top);
            self.pending_sync = None;
            return;
        }
        if self.synced == Some(top) {
            self.pending_sync = None;
            return;
        }
        match self.pending_sync {
            Some((id, since)) if id == top => {
                if since.elapsed() >= SYNC_DELAY {
                    self.sync_sidebar(top);
                } else {
                    ctx.request_repaint_after(SYNC_DELAY);
                }
            }
            _ => {
                self.pending_sync = Some((top, Instant::now()));
                ctx.request_repaint_after(SYNC_DELAY);
            }
        }
    }

    /// One line of state for the smoke script's `log` step.
    fn summary(&self) -> String {
        let name = |key: GroupKey| match key {
            GroupKey::Folder(id) => self.lib.section_index(id).map(|i| self.lib.sections[i].row.path.clone()).unwrap_or_default(),
            other => format!("{other:?}"),
        };
        let sel = self.selection_ids();
        let ratings: Vec<i64> = self.lib.files_by_id(&sel).iter().map(|f| f.rating).collect();
        let viewer = self.viewer.as_ref().map(Viewer::summary).unwrap_or_default();
        let page = match self.page {
            Page::Library => "page=library".to_owned(),
            Page::People => format!("page=people {}", self.people.summary(&self.lib)),
            Page::Surface => format!("page=surface {}", self.flat.summary()),
            Page::Immich => format!("page=immich {}", self.immich.summary()),
        };
        let frame_max = self.frame_ms.iter().copied().fold(0.0, f32::max);
        format!(
            "{} roots={} dialog={} tags_panel={} {} albums={} tags={} auto={:?} immich={} {page} decoded={} frame_max={frame_max:.1}ms {viewer} selected={} held={} tray={} focus={:?} anchor={:?} ratings={:?} top={} offset={:.0} sidebar={:?} order={:?}/{:?}/{}",
            crate::smoke::process_counts(),
            self.lib.roots.len(),
            self.dialog_name(),
            self.tags_open,
            self.places.summary(),
            self.lib.albums.len(),
            self.lib.tags.len(),
            self.lib.auto,
            self.immich.configured(),
            self.tex.decoded_total,
            sel.len(),
            self.held.len(),
            self.tray_visible(),
            self.holder().focus(),
            self.holder().anchor(),
            &ratings[..ratings.len().min(12)],
            self.grid.top_group.map(name).unwrap_or_default(),
            self.grid.offset(),
            (self.folder_highlight(), self.date_highlight()),
            self.lib.view,
            self.lib.flat_sort,
            self.lib.reversed(),
        )
    }

    fn dialog_name(&self) -> &'static str {
        match &self.dialog {
            None => "none",
            Some(Dialog::FolderManager(_)) => "folder-manager",
            Some(Dialog::Settings(_)) => "settings",
            Some(Dialog::Notice { .. }) => "notice",
            Some(_) => "other",
        }
    }

    /// The timing figures of the prototype's status bar, for the bench and smoke runs.
    fn debug_line(&self) -> String {
        // Max over the last FRAME_WINDOW frames of time inside `ui`, not idle time between repaints.
        let dt = self.frame_ms.iter().copied().fold(0.0, f32::max);
        let mut parts = vec![format!("{} folders, {} photos", self.lib.sections.len(), thousands(self.lib.loaded_files))];
        if let Some(t) = self.lib.sections_in {
            parts.push(format!("sections {} ms", t.as_millis()));
        }
        match self.lib.load_done_in {
            Some(t) => parts.push(format!("all files listed in {} ms", t.as_millis())),
            None => parts.push("listing files...".to_owned()),
        }
        if let Some(t) = self.grid.first_screen_full {
            parts.push(format!("first screen in {} ms", t.as_millis()));
        }
        parts.push(format!("layout {} us", self.grid.layout.built_in.as_micros()));
        parts.push(format!("{} textures, {} decoded", self.tex.len(), self.tex.decoded_total));
        parts.push(format!("frame {dt:.1} ms"));
        parts.join("   |   ")
    }

    // ── Menus, keys and commands ────────────────────────────────────────────

    /// The selection the page being shown keeps. The People page, with no photo cells,
    /// uses the grid's, where the held photos are and what is selected on them goes.
    fn holder(&self) -> &crate::selection::Selection {
        match self.page {
            Page::Surface => &self.flat.selection,
            _ => &self.grid.selection,
        }
    }

    fn holder_mut(&mut self) -> &mut crate::selection::Selection {
        match self.page {
            Page::Surface => &mut self.flat.selection,
            _ => &mut self.grid.selection,
        }
    }

    /// Everything selected on this page, held photos first.
    fn selection_ids(&self) -> Vec<i64> {
        self.holder().ids()
    }

    /// The tray is up while anything is selected, and only outside the viewer.
    fn tray_visible(&self) -> bool {
        self.viewer.is_none() && !self.holder().is_empty()
    }

    /// The ids the Picture and File items act on: the viewer's photo, or the selection (held photos included).
    fn target_ids(&self) -> Vec<i64> {
        match &self.viewer {
            Some(v) => vec![v.current().id],
            None => self.selection_ids(),
        }
    }

    /// The rows of `ids`, in that order: the page's own copy where it has one, else the
    /// library's, else the one remembered when the photo was held.
    fn rows_for(&self, ids: &[i64]) -> Vec<FileRow> {
        let mut found: std::collections::HashMap<i64, FileRow> = std::collections::HashMap::new();
        if self.page == Page::Surface {
            found.extend(self.flat.rows_of(ids).into_iter().map(|r| (r.id, r)));
        }
        if found.len() < ids.len() {
            for r in self.lib.files_by_id(ids) {
                found.entry(r.id).or_insert_with(|| r.clone());
            }
        }
        ids.iter().filter_map(|id| found.remove(id).or_else(|| self.held.row(*id))).collect()
    }

    /// Keep `selected_rows` in step with the library and the selection.
    fn refresh_selected_rows(&mut self) {
        let ids = self.selection_ids();
        // The page is part of the key: the same ids resolve through different lists on different pages.
        let key = (self.lib.version, self.flat.version | ((self.page == Page::Surface) as usize) << 40, self.held.generation(), ids);
        if self.selected_key == key {
            return;
        }
        self.selected_rows = if key.3.is_empty() { Vec::new() } else { self.rows_for(&key.3) };
        self.selected_key = key;
        // A held photo's row is kept fresh for the pages that cannot resolve it.
        self.held.remember(&self.selected_rows);
    }

    fn menu_ctx(&self) -> MenuCtx {
        let rows: Vec<&FileRow> = match &self.viewer {
            Some(v) => vec![v.current()],
            None => self.selected_rows.iter().collect(),
        };
        let focus = self.holder().focus();
        let anchor = rows.iter().copied().find(|r| Some(r.id) == focus).or(rows.first().copied());
        with_rows(&self.app_ctx(), &rows, anchor)
    }

    /// The rows the Picture and File items act on, owned: the viewer's photo or the selection.
    fn target_rows(&self) -> Vec<FileRow> {
        match &self.viewer {
            Some(v) => vec![v.current().clone()],
            None => self.selected_rows.clone(),
        }
    }

    /// The row of `id` wherever it is to be had: a target, or the library.
    fn row_of(&self, id: i64) -> Option<FileRow> {
        self.target_rows().into_iter().find(|r| r.id == id).or_else(|| self.lib.files_by_id(&[id]).first().map(|r| (*r).clone()))
    }

    fn env(&self) -> ops::Env {
        self.ops.env()
    }

    /// The photo the Picture menu is about: the viewer's, or the focused one of the selection.
    fn menu_anchor(&self) -> Option<FileRow> {
        let rows = self.target_rows();
        let focus = self.holder().focus();
        rows.iter().find(|r| Some(r.id) == focus).or(rows.first()).cloned()
    }

    /// The id of the folder at `path`: a folder row, or a listed section.
    fn folder_id(&self, path: &str) -> Option<i64> {
        let norm = trim_key(path);
        self.lib.folders.iter().find(|f| trim_key(&f.path) == norm).map(|f| f.id).or_else(|| self.lib.sections.iter().find(|s| trim_key(&s.row.path) == norm).map(|s| s.row.folder_id))
    }

    fn folder_hidden(&self, path: &str) -> bool {
        folder_ctx(&self.lib, path).hidden
    }

    /// The album the album page shows, with its key.
    fn active_album(&self) -> Option<(AlbumKey, String)> {
        match (&self.page, &self.flat.source) {
            (Page::Surface, Some(Source::Album { id, name })) => Some((AlbumKey::of(id), name.clone())),
            _ => None,
        }
    }

    /// Show an album, auto album or tag on the surface page.
    fn open_surface(&mut self, ctx: &egui::Context, source: Source) {
        self.page = Page::Surface;
        // Another album, tag or place of photos starts with only what is held (a search keeps the
        // folder's selection, which the grid still holds).
        if !matches!(source, Source::Search(_)) {
            self.grid.selection.clear();
        }
        self.flat.open(source, &self.lib, ctx);
    }

    /// Show a remote Immich album.
    fn open_immich(&mut self, id: String, name: String) {
        self.page = Page::Immich;
        self.immich.open(id, name, &mut self.tex);
    }

    fn on_search(&self) -> bool {
        self.page == Page::Surface && matches!(self.flat.source, Some(Source::Search(_)))
    }

    /// Where the user is now, for a search to return to.
    fn here(&self) -> Return {
        match (self.page, &self.flat.source) {
            (Page::People, _) => Return::People,
            (Page::Surface, Some(source)) => Return::Surface(source.clone()),
            _ => Return::Library,
        }
    }

    /// The search box asked for something: show the matches, or go back.
    fn apply_search(&mut self, ctx: &egui::Context, change: search::Change) {
        match change {
            search::Change::Run(spec) => {
                if !self.on_search() {
                    self.search_from = Some(self.here());
                }
                self.open_surface(ctx, Source::Search(spec));
            }
            search::Change::Clear => {
                if self.on_search() {
                    self.leave_search(ctx);
                }
            }
        }
    }

    /// The box is empty: return to the page the search began on.
    fn leave_search(&mut self, ctx: &egui::Context) {
        match self.search_from.take() {
            Some(Return::Surface(source)) => self.open_surface(ctx, source),
            Some(Return::People) => self.page = Page::People,
            Some(Return::Library) | None => self.page = Page::Library,
        }
        if matches!(self.flat.source, Some(Source::Search(_))) {
            self.flat.source = None;
        }
    }

    /// The user went to another page by itself: the search ends there, and its box empties.
    fn end_search(&mut self) {
        if self.search.is_active() || self.on_search() {
            self.search.clear();
        }
        self.search_from = None;
        if matches!(self.flat.source, Some(Source::Search(_))) {
            self.flat.source = None;
        }
    }

    /// Reopen the page the last session ended on, once the lists it depends on have loaded.
    fn restore_last(&mut self, ctx: &egui::Context) {
        if self.restore.is_none() {
            return;
        }
        // Anything the user already did decides the page; the saved one is no longer wanted.
        if self.page != Page::Library || self.search.is_active() || self.viewer.is_some() {
            self.restore = None;
            return;
        }
        let lib = &self.lib;
        let mut paths: Vec<String> = lib.roots.iter().map(|r| r.path.clone()).collect();
        paths.extend(lib.sections.iter().map(|s| s.row.path.clone()));
        let facts = restore::Facts {
            folders_listed: lib.listed(),
            folder_paths: paths,
            albums_loaded: lib.albums_loaded,
            albums: lib.albums.iter().map(|a| (a.id.clone(), a.name.clone())).collect(),
            tags_loaded: lib.tags_loaded,
            tags: lib.tags.iter().map(|t| t.tag.clone()).collect(),
            auto_loaded: lib.auto_loaded,
            auto_starred: lib.auto.starred,
            auto_recent: lib.auto.recent,
            people_loaded: lib.people_version > 0,
            people: lib.people.iter().map(|p| p.id).collect(),
            unnamed_faces: lib.unnamed.face_total,
            suggestions: lib.suggestion_total,
            manual_faces: lib.manual.total,
            immich_loaded: self.immich.loaded,
            immich_albums: self.immich.list().iter().map(|a| (a.id.clone(), a.album_name.clone())).collect(),
        };
        let outcome = match restore::resolve(self.restore.as_ref(), &facts) {
            restore::Outcome::Wait if self.restore_since.elapsed() > restore::GIVE_UP => restore::Outcome::Default,
            other => other,
        };
        match outcome {
            restore::Outcome::Wait => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            restore::Outcome::Default => {}
            restore::Outcome::Open(target) => match target {
                restore::Target::Folder(path) => {
                    let folder_id = self.folder_id(&path);
                    // The grid follows the sidebar only after the user moves; hold it still on this folder.
                    self.synced = Some(GroupKey::Folder(folder_id.unwrap_or(-1)));
                    self.sidebar.sync_to(&self.lib, &path);
                    self.go_to(Goto { path, folder_id, same: false });
                }
                restore::Target::Date(month) => {
                    let key = match month {
                        Some((year, month)) => Some(GroupKey::Month(year, month)),
                        None => self.lib.date_groups().iter().map(|g| g.key).find(|k| matches!(k, GroupKey::Undated(_))),
                    };
                    if let Some(key) = key.filter(|k| self.lib.group_index(*k).is_some()) {
                        self.sync_sidebar(key);
                        self.grid.scroll_to_group(key);
                    }
                }
                restore::Target::Album { id, name } => self.open_surface(ctx, Source::Album { id, name }),
                restore::Target::Auto(a) => self.open_surface(ctx, Source::Auto(a)),
                restore::Target::Tag(t) => self.open_surface(ctx, Source::Tag(t)),
                restore::Target::Immich { id, name } => self.open_immich(id, name),
                restore::Target::Person(sel) => {
                    self.page = Page::People;
                    self.people.select(sel);
                }
            },
        }
        self.restore = None;
    }

    /// The page being shown, in the shape that is saved; `None` for pages that are not remembered
    /// (search results, a place) so the last remembered page stays.
    fn last_selection(&self) -> Option<LastSelection> {
        match (self.page, &self.flat.source) {
            (Page::Library, _) if self.lib.by_date() => self.date_highlight().map(|k| LastSelection::Date(if let GroupKey::Month(y, m) = k { Some((y, m)) } else { None })),
            (Page::Library, _) => self.folder_highlight().map(|p| LastSelection::Folder(trim_key(p).to_owned())),
            (Page::People, _) => Some(LastSelection::Person(self.people.sel)),
            (Page::Surface, Some(Source::Album { id, .. })) => Some(LastSelection::Album(id.clone())),
            (Page::Surface, Some(Source::Auto(a))) => Some(LastSelection::Auto(*a)),
            (Page::Surface, Some(Source::Tag(t))) => Some(LastSelection::Tag(t.clone())),
            (Page::Immich, _) => self.immich.page.as_ref().map(|p| LastSelection::Immich(p.id.clone())),
            _ => None,
        }
    }

    /// The menus' view of the app, apart from which photos an action would cover.
    fn app_ctx(&self) -> MenuCtx {
        MenuCtx {
            viewer_open: self.viewer.is_some(),
            fullscreen: self.fullscreen,
            can_undo_rotate: self.history.can_undo(),
            can_redo_rotate: self.history.can_redo(),
            library_page: self.page == Page::Library,
            grid_page: matches!(self.page, Page::Library | Page::Surface),
            selection: self.holder().len(),
            albums: albums::sorted(&self.lib.albums).into_iter().map(|a| (AlbumKey::of(&a.id), a.name.clone())).collect(),
            active_album: self.active_album(),
            tags_open: self.tags_open,
            can_slideshow: match self.page {
                Page::Library => self.lib.loaded_files > 0,
                Page::Surface => self.flat.len() > 0,
                _ => false,
            },
            places_open: self.places.open,
            folder: self.folder_highlight().map(|p| folder_ctx(&self.lib, p)),
            roots: self.lib.roots.len(),
            root_list: self.lib.roots_in_order().into_iter().map(|r| RootItem { id: r.id, name: root_label(&r.path), path: r.path.clone(), online: r.online }).collect(),
            view: Some(self.lib.view),
            flat_sort: Some(self.lib.flat_sort),
            reverse: self.lib.reversed(),
            date_order: self.lib.date_order,
            thumb: Some(self.thumb_size),
            caption: Some(self.thumb_caption),
            show_hidden: self.lib.show_hidden,
            copied: self.copied.is_some(),
            ..MenuCtx::default()
        }
    }

    /// Run a command from a menu, the status bar or a key. `folder` is the row or header a
    /// right-click menu was opened on; without it the folder commands act on the highlighted folder.
    /// `photo` is the photo a right-click menu was opened on.
    fn dispatch(&mut self, ctx: &egui::Context, cmd: Command, folder: Option<String>, photo: Option<i64>) {
        let mut mc = self.menu_ctx();
        if let Some(path) = &folder {
            mc.folder = Some(folder_ctx(&self.lib, path));
        }
        if let Some(row) = photo.and_then(|id| self.row_of(id)) {
            mc.anchor_hidden = row.hidden;
        }
        if !matches!(mc.avail(cmd), Avail::Ok) {
            return;
        }
        let ids = self.target_ids();
        match cmd {
            Command::Exit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Command::Trash => match self.viewer.as_mut() {
                Some(v) => v.ask_delete(),
                None => {
                    let name = (ids.len() == 1).then(|| self.selected_rows.first().map(|r| r.name.clone())).flatten();
                    self.dialog = Some(Dialog::Trash { ids, name });
                }
            },
            Command::UndoRotate => {
                if let Some(e) = self.history.pop_undo() {
                    self.ops.submit(Job::Rotate { label: "Undoing rotate", ids: e.ids, turns: ops::inverse(e.turns), record: Record::Undo });
                }
            }
            Command::RedoRotate => {
                if let Some(e) = self.history.pop_redo() {
                    self.ops.submit(Job::Rotate { label: "Redoing rotate", ids: e.ids, turns: e.turns, record: Record::Redo });
                }
            }
            Command::SelectAll if self.page == Page::Surface => self.flat.select_all(),
            Command::SelectStarred if self.page == Page::Surface => self.flat.select_starred(),
            Command::InvertSelection if self.page == Page::Surface => self.flat.invert_selection(),
            Command::ClearSelection if self.page == Page::Surface => self.flat.selection.clear(),
            Command::OpenViewer if self.page == Page::Surface => self.flat.open_focus(),
            Command::SelectAll => self.grid.select_all(&self.lib),
            Command::SelectStarred => self.grid.select_starred(&self.lib),
            Command::InvertSelection => self.grid.invert_selection(&self.lib),
            Command::ClearSelection => self.grid.selection.clear(),
            Command::OpenViewer => self.grid.open_request = self.grid.selection.focus(),
            Command::ShowPlaces => self.places.toggle(),
            Command::FolderView(v) => self.lib.set_order(v, self.lib.flat_sort, self.lib.reverse),
            Command::FlatSort(s) => self.lib.set_order(self.lib.view, s, self.lib.reverse),
            Command::ReverseSort => self.lib.toggle_reverse(),
            Command::DateByDay(by_day) => self.lib.set_date_order(DateOrder { by_day, ..self.lib.date_order }),
            Command::DateOldestFirst(oldest_first) => self.lib.set_date_order(DateOrder { oldest_first, ..self.lib.date_order }),
            Command::ThumbSize(size) => {
                self.thumb_size = size;
                self.grid.thumb_px = size.px();
            }
            Command::Fullscreen => {
                let on = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!on));
            }
            Command::RescanFolder => {
                let path = folder.or_else(|| self.folder_highlight().map(str::to_owned));
                if let Some(root) = path.and_then(|p| root_of(&self.lib.roots, &p).map(|r| r.id)) {
                    self.ops.rescan(vec![root]);
                }
            }
            Command::RescanAll => self.ops.rescan(self.lib.roots.iter().filter(|r| r.online).map(|r| r.id).collect()),
            Command::ToggleStar => match self.viewer.as_mut() {
                Some(v) => v.star(&mut self.lib),
                None if self.page == Page::Library => self.grid.toggle_star(&mut self.lib),
                None => grid::toggle_star_ids(&mut self.lib, &ids),
            },
            Command::RotateCw | Command::RotateCcw => {
                let turns = if cmd == Command::RotateCw { 1 } else { 3 };
                match self.viewer.as_mut() {
                    // The viewer's own edit log and undo stack, never the grid's.
                    Some(v) => v.rotate_by(turns),
                    None => self.ops.submit(Job::Rotate { label: "Rotating", ids, turns, record: Record::New }),
                }
            }
            Command::ShowOnMap => {
                let row = match &self.viewer {
                    Some(v) => Some(v.current().clone()),
                    None => self.selected_rows.iter().find(|r| Some(r.id) == self.holder().focus()).or(self.selected_rows.first()).cloned(),
                };
                if let Some((lat, lon)) = row.and_then(|r| r.lat.zip(r.lon)) {
                    self.viewer = None;
                    self.places.focus(lat, lon);
                }
            }
            Command::UndoAllEdits => match self.viewer.as_mut() {
                Some(v) => v.ask_clear_edits(),
                None => {
                    let edited: Vec<&FileRow> = self.selected_rows.iter().filter(|r| r.edit_digest.is_some()).collect();
                    let name = (edited.len() == 1).then(|| edited[0].name.clone());
                    let ids = edited.iter().map(|r| r.id).collect();
                    self.dialog = Some(Dialog::ClearEdits { ids, name });
                }
            },
            Command::Recluster => self.ops.recluster(),
            Command::AddFolder => self.picker.start(ctx, Purpose::AddFolder, "Add Folder to qicasa"),
            Command::FolderManager => self.dialog = Some(Dialog::FolderManager(Box::new(FolderManager::new(&self.env())))),
            Command::Settings => self.dialog = Some(Dialog::Settings(Box::new(SettingsDlg::new(self.env())))),
            Command::ImportPicasa(target) | Command::ImportXmpFaces(target) => {
                let kind = if matches!(cmd, Command::ImportPicasa(_)) { imports::Kind::Picasa } else { imports::Kind::XmpFaces };
                let online = |r: &&RootRow| r.online;
                let roots: Vec<(i64, String)> = match target {
                    imports::Target::All => self.lib.roots_in_order().into_iter().filter(online).map(|r| (r.id, r.path.clone())).collect(),
                    imports::Target::Root(id) => self.lib.roots.iter().filter(|r| r.id == id).filter(online).map(|r| (r.id, r.path.clone())).collect(),
                };
                if !roots.is_empty() {
                    self.ops.submit(Job::Import { kind, roots, single: matches!(target, imports::Target::Root(_)) });
                }
            }
            Command::Rename => {
                if let Some(row) = ids.first().and_then(|id| self.row_of(*id)) {
                    self.dialog = Some(Dialog::Photo(PhotoDialog::Rename(photo_dialogs::RenameDlg::new(&row))));
                }
            }
            Command::SetCaption => {
                let rows = self.target_rows();
                self.dialog = Some(Dialog::Photo(PhotoDialog::Caption(photo_dialogs::CaptionDlg::new(&rows.iter().collect::<Vec<_>>()))));
            }
            Command::AdjustDate => {
                let rows = self.target_rows();
                self.dialog = Some(Dialog::Photo(PhotoDialog::Date(photo_dialogs::DateDlg::new(&rows.iter().collect::<Vec<_>>()))));
            }
            Command::MoveToNewFolder | Command::SplitFolder => {
                let split = cmd == Command::SplitFolder;
                let anchor = photo.or(self.holder().focus()).or(ids.first().copied());
                let home = anchor.and_then(|id| self.lib.sections.iter().find(|s| s.files.as_ref().is_some_and(|f| f.iter().any(|r| r.id == id))));
                if let (Some(anchor), Some(section)) = (anchor, home) {
                    let (parent, folder_name) = split_path(&section.row.path);
                    let (files, default_name) = if split {
                        // This photo and every one after it in its folder.
                        let files = section.files.as_deref().unwrap_or_default();
                        let at = files.iter().position(|f| f.id == anchor).unwrap_or(0);
                        let name = files[at].taken_at.map(day_name).unwrap_or_else(|| format!("{folder_name} 2"));
                        (files[at..].iter().map(|f| f.id).collect(), name)
                    } else {
                        (ids.clone(), String::new())
                    };
                    self.dialog = Some(Dialog::Photo(PhotoDialog::Move(photo_dialogs::MoveDlg::new(files, parent, default_name, split))));
                }
            }
            Command::ShowInFileManager => {
                let id = if self.viewer.is_some() { ids.first().copied() } else { photo.or(self.holder().focus()).or(ids.first().copied()) };
                if let Some(id) = id {
                    let _ = self.env().spawn(move |state, _| match api::library::file_abs_path(state, id) {
                        Ok(path) => crate::reveal::reveal_file(std::path::Path::new(&path)),
                        Err(e) => eprintln!("[egui] file_abs_path failed: {e}"),
                    });
                }
            }
            Command::ShowFolderInFileManager => {
                if let Some(path) = folder.or_else(|| self.folder_highlight().map(str::to_owned)) {
                    std::thread::spawn(move || crate::reveal::open_folder(std::path::Path::new(&path)));
                }
            }
            Command::HidePhoto => {
                let anchor_hidden = photo.and_then(|id| self.row_of(id)).or_else(|| self.menu_anchor()).is_some_and(|r| r.hidden);
                self.ops.submit(Job::Hidden { ids, hidden: !anchor_hidden });
            }
            Command::CopyEffects => {
                if let [id] = ids[..] {
                    self.ops.copy_effects(id);
                }
            }
            Command::PasteEffects => {
                if let Some((source, ops)) = self.copied.clone() {
                    // Pasting onto the photo it came from would change nothing.
                    let targets: Vec<i64> = ids.into_iter().filter(|id| *id != source).collect();
                    let edited = targets.iter().filter(|id| self.row_of(**id).is_some_and(|r| r.edit_digest.is_some())).count();
                    if targets.is_empty() {
                    } else if edited > 0 {
                        self.dialog = Some(Dialog::Paste { ids: targets, ops, edited });
                    } else {
                        self.ops.submit(Job::PasteEffects { ids: targets, ops });
                    }
                }
            }
            Command::HiddenPictures => self.lib.set_show_hidden(!self.lib.show_hidden),
            Command::Caption(c) => self.thumb_caption = c,
            Command::EditDescription => {
                let id = folder.or_else(|| self.folder_highlight().map(str::to_owned)).and_then(|p| self.folder_id(&p));
                if let Some(id) = id.filter(|id| self.lib.section_index(*id).is_some()) {
                    self.page = Page::Library;
                    self.grid.edit_description(&self.lib, id);
                }
            }
            Command::FolderProperties => {
                if let Some(path) = folder.or_else(|| self.folder_highlight().map(str::to_owned)) {
                    if let Some(folder_id) = self.folder_id(&path) {
                        let rx = self.env().spawn(move |state, _| api::library::get_folder_meta(state, folder_id));
                        self.loading = Some(Loading { rx, folder_id, path });
                    }
                }
            }
            Command::HideFolder => {
                let path = folder.or_else(|| self.folder_highlight().map(str::to_owned));
                if let Some((id, hidden)) = path.and_then(|p| self.folder_id(&p).map(|id| (id, self.folder_hidden(&p)))) {
                    self.ops.submit(Job::FolderHidden { folder_id: id, hidden: !hidden });
                }
            }
            Command::RemoveFolder => {
                if let Some(path) = folder.or_else(|| self.folder_highlight().map(str::to_owned)) {
                    let norm = trim_key(&path);
                    let root_id = self.lib.roots.iter().find(|r| trim_key(&r.path) == norm).map(|r| r.id);
                    self.dialog = Some(Dialog::RemoveFolder { root_id, path });
                }
            }
            Command::NewAlbum => self.sidebar.albums.start_creating(),
            Command::AddToAlbum(key) => {
                if let Some(a) = albums::find(&self.lib.albums, key) {
                    albums::add(&self.lib, a.id.clone(), ids);
                }
            }
            Command::AddToNewAlbum => albums::create_and_add(&self.lib, ids),
            Command::RemoveFromAlbum => {
                if let Some(id) = self.flat.source.as_ref().and_then(Source::album_id).map(str::to_owned) {
                    // Membership is by hash; a photo with none yet cannot be matched and is skipped.
                    let hashes: Vec<String> = self.target_rows().into_iter().filter_map(|r| r.hash).collect();
                    albums::remove(&self.lib, id, hashes);
                }
            }
            Command::RenameAlbum(key) => {
                if let Some(a) = albums::find(&self.lib.albums, key) {
                    self.sidebar.albums.start_renaming(a.id.clone(), a.name.clone());
                }
            }
            Command::DeleteAlbum(key) => {
                if let Some(a) = albums::find(&self.lib.albums, key) {
                    self.dialog = Some(Dialog::DeleteAlbum { id: a.id.clone(), name: a.name.clone() });
                }
            }
            Command::Export => self.ask_export_folder(ctx, ExportSource::photos(ids)),
            Command::ContactSheet => {
                if !self.export_busy && !self.picker.busy() {
                    self.dialog = Some(Dialog::Sheet(SheetDlg::new(ExportSource::photos(ids))));
                }
            }
            Command::ContactSheetAlbum(key) => {
                if let (false, Some(a)) = (self.export_busy || self.picker.busy(), albums::find(&self.lib.albums, key)) {
                    let source = ExportSource::album(a.id.clone(), a.photo_count.max(0) as usize);
                    self.dialog = Some(Dialog::Sheet(SheetDlg::new(source)));
                }
            }
            Command::ExportAlbum(key) => {
                if let Some(a) = albums::find(&self.lib.albums, key) {
                    let (id, count) = (a.id.clone(), a.photo_count.max(0) as usize);
                    self.ask_export_folder(ctx, ExportSource::album(id, count));
                }
            }
            Command::Slideshow => self.start_slideshow(ctx),
            Command::ToggleTags => self.tags_open = !self.tags_open,
            Command::Shortcuts => self.dialog = if matches!(self.dialog, Some(Dialog::Shortcuts)) { None } else { Some(Dialog::Shortcuts) },
            Command::About => self.dialog = Some(Dialog::About),
        }
        ctx.request_repaint();
    }

    /// View > Slideshow, Ctrl+4 and the status bar's play button: over the open viewer's photos, else
    /// the folder or album page that is up. It opens paused on the focused photo.
    fn start_slideshow(&mut self, ctx: &egui::Context) {
        if let Some(v) = self.viewer.as_mut() {
            v.start_slideshow();
            return;
        }
        let (rows, start, origin) = match self.page {
            Page::Library => {
                let (rows, start) = self.grid.slideshow_rows(&self.lib);
                (rows, start, Origin::Grid)
            }
            Page::Surface => {
                let rows = self.flat.resolved();
                let start = self.flat.selection.focus().and_then(|f| rows.iter().position(|r| r.id == f)).unwrap_or(0);
                (rows, start, Origin::Surface)
            }
            _ => return,
        };
        if let Some(mut viewer) = Viewer::open_rows(ctx, &self.lib, &self.cache_dir, rows, start) {
            viewer.start_slideshow();
            self.viewer = Some(viewer);
            self.viewer_origin = origin;
        }
    }

    /// Ask for the folder an export goes to; the job starts when the picker answers.
    fn ask_export_folder(&mut self, ctx: &egui::Context, source: ExportSource) {
        if self.export_busy || self.picker.busy() {
            return;
        }
        self.pending = Some(Pending::Export(source));
        self.picker.start(ctx, Purpose::ExportDest, "Export to Folder");
    }

    /// The app's own dialogs. Drawn before anything else each frame so a key meant for one
    /// (Escape, Enter) is taken before the grid or the viewer can see it.
    fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else { return };
        let (keep, run) = match &mut dialog {
            Dialog::About => (dialogs::about(ctx) == Outcome::Open, None),
            Dialog::Shortcuts => (dialogs::shortcuts(ctx) == Outcome::Open, None),
            Dialog::Trash { ids, name } => {
                let (title, text) = match name {
                    Some(n) => ("Delete photo", format!("Move {n} to the system trash?")),
                    None if ids.len() == 1 => ("Delete photo", "Move 1 photo to the system trash?".to_owned()),
                    None => ("Delete photos", format!("Move {} photos to the system trash?", thousands(ids.len()))),
                };
                confirm(ctx, "trash", title, &text, Job::Trash { ids: ids.clone() })
            }
            Dialog::ClearEdits { ids, name } => {
                let what = name.clone().unwrap_or_else(|| format!("{} photos", thousands(ids.len())));
                confirm(ctx, "clear-edits", "Undo all edits", &format!("Remove all edits from {what}?"), Job::ClearEdits { ids: ids.clone() })
            }
            Dialog::Paste { ids, ops, edited } => {
                let what = if *edited == 1 { "1 photo".to_owned() } else { format!("{} photos", thousands(*edited)) };
                confirm(ctx, "paste-effects", "Paste all effects", &format!("Replace the edits on {what}?"), Job::PasteEffects { ids: ids.clone(), ops: ops.clone() })
            }
            Dialog::RemoveFolder { root_id, path } => confirm(ctx, "remove-folder", manager::REMOVE_TITLE, manager::REMOVE_TEXT, Job::RemoveFolder { root_id: *root_id, path: path.clone() }),
            Dialog::FolderManager(d) => {
                let env = self.ops.env();
                let view = manager::View { roots: &self.lib.roots, folders: &self.lib.folders, structure_version: self.lib.structure_version };
                match d.show(ctx, &env, &view) {
                    manager::Event::Open => (true, None),
                    manager::Event::Close => (false, None),
                    manager::Event::AddFolder => {
                        self.picker.start(ctx, Purpose::AddFolder, "Add Folder to qicasa");
                        (true, None)
                    }
                    manager::Event::Applied => {
                        // Roots and folders went, or came back: read the library again.
                        self.lib.relist();
                        (false, None)
                    }
                }
            }
            Dialog::Settings(d) => {
                let out = d.show(ctx);
                if out.browse {
                    self.picker.start(ctx, Purpose::PicasaDataDir, "Picasa data folder");
                }
                if out.places_changed {
                    self.places.config_changed();
                }
                if out.rescan_all {
                    self.ops.rescan(self.lib.roots.iter().filter(|r| r.online).map(|r| r.id).collect());
                }
                if out.close {
                    // The only place the server URL can change: list its albums again.
                    self.immich.refresh();
                }
                (!out.close, None)
            }
            Dialog::Photo(d) => {
                let env = self.ops.env();
                match d.show(ctx, &env) {
                    photo_dialogs::Event::Open => (true, None),
                    photo_dialogs::Event::Close => (false, None),
                    photo_dialogs::Event::Job(job) => (false, Some(job)),
                    photo_dialogs::Event::Renamed(row) => {
                        self.apply_row(*row);
                        (false, None)
                    }
                    photo_dialogs::Event::Moved { dest_dir } => {
                        // The photos left their folders: forget the selection, read the library again,
                        // and show the new folder once it is listed.
                        self.grid.selection.clear();
                        self.lib.relist();
                        self.pending_goto = Some((dest_dir, Instant::now()));
                        (false, None)
                    }
                }
            }
            Dialog::Sheet(d) => match d.show(ctx) {
                sheet_dialog::Answer::Open => (true, None),
                sheet_dialog::Answer::Close => (false, None),
                sheet_dialog::Answer::Run(options) => {
                    // The options are in; the folder comes next, and the sheets are written once it is chosen.
                    self.pending = Some(Pending::Sheet(d.source.clone(), options));
                    self.picker.start(ctx, Purpose::SheetDest, "Contact sheet destination");
                    (false, None)
                }
            },
            Dialog::DeleteAlbum { id, name } => {
                let spec = modal::Spec { title: "Delete album", width: 340.0, buttons: &modal::OK_CANCEL, enter: Some(0) };
                match modal::show(ctx, egui::Id::unique("delete-album"), &spec, |ui| {
                    ui.label(format!("Delete album \"{name}\"? Photos are not deleted."));
                }) {
                    Outcome::Button(0) => {
                        albums::delete(&self.lib, id.clone());
                        (false, None)
                    }
                    Outcome::Open => (true, None),
                    _ => (false, None),
                }
            }
            Dialog::Notice { title, text } => {
                let spec = modal::Spec { title, width: 360.0, buttons: &[modal::Button { label: "OK", primary: true }], enter: Some(0) };
                (modal::show(ctx, egui::Id::unique("notice"), &spec, |ui| {
                    ui.label(text.as_str());
                }) == Outcome::Open, None)
            }
        };
        if let Some(job) = run {
            self.ops.submit(job);
        }
        if keep {
            self.dialog = Some(dialog);
        }
    }

    /// What the background worker has finished, for the grid and the status bar.
    fn poll_ops(&mut self) {
        if let Some((done, total)) = self.lib.take_export_progress() {
            if let Some(b) = self.batch.as_mut().filter(|b| b.label == "Exporting") {
                (b.done, b.total) = (done, total);
            }
        }
        while let Ok(msg) = self.ops.events.try_recv() {
            match msg {
                ops::Msg::Started { label, total } => self.batch = Some(Batch { label, done: 0, total, failed: 0, unit: "photos" }),
                ops::Msg::StartedFolders { label, total } => self.batch = Some(Batch { label, done: 0, total, failed: 0, unit: "folders" }),
                ops::Msg::Step { row, trashed, failed } => {
                    if let Some(b) = self.batch.as_mut() {
                        if failed {
                            b.failed += 1;
                        } else {
                            b.done += 1;
                        }
                    }
                    if let Some(row) = row {
                        self.apply_row(*row);
                    }
                    if let Some(id) = trashed {
                        self.lib.remove_file(id);
                        self.flat.remove_file(id);
                        self.grid.selection.forget(id);
                        self.history.forget(&[id]);
                    }
                }
                ops::Msg::Rotated { entry, record } => self.history.record(entry, record),
                ops::Msg::Finished => self.batch = None,
                ops::Msg::Notice { title, text } => self.dialog = Some(Dialog::Notice { title, text }),
                ops::Msg::Relist => self.lib.relist(),
                ops::Msg::Copied { source, ops } => {
                    // Nothing pasteable is not an error: the clipboard just stays as it was.
                    if !ops.is_empty() {
                        self.copied = Some((source, ops));
                    }
                }
                ops::Msg::TagsChanged => self.lib.refresh_tags(),
                ops::Msg::ExportDone => self.export_busy = false,
                ops::Msg::Pasted(ids) => {
                    if let Some(v) = self.viewer.as_mut() {
                        v.edits_replaced(&ids);
                    }
                }
            }
        }
        self.poll_loading();
        self.follow_pending_goto();
        self.poll_picker();
    }

    /// A folder the picker returned: a new root, or the Picasa data folder in an open Settings.
    fn poll_picker(&mut self) {
        let Some((purpose, path)) = self.picker.poll() else {
            // A cancelled dialog leaves its request with nothing to wait for.
            if !self.picker.busy() {
                self.pending = None;
            }
            return;
        };
        let path = qicasa_core::pathkey::exact_key(&path);
        match purpose {
            Purpose::ExportDest => {
                if let Some(Pending::Export(source)) = self.pending.take() {
                    self.export_busy = true;
                    self.ops.submit(Job::Export { source, dest: path });
                }
            }
            Purpose::SheetDest => {
                if let Some(Pending::Sheet(source, options)) = self.pending.take() {
                    self.export_busy = true;
                    self.ops.submit(Job::ContactSheet { source, dest: path, options });
                }
            }
            Purpose::ImmichDest => {
                if let Some(Pending::Immich(album, ids)) = self.pending.take() {
                    self.immich.start_import(&self.lib, album, ids, path);
                }
            }
            Purpose::AddFolder => self.ops.submit(Job::AddRoot { path }),
            Purpose::PicasaDataDir => {
                if let Some(Dialog::Settings(d)) = self.dialog.as_mut() {
                    d.picked_data_dir(path);
                }
            }
        }
    }

    /// A row core returned for a write: into the library, and into the viewer when it holds the photo.
    fn apply_row(&mut self, row: FileRow) {
        if let Some(v) = self.viewer.as_mut() {
            v.patch_row(&row);
        }
        self.flat.patch_row(&row);
        self.lib.patch_file(row.id, |f| *f = row);
    }

    /// Folder Properties opens once the folder's sidecar has been read.
    fn poll_loading(&mut self) {
        let Some(loading) = &self.loading else { return };
        match loading.rx.try_recv() {
            Ok(Ok(meta)) => {
                if let Some(Loading { folder_id, path, .. }) = self.loading.take() {
                    self.dialog = Some(Dialog::Photo(PhotoDialog::Folder(photo_dialogs::FolderDlg::new(folder_id, path, meta))));
                }
            }
            Ok(Err(e)) => {
                eprintln!("[egui] get_folder_meta failed: {e}");
                self.loading = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.loading = None,
        }
    }

    /// After a move into a new folder: show that folder as soon as the library lists it.
    fn follow_pending_goto(&mut self) {
        let Some((path, since)) = &self.pending_goto else { return };
        let norm = trim_key(path).to_owned();
        if since.elapsed() > Duration::from_secs(10) {
            self.pending_goto = None;
            return;
        }
        let found = self.lib.sections.iter().find(|s| trim_key(&s.row.path) == norm).map(|s| s.row.folder_id);
        if let Some(id) = found {
            self.pending_goto = None;
            self.go_to(Goto { path: norm.clone(), folder_id: Some(id), same: false });
            self.sidebar.sync_to(&self.lib, &norm);
        }
    }

    /// Keep the album page in step with the album list: a rename changes its name, and a deleted
    /// album leaves nothing to show, so the page goes back to the library.
    fn follow_albums(&mut self) {
        let Some(Source::Album { id, name }) = &self.flat.source else { return };
        match self.lib.albums.iter().find(|a| &a.id == id) {
            Some(a) if &a.name != name => {
                let new = a.name.clone();
                self.flat.renamed(&new);
            }
            None if self.lib.albums_loaded && self.page == Page::Surface => {
                self.page = Page::Library;
                self.flat.source = None;
            }
            _ => {}
        }
    }

    /// Which page the Places pane is mapping, for refitting when it changes (`placesSurfaceKey`).
    /// On the library page that is the highlighted folder, which follows the grid's scroll.
    fn pane_key(&self) -> String {
        match (self.page, &self.flat.source) {
            (Page::Library, _) if self.lib.by_date() => format!("date:{:?}", self.date_highlight()),
            (Page::Library, _) => format!("folder:{}", self.folder_highlight().unwrap_or("")),
            (Page::People, _) => format!("people:{:?}", self.people.sel),
            (Page::Surface, Some(source)) => format!("surface:{}", source.summary()),
            (Page::Surface, None) => "surface:".to_owned(),
            (Page::Immich, _) => format!("immich:{}", self.immich.page.as_ref().map_or("", |p| p.id.as_str())),
        }
    }

    /// Give the open pane the located photos of the page, when the page or its photos changed.
    /// A scan changes the library every moment, so a rebuild for that alone waits a little.
    fn sync_places(&mut self) {
        if !self.places.open {
            self.pins_stamp = None;
            return;
        }
        let stamp = (self.pane_key(), self.lib.version, self.flat.version);
        if self.pins_stamp.as_ref() == Some(&stamp) {
            return;
        }
        let same_page = self.pins_stamp.as_ref().is_some_and(|s| s.0 == stamp.0);
        if same_page && self.pins_built.elapsed() < Duration::from_millis(400) {
            self.places_wait();
            return;
        }
        let page = match self.page {
            Page::Library => PinPage::Library(&self.lib.sections),
            Page::Surface => PinPage::Surface(&self.flat),
            Page::People | Page::Immich => PinPage::NoPhotos,
        };
        let (pins, total) = places::pins_for(page);
        self.places.set_pins(&stamp.0, pins, total);
        self.pins_stamp = Some(stamp);
        self.pins_built = Instant::now();
    }

    fn places_wait(&self) {
        self.places.repaint_after(Duration::from_millis(400));
    }

    /// Mirror the settings worth keeping into the store, and let it write them once they settle.
    fn save_ui_state(&mut self, ctx: &egui::Context) {
        let st = &mut self.ui_store.state;
        st.folder_view = self.lib.view;
        st.flat_sort = self.lib.flat_sort;
        st.flat_sort_reverse = self.lib.reverse;
        st.date_order = self.lib.date_order;
        st.thumb_size = self.thumb_size;
        st.thumb_caption = self.thumb_caption;
        st.show_hidden = self.lib.show_hidden;
        st.tags_panel = self.tags_open;
        st.crop_preset = crate::viewer::saved_crop_preset().to_owned();
        (st.slideshow_interval, st.slideshow_captions) = crate::viewer::saved_slideshow();
        if (st.places_width - self.places.width).abs() > 0.5 {
            st.places_width = self.places.width;
        }
        st.places_pane = self.places.open;
        self.sidebar.write_to(st);
        // Until the saved page has been reopened, what is shown is only where the app starts.
        if self.restore.is_none() {
            if let Some(last) = self.last_selection() {
                self.ui_store.state.last_selection = Some(last);
            }
        }
        if let Some(wait) = self.ui_store.tick() {
            ctx.request_repaint_after(wait);
        }
    }
}

/// What the Folder menu and a folder's right-click menu need to know about `path`.
fn folder_ctx(lib: &Library, path: &str) -> FolderCtx {
    let norm = trim_key(path);
    FolderCtx {
        rescannable: root_of(&lib.roots, path).is_some_and(|r| r.online),
        hidden: lib.folders.iter().find(|f| trim_key(&f.path) == norm).map(|f| f.hidden).or_else(|| lib.sections.iter().find(|s| trim_key(&s.row.path) == norm).map(|s| s.row.hidden)).unwrap_or(false),
    }
}

/// A path as (the folder it is in, its own name).
fn split_path(path: &str) -> (String, String) {
    let norm = path.replace('\\', "/");
    let norm = trim_key(&norm);
    match norm.rfind('/') {
        // A drive-root child: its folder is `C:/`, never the drive-relative `C:`.
        Some(cut) if cut == 2 && norm.as_bytes()[1] == b':' => (norm[..=cut].to_owned(), norm[cut + 1..].to_owned()),
        Some(cut) if cut > 0 => (norm[..cut].to_owned(), norm[cut + 1..].to_owned()),
        Some(_) => (norm.to_owned(), norm[1..].to_owned()),
        None => (norm.to_owned(), norm.to_owned()),
    }
}

/// `YYYY-MM-DD` of a photo's date (UTC), the name Split Folder Here starts from.
fn day_name(ms: i64) -> String {
    let d = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

/// A root's name in the import submenus: its last path segment (`perRoot`).
fn root_label(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or(path).to_owned()
}

/// The library root a folder path is inside, for Rescan Folder.
fn root_of<'a>(roots: &'a [RootRow], path: &str) -> Option<&'a RootRow> {
    let norm = trim_key(path);
    roots.iter().find(|r| {
        let root = trim_key(&r.path);
        qicasa_core::pathkey::strip_root(norm, root).is_some()
    })
}

/// `base` with the photos an action would cover: how many, whether they are all starred,
/// located (the first one), and how many carry edits.
fn with_rows(base: &MenuCtx, rows: &[&FileRow], anchor: Option<&FileRow>) -> MenuCtx {
    MenuCtx {
        anchor_hidden: anchor.is_some_and(|r| r.hidden),
        videos: rows.iter().filter(|r| r.kind == qicasa_core::types::FileKind::Video).count(),
        copy_source: rows.len() == 1 && rows[0].edit_digest.is_some(),
        targets: rows.len(),
        all_starred: !rows.is_empty() && rows.iter().all(|r| r.rating > 0),
        located: rows.first().is_some_and(|r| r.lat.is_some() && r.lon.is_some()),
        edited: rows.iter().filter(|r| r.edit_digest.is_some()).count(),
        ..base.clone()
    }
}

/// The rows of `ids` from the library, plus the remembered rows of held photos it lacks.
fn rows_with_held(lib: &Library, held: &Held, ids: &[i64]) -> Vec<FileRow> {
    let mut rows: Vec<FileRow> = lib.files_by_id(ids).into_iter().cloned().collect();
    let found: std::collections::HashSet<i64> = rows.iter().map(|r| r.id).collect();
    rows.extend(ids.iter().filter(|id| !found.contains(id)).filter_map(|id| held.row(*id)));
    rows
}

/// An OK / Cancel question; OK runs `job`. Returns (still open, job to run).
fn confirm(ctx: &egui::Context, id: &'static str, title: &str, text: &str, job: Job) -> (bool, Option<Job>) {
    let spec = modal::Spec { title, width: 340.0, buttons: &modal::OK_CANCEL, enter: Some(0) };
    match modal::show(ctx, egui::Id::unique(id), &spec, |ui| {
        ui.label(text);
    }) {
        Outcome::Button(0) => (false, Some(job)),
        Outcome::Open => (true, None),
        _ => (false, None),
    }
}

/// The menu bar: one button per menu, each opening its entries. Returns the command picked.
/// `keys` supplies the keyboard state: underlined mnemonics and the title the bar's focus is on.
fn menu_bar(ui: &mut egui::Ui, defs: &[commands::MenuDef], keys: &mut MenuKeys) -> Option<Command> {
    let mut picked = None;
    egui::MenuBar::new().ui(ui, |ui| {
        ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
        for (i, def) in defs.iter().enumerate() {
            let slot = ui.painter().add(egui::Shape::Noop);
            let (resp, inner) = egui::containers::menu::MenuButton::new(menu_title(def, keys.marks())).ui(ui, |ui| menu_ui::show(ui, &def.entries));
            if keys.focused() == Some(i) {
                ui.painter().set(slot, egui::Shape::rect_filled(resp.rect, 3.0, BG_HOVER));
            }
            keys.title_drawn(i, &resp);
            if let Some(Some(cmd)) = inner.map(|r| r.inner) {
                picked = Some(cmd);
            }
        }
    });
    picked
}

/// A menu title, with its mnemonic letter underlined when `marks` is set.
fn menu_title(def: &commands::MenuDef, marks: bool) -> egui::text::LayoutJob {
    let font = egui::FontId::proportional(12.0);
    let plain = egui::TextFormat::simple(font.clone(), TEXT_DIM);
    let mut job = egui::text::LayoutJob::default();
    let at = def.title.to_lowercase().find(def.mnemonic()).filter(|_| marks);
    match at {
        Some(at) => {
            let mut underlined = plain.clone();
            underlined.underline = Stroke::new(1.0, TEXT_DIM);
            job.append(&def.title[..at], 0.0, plain.clone());
            job.append(&def.title[at..at + 1], 0.0, underlined);
            job.append(&def.title[at + 1..], 0.0, plain);
        }
        None => job.append(def.title, 0.0, plain),
    }
    job
}

/// 1234567 as "1,234,567".
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.ui_store.flush();
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(mut smoke) = self.smoke.take() {
            let ready = self.lib.listed() && (self.grid.first_screen_full.is_some() || self.page != Page::Library);
            smoke.drive(ctx, raw_input, ready, || self.summary());
            let command = smoke.take_command();
            self.smoke = Some(smoke);
            let nth = |prefix: &str| command.as_deref().and_then(|c| c.strip_prefix(prefix)).and_then(|n| n.parse::<usize>().ok());
            // The nth album by name, which a script cannot name by id.
            let nth_album = |n: usize| albums::sorted(&self.lib.albums).get(n).map(|a| AlbumKey::of(&a.id));
            if let Some(key) = nth("AddToAlbumNth,").and_then(nth_album) {
                self.dispatch(ctx, Command::AddToAlbum(key), None, None);
            } else if let Some(key) = nth("ExportAlbumNth,").and_then(nth_album) {
                self.dispatch(ctx, Command::ExportAlbum(key), None, None);
            } else if let Some(key) = nth("ContactSheetAlbumNth,").and_then(nth_album) {
                self.dispatch(ctx, Command::ContactSheetAlbum(key), None, None);
            } else if let Some(cmd) = command.as_deref().and_then(commands::parse_smoke) {
                self.dispatch(ctx, cmd, None, None);
            }
        }
        chrome::release_after_handoff(&mut self.handed_off, ctx, raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let t0 = Instant::now();
        self.frame += 1;
        let ctx = ui.ctx().clone();
        self.fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));

        self.lib.poll(&ctx);
        let changed = self.lib.take_invalidated();
        self.tex.invalidate(&changed);
        self.reqs.forget(&changed);
        self.tex.drain(&ctx, self.frame);
        self.places.poll(&self.lib, &mut self.tex);
        for row in self.places.take_written() {
            self.apply_row(row);
        }
        self.flat.poll(&self.lib, &ctx);
        self.immich.poll();
        if let Some((done, total)) = self.lib.take_immich_progress() {
            self.immich.set_progress(done, total);
        }
        if let Some((album, ids)) = self.immich.ask.take() {
            // One folder question or import at a time (`immichImportRunningRef`).
            if self.immich.importing.is_none() && !self.picker.busy() {
                self.pending = Some(Pending::Immich(album, ids));
                self.picker.start(&ctx, Purpose::ImmichDest, "Import into folder");
            }
        }
        self.follow_albums();
        self.poll_ops();
        if self.page != self.prev_page {
            // The People page starts with only what is held, as every other
            // non-folder surface does.
            if matches!(self.page, Page::People | Page::Immich) {
                self.grid.selection.clear();
                self.flat.selection.clear();
            }
            self.prev_page = self.page;
        }
        self.refresh_selected_rows();

        if let Some(b) = self.bench.as_mut() {
            // Wait for a layout built from the fully listed library, not a stale one.
            let ready = self.lib.listed() && self.grid.layout.key.2 == self.lib.version;
            if let Some(y) = b.step(ready, self.grid.layout.total(), self.grid.height) {
                self.grid.scroll_to_offset(y);
            }
        }
        self.handed_off |= chrome::resize_edges(&ctx);

        // A photo asked for last frame (double-click, Enter) opens now.
        if let Some(id) = self.grid.open_request.take() {
            self.viewer = Viewer::open(&ctx, &self.lib, &self.cache_dir, id);
            self.viewer_origin = Origin::Grid;
        }
        // A face tile resolved its photo and the photos of the faces around it.
        if let Some(open) = self.people.take_open() {
            self.viewer = Viewer::open_on_face(&ctx, &self.lib, &self.cache_dir, open.rows, open.index, open.face_id);
            self.viewer_origin = Origin::People;
        }
        // A photo asked for on an album, auto album or tag page opens on that page's photos, in its order.
        if let Some(index) = self.flat.open_request.take() {
            self.viewer = Viewer::open_rows(&ctx, &self.lib, &self.cache_dir, self.flat.resolved(), index);
            self.viewer_origin = Origin::Surface;
        }
        // A menu or a dialog has the keyboard: Escape closes it and nothing under it acts.
        // The folder description box in a grid header owns the keys too: Escape ends that edit, not the selection.
        // Menu access keys (F10, Alt, Alt+letter) run first and take the keys they use. A dialog turns them off.
        let mnemonics: Vec<char> = commands::menus(&self.menu_ctx()).iter().map(|m| m.mnemonic()).collect();
        let dialog_open = ctx.memory(|m| m.top_modal_layer().is_some());
        self.menu_keys.update(&ctx, &mnemonics, dialog_open);
        if self.raise.as_ref().is_some_and(|f| f.swap(false, Ordering::SeqCst)) {
            crate::single::raise(&ctx);
            if self.smoke.is_some() {
                eprintln!("[smoke] raise requested");
            }
        }
        let taken = modal::keyboard_taken(&ctx) || self.grid.editing.is_some();
        if !taken && self.viewer.is_none() {
            self.search.take_escape(&ctx);
        }
        self.show_dialog(&ctx);
        if !taken {
            let grid_live = self.viewer.is_none() && matches!(self.page, Page::Library | Page::Surface);
            if let Some(cmd) = commands::take_pressed(&ctx, grid_live) {
                self.dispatch(&ctx, cmd, None, None);
            }
        }
        match self.viewer.as_mut() {
            Some(v) => v.handle_keys(&ctx, &mut self.lib, taken),
            None if self.page == Page::Library && !taken => self.grid.handle_keys(&ctx, &mut self.lib),
            None if self.page == Page::Surface && !taken => self.flat.handle_keys(&ctx),
            None => {}
        }
        self.restore_last(&ctx);
        let defs = commands::menus(&self.menu_ctx());
        let mut picked = None;
        let mut shown = search::Shown::default();
        let search_enabled = self.viewer.is_none();
        // A slideshow takes the whole screen: the window goes full screen and the title
        // bar goes. When the show ends the window returns to how it was.
        let in_slideshow = self.viewer.as_ref().is_some_and(Viewer::in_slideshow);
        match (in_slideshow, self.before_slideshow) {
            (true, None) => {
                let was = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                self.before_slideshow = Some(was);
                if !was {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                }
            }
            (false, Some(was)) => {
                self.before_slideshow = None;
                if !was {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
            }
            _ => {}
        }
        if !in_slideshow {
            egui::Panel::top("titlebar")
                .exact_size(36.0)
                .frame(egui::Frame::new().fill(BG_HEADER).stroke(Stroke::new(1.0, BORDER)).inner_margin(egui::Margin::symmetric(12, 0)))
                .show(ui, |ui| self.handed_off |= chrome::title_bar(ui, |ui| picked = menu_bar(ui, &defs, &mut self.menu_keys), |ui| shown = self.search.show(ui, search_enabled)));
        }
        if let Some(cmd) = picked {
            self.dispatch(&ctx, cmd, None, None);
        }
        // The search box: a change in its controls becomes a query once typing has paused.
        // A search covers the whole library, as Picasa's does, whatever folder is highlighted.
        let (change, wait) = self.search.poll(Instant::now(), shown.text_edited, None);
        if let Some(wait) = wait {
            ctx.request_repaint_after(wait);
        }
        if let Some(change) = change {
            self.apply_search(&ctx, change);
        }
        // The viewer's right-click menu is the grid's, over the viewer's photo.
        let viewer_menu = if self.viewer.is_some() { commands::photo_context(&self.menu_ctx()) } else { Vec::new() };
        if let Some(viewer) = self.viewer.as_mut() {
            // The viewer covers everything under the title bar, or the whole screen in a slideshow.
            viewer.show(ui, &mut self.lib, &viewer_menu);
            let viewer_pick = viewer.take_menu_pick().map(|cmd| (cmd, viewer.current().id));
            // The info panel's "Adjust..." link opens the same dialog as the menu item.
            let viewer_pick = viewer_pick.or_else(|| viewer.take_adjust_request().then(|| (Command::AdjustDate, viewer.current().id)));
            if let Some(id) = viewer.close_request() {
                self.viewer = None;
                // Closing returns to where the photo was opened: the grid selects it, a People
                // page just returns.
                match self.viewer_origin {
                    Origin::Grid => self.grid.reveal(&self.lib, id),
                    Origin::Surface => {
                        self.flat.reveal(id);
                        // A caption or star changed in the viewer can move a photo in or out of the matches.
                        if self.on_search() {
                            self.flat.refresh(&self.lib, &ctx);
                        }
                    }
                    _ => {}
                }
                ctx.request_repaint();
            } else if let Some((_, lat, lon)) = viewer.take_show_on_map() {
                // "Show on map": leave the viewer and open the map pane on the photo.
                self.viewer = None;
                self.places.focus(lat, lon);
                ctx.request_repaint();
            }
            if let Some((cmd, id)) = viewer_pick {
                self.dispatch(&ctx, cmd, None, Some(id));
            }
        } else {
            let debug_line = self.debug.then(|| self.debug_line());
            let selection: Vec<&FileRow> = self.selected_rows.iter().collect();
            let month = match self.date_highlight() {
                Some(key @ GroupKey::Month(year, month)) if self.page == Page::Library => self.lib.group_index(key).map(|g| (month_title(year, month), self.lib.group_len(g))),
                _ => None,
            };
            let folder = if let Some((title, len)) = &month {
                Some((title.as_str(), *len))
            } else if self.page == Page::Library {
                self.folder_highlight().and_then(|p| self.lib.sections.iter().find(|s| s.row.path == p).map(|s| (p, s.len())))
            } else {
                None
            };
            // An album page names the album where a folder page names its path; an auto album or tag gets nothing.
            let album = match (&self.page, &self.flat.source) {
                (Page::Surface, Some(Source::Album { name, .. })) => Some((name.as_str(), self.flat.len())),
                // A remote album names itself too, with the assets it holds.
                (Page::Immich, _) => self.immich.page.as_ref().map(|p| (p.name.as_str(), p.assets().len())),
                _ => None,
            };
            let input = status::Input { selection: &selection, batch: self.batch.as_ref(), immich_import: self.immich.importing, scan: self.lib.scan_summary(), folder: folder.or(album), places_open: self.places.open, tags_open: self.tags_open, can_slideshow: self.app_ctx().can_slideshow, debug_line };
            let mut status_cmds = Vec::new();
            let mut opened: Option<Source> = None;
            egui::Panel::bottom("status")
                .exact_size(status::height(selection.len()))
                .frame(egui::Frame::new().fill(BG_HEADER).stroke(Stroke::new(1.0, BORDER)).inner_margin(egui::Margin::symmetric(12, 0)))
                .show(ui, |ui| status_cmds = status::show(ui, &input));
            for cmd in status_cmds {
                self.dispatch(&ctx, cmd, None, None);
            }
            // The selection tray sits between the panes and the status bar while anything is selected.
            let mut tray_jobs = Vec::new();
            if self.tray_visible() {
                let albums = commands::tray_album_menu(&self.menu_ctx());
                let tray_input = tray::Input { rows: &self.selected_rows, selected: self.holder().len(), held: &self.held, all_held: self.holder().all_held(), albums: &albums };
                let mut events = Vec::new();
                egui::Panel::bottom("tray")
                    .exact_size(tray::HEIGHT)
                    .frame(egui::Frame::new().fill(BG_HEADER))
                    .show(ui, |ui| (events, tray_jobs) = tray::show(ui, &tray_input, &mut self.tex, self.frame));
                for event in events {
                    match event {
                        tray::Event::ToggleHold => {
                            let rows = self.selected_rows.clone();
                            self.holder_mut().toggle_hold(&rows);
                        }
                        tray::Event::Clear => {
                            self.grid.selection.clear_all();
                            self.flat.selection.clear();
                        }
                        tray::Event::Menu(cmd) => self.dispatch(&ctx, cmd, None, None),
                    }
                }
            }
            // Right-click menus build their entries on demand, from this frame's state.
            let base = self.app_ctx();
            let folder_menu = |path: &str, lib: &Library| {
                let mut c = base.clone();
                c.folder = Some(folder_ctx(lib, path));
                commands::folder_context(&c)
            };
            let held = self.held.clone();
            let photo_menu = |ids: &[i64], clicked: i64, lib: &Library| {
                let rows = rows_with_held(lib, &held, ids);
                let refs: Vec<&FileRow> = rows.iter().collect();
                let anchor = rows.iter().find(|r| r.id == clicked);
                commands::photo_context(&with_rows(&base, &refs, anchor))
            };
            // A photo's menu on the album, auto album and tag pages: built from the rows the page holds.
            let surface_menu = |page_rows: &[FileRow], elsewhere: &[i64], clicked: &FileRow| {
                // Held photos from other pages resolve through the library, then the tray's memory.
                let mut rows = page_rows.to_vec();
                rows.extend(elsewhere.iter().filter_map(|id| held.row(*id)));
                let refs: Vec<&FileRow> = rows.iter().collect();
                commands::photo_context(&with_rows(&MenuCtx { library_page: false, ..base.clone() }, &refs, Some(clicked)))
            };
            let album_menu = |key: AlbumKey| commands::album_context(&base, key);
            egui::Panel::left("folders")
                .resizable(true)
                .default_size(260.0)
                .frame(egui::Frame::new().fill(BG_SIDEBAR).inner_margin(egui::Margin::symmetric(8, 4)))
                .show(ui, |ui| {
                    let immich_active = self.immich.page.as_ref().filter(|_| self.page == Page::Immich).map(|p| p.id.clone());
                    let active = Active {
                        people: (self.page == Page::People).then_some(self.people.sel),
                        // A search limited to a folder leaves that folder highlighted; an unlimited one highlights nothing.
                        immich: immich_active.as_deref(),
                        surface: match &self.flat.source {
                            Some(Source::Search(spec)) if spec.folder_prefix.is_some() => None,
                            source if self.page == Page::Surface => source.as_ref(),
                            _ => None,
                        },
                    };
                    match self.sidebar.show(ui, &mut self.lib, &mut self.immich, active, self.places.list(), Menus { folder: &folder_menu, album: &album_menu }) {
                        Some(Action::Surface(source)) => {
                            self.restore = None;
                            self.end_search();
                            opened = Some(source);
                        }
                        Some(Action::Goto(goto)) if self.on_search() => {
                            // A folder clicked while searching leaves the search as it is;
                            // clearing it then lands on that folder.
                            self.restore = None;
                            self.search_from = Some(Return::Library);
                            self.scroll_to(goto);
                        }
                        Some(Action::Goto(goto)) => {
                            self.restore = None;
                            // The highlighted folder is the one the grid was left at: back to
                            // the grid as it was, selection and scroll kept.
                            let back = self.page != Page::Library && goto.same;
                            self.page = Page::Library;
                            if !back {
                                self.go_to(goto);
                            }
                        }
                        // As for a folder: a search stays, and the month left behind is returned to as it was.
                        Some(Action::Date { key, .. }) if self.on_search() => {
                            self.restore = None;
                            self.search_from = Some(Return::Library);
                            self.grid.scroll_to_group(key);
                        }
                        Some(Action::Date { key, same }) => {
                            self.restore = None;
                            let back = self.page != Page::Library && same;
                            self.page = Page::Library;
                            if !back {
                                self.grid.scroll_to_group(key);
                            }
                        }
                        Some(Action::Immich(id, name)) => {
                            self.restore = None;
                            self.end_search();
                            self.open_immich(id, name);
                        }
                        Some(Action::People(sel)) => {
                            self.restore = None;
                            self.end_search();
                            self.page = Page::People;
                            self.people.select(sel);
                        }
                        None => {}
                    }
                });
            if let Some(source) = opened.take() {
                self.open_surface(&ctx, source);
            }
            self.sync_places();
            // The Places pane sits at the right edge, outside the Tags panel.
            {
                let (page, flat, lib, held) = (self.page, &self.flat, &self.lib, &self.held);
                let row_of = move |id: i64| -> Option<FileRow> {
                    let on_page = (page == Page::Surface).then(|| flat.rows_of(&[id]).into_iter().next()).flatten();
                    on_page.or_else(|| lib.files_by_id(&[id]).first().map(|r| (*r).clone())).or_else(|| held.row(id))
                };
                let selection = if page == Page::Surface { &self.flat.selection } else { &self.grid.selection };
                let inp = PaneIn { selection, row_of: &row_of, lib: &self.lib, frame: self.frame };
                if let Some(id) = self.places.show(ui, &inp, &mut self.tex) {
                    // A click on a pin selects that photo, as a click on its cell does.
                    self.holder_mut().replace(id);
                }
            }
            if self.tags_open {
                let mut event = None;
                egui::Panel::right("tags")
                    .exact_size(tags_panel::WIDTH)
                    .resizable(false)
                    .frame(egui::Frame::new().fill(BG_SIDEBAR))
                    .show(ui, |ui| {
                        let r = ui.max_rect();
                        ui.painter().vline(r.left(), r.y_range(), Stroke::new(1.0, BORDER));
                        event = self.tags_panel.show(ui, &self.selected_rows, &self.lib.tags);
                    });
                match event {
                    Some(tags_panel::Event::Add(tags)) => {
                        let ids = self.target_ids();
                        if !ids.is_empty() {
                            self.ops.submit(Job::AddTags { ids, tags });
                        }
                    }
                    Some(tags_panel::Event::Remove(tag)) => {
                        let ids = self.target_ids();
                        if !ids.is_empty() {
                            self.ops.submit(Job::RemoveTag { ids, tag });
                        }
                    }
                    Some(tags_panel::Event::Close) => self.tags_open = false,
                    None => {}
                }
            }
            match self.page {
                Page::Surface => {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(BG_MAIN).inner_margin(egui::Margin::symmetric(6, 6)))
                        .show(ui, |ui| {
                            let draw = surface::Draw { tex: &mut self.tex, reqs: &mut self.reqs, frame: self.frame, caption: self.thumb_caption, thumb_px: self.grid.thumb_px, menu: &surface_menu };
                            self.flat.show(ui, draw);
                        });
                }
                Page::Library => {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(BG_MAIN).inner_margin(egui::Margin::symmetric(6, 6)))
                        .show(ui, |ui| {
                            let bench = self.bench.as_mut();
                            let menus = grid::Menus { photo: &photo_menu, folder: &folder_menu };
                            let draw = grid::Draw { tex: &mut self.tex, reqs: &mut self.reqs, bench, frame: self.frame, menus: &menus, caption: self.thumb_caption };
                            self.grid.show(ui, &self.lib, draw);
                        });
                }
                Page::Immich => {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(BG_MAIN).inner_margin(egui::Margin::symmetric(6, 6)))
                        .show(ui, |ui| {
                            let draw = immich::page::Draw { tex: &mut self.tex, frame: self.frame, caption: self.thumb_caption, thumb_px: self.grid.thumb_px };
                            self.immich.show_page(ui, draw);
                        });
                }
                Page::People => {
                    egui::CentralPanel::default().frame(egui::Frame::new().fill(BG_MAIN)).show(ui, |ui| {
                        self.people.show(ui, &mut self.lib, &mut self.tex, self.frame);
                    });
                }
            }
            // The map's tiles and the popup's photo queue behind nothing: after the page's own thumbnails.
            self.places.finish(&self.tex);
            places::paint_drag_badge(&ctx);
            // The tray's thumbnails are not on the page: ask for them on top of the page's own.
            self.tex.add_wanted(tray_jobs);
            // What the right-click menus and the header editor picked this frame.
            for pick in std::mem::take(&mut self.grid.commands) {
                self.dispatch(&ctx, pick.cmd, pick.folder, pick.photo);
            }
            for (cmd, path) in std::mem::take(&mut self.sidebar.commands) {
                self.dispatch(&ctx, cmd, Some(path), None);
            }
            for cmd in std::mem::take(&mut self.sidebar.albums.commands) {
                self.dispatch(&ctx, cmd, None, None);
            }
            for pick in std::mem::take(&mut self.flat.commands) {
                self.dispatch(&ctx, pick.cmd, None, pick.photo);
            }
            for (folder_id, description) in std::mem::take(&mut self.grid.saved_descriptions) {
                self.ops.submit(Job::Description { folder_id, description });
            }
        }
        self.reqs.tick(&ctx, &self.lib);
        self.follow_grid(&ctx);

        self.save_ui_state(&ctx);

        // Keep repainting while the loader or decoders still have work.
        if self.lib.load_done_in.is_none() || self.tex.has_jobs() {
            ctx.request_repaint();
        }

        let ms = t0.elapsed().as_secs_f32() * 1000.0;
        if self.frame_ms.len() < FRAME_WINDOW {
            self.frame_ms.push(ms);
        } else {
            let slot = self.frame as usize % FRAME_WINDOW;
            self.frame_ms[slot] = ms;
        }
        if let Some(b) = self.bench.as_mut().filter(|b| b.running()) {
            b.record(ms, t0);
            ctx.request_repaint();
            if b.finished() {
                b.report(self.tex.decoded_total);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                self.bench = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_path_is_the_parent_and_the_name() {
        assert_eq!(split_path("/a/b/c"), ("/a/b".to_owned(), "c".to_owned()));
        assert_eq!(split_path("/a/b/c/"), ("/a/b".to_owned(), "c".to_owned()));
        assert_eq!(split_path("/top"), ("/top".to_owned(), "top".to_owned()));
    }

    #[test]
    fn split_names_start_from_the_photos_day() {
        assert_eq!(day_name(1_233_811_200_000), "2009-02-05");
    }
}
