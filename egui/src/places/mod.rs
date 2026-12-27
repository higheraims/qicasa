//! The Places pane: a map on the right of whatever page is showing, with a pin per
//! located photo of that page, clustered, a search box, and "Place selected photos
//! here". The sidebar's Places collection is a list of nearest-city groups; a row opens
//! that city's photos as a flat page, which the pane then maps like any other. Core is
//! only ever called from background threads; their answers come back through a channel
//! and are applied in `poll`.
//!
//! Tiles are fetched through core's tile function on the decode pool (see `tiles`), so the
//! cache and the user's places settings stay in charge and this app opens no sockets.

mod cluster;
mod map;
pub mod mercator;
pub mod sidebar;
mod spider;
pub(crate) mod tiles;

use std::collections::HashMap;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Margin, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};
use qicasa_core::api;
use qicasa_core::db::PlaceCount;
use qicasa_core::geonames::{self, PlaceName};
use qicasa_core::places::{PlacesConfig, SearchHit};
use qicasa_core::types::FileRow;
use qicasa_core::AppState;

use crate::albums::surface::SurfacePage;
use crate::library::{Library, Section};
use crate::selection::{PhotoDrag, Selection};
use crate::style::*;
use crate::thumbs::{Job, Textures};
pub use cluster::Pin;
use map::{MapEvent, MapIn, MapView, OFFLINE_AFTER};

/// How long the library may keep changing before the place list is read again.
const REFRESH_DELAY: Duration = Duration::from_millis(800);
const TOAST_FOR: Duration = Duration::from_millis(2500);
/// `MIN_WIDTH`; the widest leaves `RESERVED_WIDTH` for the rest (`clampWidth`).
const PANE_MIN: f32 = 280.0;
const RESERVED_WIDTH: f32 = 400.0;

enum Msg {
    List(Vec<PlaceCount>),
    Config(PlacesConfig),
    ConfigFailed(String),
    Hits(Result<Vec<SearchHit>, String>),
    /// A location write finished: what it was, how many photos, and the updated rows.
    Written { what: Write, count: usize, result: Result<Vec<FileRow>, String> },
    Name(String, Option<PlaceName>),
    Toast(String),
}

#[derive(Clone, Copy)]
enum Write {
    Tag,
    Move,
    Remove,
}

/// Where the pane gets the photos it pins, per page (`visibleFilesRef.current("all")`).
pub enum PinPage<'a> {
    /// The library grid: every file of every section, whatever folder is highlighted.
    Library(&'a [Section]),
    /// An album, auto album, tag, place or search page: the photos it holds.
    Surface(&'a SurfacePage),
    /// The People page registers no photos, so nothing is pinned.
    NoPhotos,
}

/// The pins of a page and how many photos it holds ("N of M photos have a location").
pub fn pins_for(page: PinPage) -> (Vec<Pin>, usize) {
    match page {
        PinPage::Library(sections) => pins_of(sections.iter().filter_map(|s| s.files.as_ref()).flat_map(|f| f.iter())),
        PinPage::Surface(flat) => pins_of(flat.rows_iter()),
        PinPage::NoPhotos => (Vec::new(), 0),
    }
}

fn pins_of<'a>(rows: impl Iterator<Item = &'a FileRow>) -> (Vec<Pin>, usize) {
    let mut total = 0;
    let pins = rows
        .inspect(|_| total += 1)
        .filter_map(pin_of)
        .collect();
    (pins, total)
}

/// What the app hands the pane each frame.
pub struct PaneIn<'a> {
    /// The page's selection: "Place selected photos here" is for it, and its pins draw selected.
    pub selection: &'a Selection,
    /// A photo's current row, for the popup.
    pub row_of: &'a dyn Fn(i64) -> Option<FileRow>,
    pub lib: &'a Library,
    pub frame: u64,
}

pub struct PlacesPane {
    state: Arc<AppState>,
    ctx: egui::Context,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    /// View > Places (`placesPane`).
    pub open: bool,
    /// The pane's width, dragged from its left edge and kept across runs.
    pub width: f32,
    /// The sidebar's place list.
    list: Vec<PlaceCount>,
    list_loaded: bool,
    list_inflight: bool,
    seen_version: usize,
    dirty_since: Option<Instant>,
    pins: Vec<Pin>,
    /// How many photos the page holds.
    total: usize,
    pins_version: u64,
    /// Which page the pins are of (`surfaceKey`): the map refits when it changes.
    key: String,
    /// Fit the map to the pins as soon as there are some.
    fit_pending: bool,
    map: MapView,
    config: Option<PlacesConfig>,
    config_inflight: bool,
    toast: Option<(String, Instant)>,
    query: String,
    hits: Vec<SearchHit>,
    note: Option<String>,
    searching: bool,
    /// The photo whose popup is open.
    popup: Option<i64>,
    names: HashMap<String, Option<PlaceName>>,
    /// Decode jobs for the frame: the map's tiles and the popup's photo.
    wanted: Vec<Job>,
    /// Rows core returned for location writes, for the app to put into the library and the page.
    written: Vec<FileRow>,
    /// Jobs were queued last frame, so a closed pane has a queue to empty once.
    queued: bool,
}

fn format_place(p: &PlaceName) -> String {
    match &p.admin1 {
        Some(a) if !a.is_empty() => format!("Near {}, {a} ({})", p.name, p.country),
        _ => format!("Near {} ({})", p.name, p.country),
    }
}

fn name_key(lat: f64, lon: f64) -> String {
    format!("{lat},{lon}")
}

fn plural_photos(n: usize) -> String {
    if n == 1 { "1 photo".to_owned() } else { format!("{n} photos") }
}

/// "N of M photos have a location".
fn count_text(located: usize, total: usize) -> String {
    format!("{located} of {} {} a location", plural_photos(total), if located == 1 { "has" } else { "have" })
}

fn pin_of(f: &FileRow) -> Option<Pin> {
    Some(Pin { id: f.id, lat: f.lat?, lon: f.lon?, movable: f.location_source.as_deref().is_some_and(|s| s != "exif") })
}

/// The pane's width limits (`clampWidth`): at least `PANE_MIN`, at most what leaves room for the rest.
pub fn clamp_width(width: f32, window: f32) -> f32 {
    let max = (window - RESERVED_WIDTH).max(PANE_MIN);
    width.clamp(PANE_MIN, max)
}

impl PlacesPane {
    pub fn new(ctx: &egui::Context, lib: &Library, open: bool, width: f32) -> Self {
        let (tx, rx) = mpsc::channel();
        PlacesPane {
            state: lib.state(),
            ctx: ctx.clone(),
            tx,
            rx,
            open,
            width,
            list: Vec::new(),
            list_loaded: false,
            list_inflight: false,
            seen_version: 0,
            dirty_since: None,
            pins: Vec::new(),
            total: 0,
            pins_version: 0,
            key: String::new(),
            fit_pending: true,
            map: MapView::default(),
            config: None,
            config_inflight: false,
            toast: None,
            query: String::new(),
            hits: Vec::new(),
            note: None,
            searching: false,
            popup: None,
            names: HashMap::new(),
            wanted: Vec::new(),
            written: Vec::new(),
            queued: false,
        }
    }

    pub fn list(&self) -> &[PlaceCount] {
        &self.list
    }

    /// One line for the smoke script's `log` step.
    pub fn summary(&self) -> String {
        let at: Vec<String> = self.pins.iter().take(6).map(|p| {
            let s = self.map.screen_of(p.lat, p.lon);
            format!("{}@{:.0},{:.0}", p.id, s.x, s.y)
        }).collect();
        format!(
            "places open={} width={:.0} places_list={} pins={} total={} zoom={:.2} centre={:.3},{:.3} fanned={:?} tiles_loading={} tiles_failed={} popup={:?} at={at:?}",
            self.open,
            self.width,
            self.list.len(),
            self.pins.len(),
            self.total,
            self.map.zoom,
            self.map.lat,
            self.map.lon,
            self.map.fanned(),
            self.map.loading_tiles,
            self.map.failed_tiles,
            self.popup,
        )
    }

    fn spawn<F: FnOnce(&Arc<AppState>, &mpsc::Sender<Msg>) + Send + 'static>(&self, work: F) {
        let (state, tx, ctx) = (Arc::clone(&self.state), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            work(&state, &tx);
            ctx.request_repaint();
        });
    }

    /// View > Places, the status bar button and the pane's close button.
    pub fn toggle(&mut self) {
        self.set_open(!self.open);
    }

    /// Opening starts the map afresh, as if the pane were mounted anew: the whole world, fitted
    /// to the pins once there are some, with no search or popup left over.
    pub fn set_open(&mut self, open: bool) {
        if open == self.open {
            return;
        }
        self.open = open;
        if open {
            self.map = MapView::default();
            self.fit_pending = true;
            self.popup = None;
            self.hits.clear();
            self.note = None;
            self.query.clear();
            self.load_config();
        }
    }

    /// The pins of the page that is up. A different page (`key`) refits the map; the same page
    /// with other photos keeps the view.
    pub fn set_pins(&mut self, key: &str, pins: Vec<Pin>, total: usize) {
        if self.key != key {
            self.key = key.to_owned();
            self.fit_pending = true;
        }
        if self.popup.is_some_and(|id| !pins.iter().any(|p| p.id == id)) {
            self.popup = None;
        }
        self.pins = pins;
        self.total = total;
        self.pins_version += 1;
    }

    /// "Show on map": open the pane on a photo at zoom 14.
    pub fn focus(&mut self, lat: f64, lon: f64) {
        let was_open = self.open;
        self.set_open(true);
        if was_open {
            self.popup = None;
        }
        self.fit_pending = false;
        self.map.set_view(lat, lon, 14.0);
    }

    /// The places settings changed elsewhere (`PLACES_CONFIG_EVENT`): read them again. The
    /// settings dialog calls this after it saves.
    pub fn config_changed(&mut self) {
        self.load_config();
    }

    fn load_config(&mut self) {
        if self.config_inflight {
            return;
        }
        self.config_inflight = true;
        self.spawn(|state, tx| {
            let msg = match api::places::places_get_config(state) {
                Ok(c) => Msg::Config(c),
                Err(e) => Msg::ConfigFailed(e),
            };
            let _ = tx.send(msg);
        });
    }

    fn refresh(&mut self) {
        self.list_inflight = true;
        self.spawn(|state, tx| match api::places::list_places(state) {
            Ok(list) => {
                let _ = tx.send(Msg::List(list));
            }
            Err(e) => {
                eprintln!("[egui] list_places failed: {e}");
                let _ = tx.send(Msg::List(Vec::new()));
            }
        });
    }

    fn toast(&mut self, text: String) {
        self.toast = Some((text, Instant::now()));
        self.ctx.request_repaint_after(TOAST_FOR);
    }

    pub fn repaint_after(&self, wait: Duration) {
        self.ctx.request_repaint_after(wait);
    }

    /// Rows core returned for location writes since the last call.
    pub fn take_written(&mut self) -> Vec<FileRow> {
        std::mem::take(&mut self.written)
    }

    /// Apply what the threads sent, and re-read the place list a moment after the library
    /// changed (a scan fills coordinates folder by folder; a location write comes back as
    /// a `folder_changed` too). Called every frame, open or not, for the sidebar's list.
    pub fn poll(&mut self, lib: &Library, tex: &mut Textures) {
        if !self.list_loaded && !self.list_inflight {
            self.refresh();
        }
        if lib.version != self.seen_version {
            self.seen_version = lib.version;
            self.dirty_since.get_or_insert_with(Instant::now);
        }
        if let Some(since) = self.dirty_since {
            if since.elapsed() >= REFRESH_DELAY && !self.list_inflight {
                self.dirty_since = None;
                self.refresh();
            } else if since.elapsed() < REFRESH_DELAY {
                self.ctx.request_repaint_after(REFRESH_DELAY);
            }
        }
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::List(list) => {
                    self.list = list;
                    self.list_loaded = true;
                    self.list_inflight = false;
                }
                Msg::Config(c) => {
                    self.config_inflight = false;
                    if self.config.as_ref().is_some_and(|old| old.online_tiles != c.online_tiles || old.tile_url != c.tile_url) {
                        tex.drop_tiles();
                    }
                    self.config = Some(c);
                }
                Msg::ConfigFailed(e) => {
                    self.config_inflight = false;
                    eprintln!("[egui] places_get_config failed: {e}");
                }
                Msg::Hits(result) => {
                    self.searching = false;
                    match result {
                        Ok(hits) => {
                            self.note = hits.is_empty().then(|| "No places found".to_owned());
                            self.hits = hits;
                        }
                        Err(e) => {
                            self.hits.clear();
                            self.note = Some(e);
                        }
                    }
                }
                Msg::Written { what, count, result } => match result {
                    Ok(rows) => {
                        self.written.extend(rows);
                        if matches!(what, Write::Tag) {
                            self.toast(format!("Tagged {}", plural_photos(count)));
                        }
                        if matches!(what, Write::Remove) {
                            self.popup = None;
                        }
                        // The place groups follow the new coordinates.
                        self.dirty_since.get_or_insert_with(Instant::now);
                    }
                    Err(e) => self.toast(match what {
                        Write::Tag => format!("Tagging failed: {e}"),
                        Write::Move => format!("Move failed: {e}"),
                        Write::Remove => format!("Remove failed: {e}"),
                    }),
                },
                Msg::Name(key, name) => {
                    self.names.insert(key, name);
                }
                Msg::Toast(text) => self.toast(text),
            }
        }
        if let Some((_, at)) = &self.toast {
            if at.elapsed() >= TOAST_FOR {
                self.toast = None;
            }
        }
    }

    fn write_location(&self, ids: Vec<i64>, lat: f64, lon: f64, what: Write, lib: &Library) {
        let emitter = lib.emitter();
        let count = ids.len();
        self.spawn(move |state, tx| {
            let result = api::metadata::set_location(state, &emitter, ids, lat, lon);
            let _ = tx.send(Msg::Written { what, count, result });
        });
    }

    fn remove_location(&self, id: i64, lib: &Library) {
        let emitter = lib.emitter();
        self.spawn(move |state, tx| {
            let result = api::metadata::remove_location(state, &emitter, vec![id]);
            let _ = tx.send(Msg::Written { what: Write::Remove, count: 1, result });
        });
    }

    fn search(&mut self) {
        let q = self.query.trim().to_owned();
        if q.is_empty() || self.searching {
            return;
        }
        self.searching = true;
        self.note = None;
        self.spawn(move |state, tx| {
            let result = tiles::block_on(api::places::places_search(state, q));
            let _ = tx.send(Msg::Hits(result));
        });
    }

    fn enable_tiles(&mut self) {
        let Some(mut config) = self.config.clone() else { return };
        config.online_tiles = true;
        self.spawn(move |state, tx| match api::places::places_set_config(state, config) {
            Ok(c) => {
                let _ = tx.send(Msg::Config(c));
            }
            Err(e) => {
                let _ = tx.send(Msg::Toast(format!("Could not enable tiles: {e}")));
            }
        });
    }

    fn want_name(&mut self, lat: f64, lon: f64) {
        let key = name_key(lat, lon);
        if self.names.contains_key(&key) {
            return;
        }
        self.names.insert(key.clone(), None);
        self.spawn(move |_, tx| {
            let _ = tx.send(Msg::Name(key, geonames::nearest(lat, lon)));
        });
    }

    /// Draw the pane at the right edge, beside the page. Returns the photo a pin click selected.
    /// Call it before the central panel, and `finish` after it.
    pub fn show(&mut self, ui: &mut Ui, inp: &PaneIn, tex: &mut Textures) -> Option<i64> {
        if !self.open {
            return None;
        }
        self.wanted.clear();
        if self.fit_pending && !self.pins.is_empty() {
            self.fit_pending = false;
            let (mut sw, mut ne) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
            for p in &self.pins {
                sw = (sw.0.min(p.lat), sw.1.min(p.lon));
                ne = (ne.0.max(p.lat), ne.1.max(p.lon));
            }
            self.map.fit(sw, ne);
        }
        if self.config.is_none() {
            self.load_config();
        }
        let window = ui.ctx().content_rect().width();
        let max = (window - RESERVED_WIDTH).max(PANE_MIN);
        let mut selected = None;
        let pane = egui::Panel::right("places-pane")
            .resizable(true)
            .default_size(clamp_width(self.width, window))
            .size_range(PANE_MIN..=max)
            .frame(egui::Frame::new().fill(BG_SIDEBAR).stroke(Stroke::new(1.0, BORDER)))
            .show(ui, |ui| selected = self.pane(ui, inp, tex));
        self.width = pane.response.rect.width();
        selected
    }

    /// Hand the map's tiles and the popup's photo to the decoders. They go in after the page's
    /// own thumbnails, so the page must have queued its own first.
    pub fn finish(&mut self, tex: &Textures) {
        if self.open || self.queued {
            self.queued = self.open && !self.wanted.is_empty();
            tex.set_extra(std::mem::take(&mut self.wanted));
        }
    }

    /// Places pane: the count strip, the search, the map.
    fn pane(&mut self, ui: &mut Ui, inp: &PaneIn, tex: &mut Textures) -> Option<i64> {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        // The strip: the count, a toast, and the close button.
        let mut close = false;
        egui::Frame::new().inner_margin(Margin::symmetric(8, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let toast = self.toast.as_ref().map(|t| t.0.clone());
                let room = ui.available_width() - 18.0 - toast.as_ref().map_or(0.0, |t| t.len() as f32 * 6.0 + 20.0);
                ui.allocate_ui(Vec2::new(room.max(40.0), 16.0), |ui| {
                    ui.add(egui::Label::new(RichText::new(count_text(self.pins.len(), self.total)).size(11.0).color(TEXT_DIM)).truncate());
                });
                if let Some(t) = toast {
                    egui::Frame::new().fill(BG_HOVER).corner_radius(CornerRadius::same(3)).inner_margin(Margin::symmetric(6, 1)).show(ui, |ui| {
                        ui.label(RichText::new(t).size(11.0).color(TEXT));
                    });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::click());
                    let colour = if resp.hovered() { TEXT } else { TEXT_MUTED };
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, "\u{d7}", FontId::proportional(16.0), colour);
                    if resp.on_hover_text("Close").clicked() {
                        close = true;
                    }
                });
            });
        });
        divider(ui);
        self.search_box(ui, inp);
        divider(ui);

        let crosshair = !inp.selection.is_empty();
        let attribution = self.config.as_ref().map(|c| c.attribution.clone()).filter(|a| !a.is_empty()).unwrap_or_else(|| "\u{a9} OpenStreetMap contributors".to_owned());
        let mut wanted = std::mem::take(&mut self.wanted);
        let events = {
            let mut map_in = MapIn { pins: &self.pins, pins_version: self.pins_version, selected: inp.selection, state: &self.state, attribution: &attribution, crosshair, frame: inp.frame, wanted: &mut wanted };
            self.map.show(ui, &mut map_in, tex)
        };
        self.wanted = wanted;
        self.notices(ui);
        let mut selected = None;
        for ev in events {
            if let Some(id) = self.on_map_event(ev, inp) {
                selected = Some(id);
            }
        }
        self.popup_ui(ui, inp, tex);
        if close {
            self.set_open(false);
        }
        selected
    }

    fn on_map_event(&mut self, ev: MapEvent, inp: &PaneIn) -> Option<i64> {
        match ev {
            MapEvent::PinClicked(id) => {
                self.popup = Some(id);
                if let Some((lat, lon)) = (inp.row_of)(id).and_then(|r| r.lat.zip(r.lon)) {
                    self.want_name(lat, lon);
                }
                return Some(id);
            }
            MapEvent::Moved { id, lat, lon } => {
                let (lat, lon) = (lat.clamp(-90.0, 90.0), lon);
                self.write_location(vec![id], lat, lon, Write::Move, inp.lib);
            }
            MapEvent::Dropped { ids, lat, lon } => self.write_location(ids, lat.clamp(-90.0, 90.0), lon, Write::Tag, inp.lib),
            MapEvent::Background => self.popup = None,
        }
        None
    }

    /// The search box and "Place selected photos here".
    fn search_box(&mut self, ui: &mut Ui, inp: &PaneIn) {
        let mut go = false;
        let mut pick = None;
        egui::Frame::new().inner_margin(Margin::symmetric(8, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            let edit = egui::TextEdit::singleline(&mut self.query).hint_text("Search for a place (Enter)").desired_width(f32::INFINITY).font(FontId::proportional(11.0)).margin(Margin::symmetric(6, 3));
            let resp = ui.add(edit);
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                go = true;
                resp.request_focus();
            }
            if let Some(note) = &self.note {
                ui.label(RichText::new(note).size(11.0).color(TEXT_MUTED));
            }
            if !self.hits.is_empty() {
                egui::ScrollArea::vertical().id_salt("places-hits").max_height(140.0).show(ui, |ui| {
                    for (i, h) in self.hits.iter().enumerate() {
                        let (rect, r) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::click());
                        if r.hovered() {
                            ui.painter().rect_filled(rect, CornerRadius::ZERO, BG_HOVER);
                        }
                        ui.painter().with_clip_rect(rect.shrink2(Vec2::new(4.0, 0.0))).text(rect.left_center() + Vec2::new(4.0, 0.0), Align2::LEFT_CENTER, &h.name, FontId::proportional(11.0), TEXT);
                        if r.on_hover_text(&h.name).clicked() {
                            pick = Some(i);
                        }
                    }
                });
            }
            if !inp.selection.is_empty() {
                let (rect, r) = ui.allocate_exact_size(Vec2::new(ui.painter().layout_no_wrap("Place selected photos here".into(), FontId::proportional(11.0), Color32::WHITE).size().x + 20.0, 22.0), Sense::click());
                let fill = if r.hovered() { Color32::from_rgb(0x34, 0xa8, 0x4b) } else { Color32::from_rgb(0x2e, 0x9d, 0x44) };
                ui.painter().rect_filled(rect, CornerRadius::same(3), fill);
                ui.painter().rect_stroke(rect, CornerRadius::same(3), Stroke::new(1.0, Color32::from_rgb(0x1e, 0x7d, 0x32)), StrokeKind::Inside);
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, "Place selected photos here", FontId::proportional(11.0), Color32::WHITE);
                if r.clicked() {
                    // Tags the whole selection, held photos included, at whatever the crosshair is over.
                    let (lat, lon) = self.map.latlon_at(self.map.rect.center());
                    self.write_location(inp.selection.ids(), lat.clamp(-90.0, 90.0), lon, Write::Tag, inp.lib);
                }
            }
        });
        if go {
            self.search();
        }
        if let Some(i) = pick {
            let h = self.hits[i].clone();
            self.map.set_view(h.lat, h.lon, 12.0);
            self.fit_pending = false;
            self.hits.clear();
            self.note = None;
        }
    }

    /// The tiles-off banner and the offline one, over the top of the map.
    fn notices(&mut self, ui: &mut Ui) {
        let rect = self.map.rect;
        let Some(config) = self.config.as_ref() else { return };
        if !config.online_tiles {
            let area = Rect::from_min_max(rect.left_top() + Vec2::new(48.0, 8.0), rect.right_top() + Vec2::new(-8.0, 8.0 + 34.0));
            let mut enable = false;
            ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                egui::Frame::new().fill(BG_HEADER).stroke(Stroke::new(1.0, BORDER)).corner_radius(CornerRadius::same(3)).inner_margin(Margin::symmetric(8, 6)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(RichText::new("Map tiles are off. Enable online map tiles (OpenStreetMap)?").size(11.0).color(TEXT)).wrap());
                        if ui.add(egui::Button::new(RichText::new("Enable").size(11.0).color(TEXT)).fill(BG_HOVER).stroke(Stroke::new(1.0, BORDER))).clicked() {
                            enable = true;
                        }
                    });
                });
            });
            if enable {
                self.enable_tiles();
            }
        } else if self.map.failed_tiles >= OFFLINE_AFTER {
            let w = 190.0;
            let area = Rect::from_min_size(egui::pos2(rect.center().x - w / 2.0, rect.top() + 8.0), Vec2::new(w, 26.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                egui::Frame::new().fill(BG_HEADER).stroke(Stroke::new(1.0, BORDER)).corner_radius(CornerRadius::same(3)).inner_margin(Margin::symmetric(8, 6)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| ui.label(RichText::new("Map tiles unavailable offline").size(11.0).color(TEXT)));
                });
            });
        }
    }

    /// Places popup: a pin's thumbnail, nearest town and coordinates, and Remove location.
    fn popup_ui(&mut self, ui: &mut Ui, inp: &PaneIn, tex: &mut Textures) {
        let Some(row) = self.popup.and_then(|id| (inp.row_of)(id)) else { return };
        let Some((lat, lon)) = row.lat.zip(row.lon) else { return };
        self.want_name(lat, lon);
        let tip = self.map.screen_of(lat, lon);
        if !self.map.rect.expand(60.0).contains(tip) {
            return;
        }
        if !tex.has(row.id) && !tex.failed(row.id) {
            self.wanted.insert(0, tex.job_for(&row));
        }
        let place = self.names.get(&name_key(lat, lon)).cloned().flatten().map(|p| format_place(&p));
        let removable = row.location_source.as_deref().is_some_and(|s| s != "exif");
        let mut remove = false;
        let dark = Color32::from_rgb(0x22, 0x22, 0x22);
        egui::Area::new(ui.scope_id().with("places-popup")).order(egui::Order::Foreground).fixed_pos(tip - Vec2::new(0.0, 28.0)).pivot(Align2::CENTER_BOTTOM).show(ui.ctx(), |ui| {
            egui::Frame::new().fill(Color32::WHITE).corner_radius(CornerRadius::same(8)).inner_margin(Margin::symmetric(12, 10)).shadow(egui::Shadow { offset: [0, 2], blur: 8, spread: 0, color: Color32::from_black_alpha(90) }).show(ui, |ui| {
                ui.set_min_width(150.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                if let Some(t) = tex.get_mut(row.id) {
                    t.last_drawn = inp.frame;
                    let size = t.texture.size_vec2();
                    let w = 96.0;
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, w * size.y / size.x.max(1.0)), Sense::hover());
                    ui.painter().image(t.texture.id(), rect, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                }
                if let Some(p) = place {
                    ui.label(RichText::new(p).strong().size(12.0).color(dark));
                }
                ui.label(RichText::new(format!("{lat:.5}, {lon:.5}")).size(12.0).color(Color32::from_rgb(0x55, 0x55, 0x55)));
                if removable {
                    ui.add_space(2.0);
                    if ui.add(egui::Button::new(RichText::new("Remove location").size(11.0).color(dark)).fill(Color32::from_rgb(0xef, 0xef, 0xef)).stroke(Stroke::new(1.0, Color32::from_rgb(0xb0, 0xb0, 0xb0)))).clicked() {
                        remove = true;
                    }
                }
            });
        });
        if remove {
            self.remove_location(row.id, inp.lib);
        }
    }
}

fn divider(ui: &mut Ui) {
    let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(line, CornerRadius::ZERO, BORDER);
}

/// While photos are dragged from a grid, a small count by the pointer says what is being carried.
pub fn paint_drag_badge(ctx: &egui::Context) {
    let Some(drag) = egui::DragAndDrop::payload::<PhotoDrag>(ctx) else { return };
    let Some(pos) = ctx.pointer_latest_pos() else { return };
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::NULL.with("photo-drag-badge")));
    let galley = painter.layout_no_wrap(plural_photos(drag.0.len()), FontId::proportional(11.0), Color32::WHITE);
    let rect = Rect::from_min_size(pos + Vec2::new(14.0, 14.0), galley.size() + Vec2::new(14.0, 8.0));
    painter.rect_filled(rect, CornerRadius::same(3), ACCENT);
    painter.galley(rect.min + Vec2::new(7.0, 4.0), galley, Color32::WHITE);
    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
}

#[cfg(test)]
mod tests {
    use super::*;
    use qicasa_core::db::SectionRow;
    use qicasa_core::types::{FileKind, ThumbState};

    fn row(id: i64, at: Option<(f64, f64)>, source: Option<&str>) -> FileRow {
        FileRow {
            duration_ms: None,
            id,
            name: format!("{id}.jpg"),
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
            lat: at.map(|a| a.0),
            lon: at.map(|a| a.1),
            hidden: false,
            date_override: None,
            tags: vec![],
            file_tags: vec![],
            location_source: source.map(str::to_owned),
        }
    }

    fn section(id: i64, files: Option<Vec<FileRow>>) -> Section {
        let n = files.as_ref().map_or(0, Vec::len) as i64;
        Section {
            row: SectionRow { folder_id: id, path: format!("/p/{id}"), count: n, display_name: None, date: None, recent: None, description: None, hidden: false, videos: 0 },
            files,
            parent: None,
        }
    }

    #[test]
    fn count_text_agrees_with_numbers() {
        assert_eq!(count_text(1, 1), "1 of 1 photo has a location");
        assert_eq!(count_text(0, 3), "0 of 3 photos have a location");
        assert_eq!(count_text(2, 5), "2 of 5 photos have a location");
    }

    #[test]
    fn place_names_read_as_expected() {
        let p = PlaceName { name: "Town".into(), admin1: Some("Region".into()), country: "XX".into(), distance_km: 1.0 };
        assert_eq!(format_place(&p), "Near Town, Region (XX)");
        let q = PlaceName { admin1: None, ..p };
        assert_eq!(format_place(&q), "Near Town (XX)");
    }

    #[test]
    fn the_library_page_pins_every_located_photo_of_every_section_not_just_one_folder() {
        let sections = [
            section(1, Some(vec![row(1, Some((10.0, 20.0)), Some("exif")), row(2, None, None)])),
            section(2, Some(vec![row(3, Some((11.0, 21.0)), Some("manual"))])),
            // A section the loader has not reached holds no rows yet.
            section(3, None),
        ];
        let (pins, total) = pins_for(PinPage::Library(&sections));
        assert_eq!(pins.iter().map(|p| p.id).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(total, 3);
    }

    #[test]
    fn exif_pins_are_fixed_and_user_set_ones_can_move() {
        let (pins, _) = pins_of([row(1, Some((1.0, 2.0)), Some("exif")), row(2, Some((1.0, 2.0)), Some("manual")), row(3, Some((1.0, 2.0)), None)].iter());
        assert_eq!(pins.iter().map(|p| p.movable).collect::<Vec<_>>(), [false, true, false]);
    }

    #[test]
    fn a_flat_page_pins_the_photos_it_holds_and_counts_them_all() {
        let page = SurfacePage::with_rows(vec![row(7, Some((1.0, 2.0)), None), row(8, None, None), row(9, Some((3.0, 4.0)), None)]);
        let (pins, total) = pins_for(PinPage::Surface(&page));
        assert_eq!(pins.iter().map(|p| p.id).collect::<Vec<_>>(), [7, 9]);
        assert_eq!(total, 3);
        assert_eq!(count_text(pins.len(), total), "2 of 3 photos have a location");
    }

    #[test]
    fn the_people_page_pins_nothing() {
        let (pins, total) = pins_for(PinPage::NoPhotos);
        assert!(pins.is_empty());
        assert_eq!(total, 0);
    }

    #[test]
    fn the_pane_keeps_its_width_between_the_minimum_and_what_leaves_room() {
        assert_eq!(clamp_width(100.0, 1400.0), 280.0);
        assert_eq!(clamp_width(360.0, 1400.0), 360.0);
        assert_eq!(clamp_width(1200.0, 1400.0), 1000.0);
        // A narrow window never pushes the maximum under the minimum.
        assert_eq!(clamp_width(500.0, 600.0), 280.0);
    }
}
