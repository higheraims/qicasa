//! Tools > Settings: the Immich connection, the Name tags
//! (face detection) options, videos, and the Places options. Every setting
//! is here, with its save rule:
//!
//! - Immich: Save, and Test connection (which saves first). The API key box is
//!   write-only: left alone keeps the stored key, typing or Clear changes it.
//!   The Import videos box saves at once.
//! - Name tags: the checkbox, both sliders, the Picasa data folder and the
//!   re-cluster button save or act at once; the status line refreshes every 5 s.
//!   A slider saves when released (not each step of a drag).
//! - Videos: the box saves at once, and once saved every online root is
//!   rescanned so video files come into the library or leave it.
//! - Places: the online-tiles box saves at once, the three text fields on Save,
//!   and the tile cache can be cleared.
//!
//! Every core call runs on its own thread and answers on the dialog's channel.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Id, RichText, Stroke, Vec2};
use qicasa_core::api;
use qicasa_core::api::immich::ImmichConfigView;
use qicasa_core::api::library::PicasaDataProbe;
use qicasa_core::api::places::TileCacheInfo;
use qicasa_core::faces::db::{FacesStatus, ReclusterResult};
use qicasa_core::faces::FacesConfig;
use qicasa_core::places::PlacesConfig;
use qicasa_core::video::{Tools, VideoConfig};

use crate::modal::{self, Outcome, Spec};
use crate::ops::Env;
use crate::photo_dialogs::{actions, btn, label};
use crate::style::*;

const WIDTH: f32 = 360.0;
const STATUS_EVERY: Duration = Duration::from_secs(5);

/// What the dialog asks of the app after a frame.
#[derive(Default)]
pub struct Out {
    pub close: bool,
    /// Places settings were saved: the Places page reads them again.
    pub places_changed: bool,
    /// Browse was pressed: open the folder picker for the Picasa data folder.
    pub browse: bool,
    /// Include videos changed and was saved: rescan every online root.
    pub rescan_all: bool,
}

enum Msg {
    Immich(Result<ImmichConfigView, String>),
    ImmichSaved(Result<(), String>),
    ImmichTested(Result<(String, usize), String>),
    Faces(Result<FacesConfig, String>),
    /// A save answered; the previous config comes back so a failure can restore it.
    FacesSaved(Result<FacesConfig, String>, FacesConfig),
    Status(Result<FacesStatus, String>),
    Probe(Result<PicasaDataProbe, String>),
    Recluster(Result<ReclusterResult, String>),
    Places(Result<PlacesConfig, String>),
    PlacesSaved(Result<PlacesConfig, String>),
    Cache(Option<TileCacheInfo>),
    CacheCleared(Result<(), String>),
    Videos(Result<VideoConfig, String>),
    /// A save answered; the previous config comes back so a failure can restore it.
    VideosSaved(Result<VideoConfig, String>, VideoConfig),
    Tools(Tools),
}

enum Probe {
    Idle,
    Checking,
    Done(PicasaDataProbe),
    Failed(String),
}

enum Test {
    Idle,
    Testing,
    Ok { albums: usize, version: String },
    Failed(String),
}

enum Recluster {
    Idle,
    Running,
    Done(ReclusterResult),
    Failed(String),
}

pub struct SettingsDlg {
    env: Env,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    // Immich
    server_url: String,
    has_key: bool,
    server_version: Option<String>,
    key_input: String,
    key_dirty: bool,
    immich_error: Option<String>,
    saving: bool,
    test: Test,
    // Name tags
    faces: Option<FacesConfig>,
    faces_error: Option<String>,
    status: Option<Result<FacesStatus, String>>,
    status_asked: Option<Instant>,
    status_inflight: bool,
    probe: Probe,
    prefix_draft: String,
    prefix_for: Option<Option<String>>,
    recluster: Recluster,
    // Places
    places: Option<PlacesConfig>,
    draft: [String; 3],
    cache: Option<TileCacheInfo>,
    places_error: Option<String>,
    places_changed: bool,
    // Videos
    videos: Option<VideoConfig>,
    videos_error: Option<String>,
    rescan_all: bool,
    tools: Option<Tools>,
}

impl SettingsDlg {
    pub fn new(env: Env) -> Self {
        let (tx, rx) = channel();
        let dlg = SettingsDlg {
            env,
            tx,
            rx,
            server_url: String::new(),
            has_key: false,
            server_version: None,
            key_input: String::new(),
            key_dirty: false,
            immich_error: None,
            saving: false,
            test: Test::Idle,
            faces: None,
            faces_error: None,
            status: None,
            status_asked: None,
            status_inflight: false,
            probe: Probe::Idle,
            prefix_draft: String::new(),
            prefix_for: None,
            recluster: Recluster::Idle,
            places: None,
            draft: Default::default(),
            cache: None,
            places_error: None,
            places_changed: false,
            videos: None,
            videos_error: None,
            rescan_all: false,
            tools: None,
        };
        dlg.run(|env| {
            Msg::Immich(if no_keyring() {
                Ok(ImmichConfigView { server_url: String::new(), has_key: false, server_version: None })
            } else {
                api::immich::immich_get_config(&env.state)
            })
        });
        dlg.run(|env| Msg::Faces(api::faces::faces_get_config(&env.state)));
        dlg.run(|env| Msg::Places(api::places::places_get_config(&env.state)));
        dlg.run(|env| Msg::Videos(api::videos::videos_get_config(&env.state)));
        dlg.run(|_| Msg::Tools(api::videos::videos_tools()));
        dlg.load_cache();
        dlg
    }

    /// Run `f` on a thread of its own; its answer reaches `poll` and wakes the UI.
    fn run(&self, f: impl FnOnce(&Env) -> Msg + Send + 'static) {
        let (tx, env) = (self.tx.clone(), self.env.clone());
        std::thread::spawn(move || {
            let _ = tx.send(f(&env));
            env.ctx.request_repaint();
        });
    }

    fn load_cache(&self) {
        self.run(|env| Msg::Cache(api::places::tile_cache_info(&env.state).ok()));
    }

    fn probe_dir(&mut self, dir: String) {
        self.probe = Probe::Checking;
        self.run(move |_| Msg::Probe(api::library::picasa_data_probe(dir)));
    }

    /// The folder Browse picked: stored as the Picasa data folder, and probed.
    pub fn picked_data_dir(&mut self, dir: String) {
        self.update_faces(|c| c.picasa_data_dir = Some(dir.clone()));
        self.probe_dir(dir);
    }

    /// Change the faces config now and save it; a failed save puts the old one back.
    fn update_faces(&mut self, change: impl FnOnce(&mut FacesConfig)) {
        let Some(prev) = self.faces.clone() else { return };
        let mut next = prev.clone();
        change(&mut next);
        self.faces = Some(next.clone());
        self.run(move |env| Msg::FacesSaved(api::faces::faces_set_config(&env.state, &env.emitter, next), prev));
    }

    /// Change the video settings now and save them; a failed save puts the old ones back.
    fn update_videos(&mut self, change: impl FnOnce(&mut VideoConfig)) {
        let Some(prev) = self.videos.clone() else { return };
        let mut next = prev.clone();
        change(&mut next);
        self.videos = Some(next.clone());
        self.videos_error = None;
        self.run(move |env| Msg::VideosSaved(api::videos::videos_set_config(&env.state, next), prev));
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Immich(Ok(c)) => {
                    self.server_url = c.server_url;
                    self.has_key = c.has_key;
                    self.server_version = c.server_version;
                }
                Msg::Immich(Err(e)) => self.immich_error = Some(e),
                Msg::ImmichSaved(r) => {
                    self.saving = false;
                    match r {
                        Ok(()) => self.key_saved(),
                        Err(e) => self.immich_error = Some(e),
                    }
                }
                Msg::ImmichTested(r) => match r {
                    Ok((version, albums)) => {
                        self.key_saved();
                        self.server_version = Some(version.clone());
                        self.test = Test::Ok { albums, version };
                    }
                    Err(e) => self.test = Test::Failed(e),
                },
                Msg::Faces(Ok(c)) => {
                    if let Some(dir) = c.picasa_data_dir.clone() {
                        self.probe_dir(dir);
                    }
                    self.faces = Some(c);
                }
                Msg::Faces(Err(e)) => self.faces_error = Some(e),
                Msg::FacesSaved(Ok(c), _) => self.faces = Some(c),
                Msg::FacesSaved(Err(e), prev) => {
                    eprintln!("[egui] faces_set_config failed: {e}");
                    self.faces = Some(prev);
                }
                Msg::Status(r) => {
                    self.status_inflight = false;
                    self.status = Some(r);
                }
                Msg::Probe(Ok(p)) => self.probe = Probe::Done(p),
                Msg::Probe(Err(e)) => self.probe = Probe::Failed(e),
                Msg::Recluster(Ok(r)) => self.recluster = Recluster::Done(r),
                Msg::Recluster(Err(e)) => self.recluster = Recluster::Failed(e),
                Msg::Places(Ok(c)) => self.set_places(c),
                Msg::PlacesSaved(Ok(c)) => {
                    // The write is done by now, so the Places page reading it again sees the new values.
                    self.places_changed = true;
                    self.set_places(c);
                }
                Msg::Places(Err(e)) => self.places_error = Some(e),
                Msg::PlacesSaved(Err(e)) => self.places_error = Some(e),
                Msg::Cache(c) => self.cache = c,
                Msg::Videos(Ok(c)) => self.videos = Some(c),
                Msg::Tools(t) => self.tools = Some(t),
                Msg::Videos(Err(e)) => self.videos_error = Some(e),
                Msg::VideosSaved(Ok(c), prev) => {
                    // Rescan only after the write, so the scan sees the new setting.
                    self.rescan_all |= c.include_videos != prev.include_videos;
                    self.videos = Some(c);
                }
                Msg::VideosSaved(Err(e), prev) => {
                    self.videos_error = Some(e);
                    self.videos = Some(prev);
                }
                Msg::CacheCleared(r) => {
                    if let Err(e) = r {
                        self.places_error = Some(e);
                    }
                    self.load_cache();
                }
            }
            // A save is the only message that carries the Places config back from a write.
            ctx.request_repaint();
        }
        // The face pass runs in the background, so the counts can move on their own: ask again every 5 s.
        let due = self.status_asked.is_none_or(|t| t.elapsed() >= STATUS_EVERY);
        if due && !self.status_inflight {
            self.status_asked = Some(Instant::now());
            self.status_inflight = true;
            self.run(|env| Msg::Status(api::faces::faces_status(&env.state)));
        }
        ctx.request_repaint_after(STATUS_EVERY.saturating_sub(self.status_asked.map_or(Duration::ZERO, |t| t.elapsed())).max(Duration::from_millis(50)));
    }

    fn set_places(&mut self, c: PlacesConfig) {
        self.draft = [c.tile_url.clone(), c.attribution.clone(), c.nominatim_url.clone()];
        self.places = Some(c);
        self.places_error = None;
    }

    /// The key typed or cleared was saved: the box empties and shows whether one is stored.
    fn key_saved(&mut self) {
        if self.key_dirty {
            self.has_key = !self.key_input.is_empty();
            self.key_input.clear();
            self.key_dirty = false;
        }
    }

    /// Save the Immich fields; with `test`, then try the connection (Test saves first, so typing
    /// a URL and key and pressing Test just works).
    fn save_immich(&mut self, test: bool) {
        let url = self.server_url.trim().to_owned();
        let key = self.key_dirty.then(|| self.key_input.clone());
        if test {
            self.test = Test::Testing;
            self.run(move |env| {
                if no_keyring() {
                    return Msg::ImmichTested(Err("keyring disabled (QICASA_NO_KEYRING)".to_owned()));
                }
                let saved = api::immich::immich_set_config(&env.state, url, key);
                let result = saved.and_then(|()| crate::places::tiles::block_on(api::immich::immich_test_connection(&env.state)).map(|r| (r.version, r.album_count)));
                Msg::ImmichTested(result)
            });
        } else {
            self.saving = true;
            self.immich_error = None;
            self.run(move |env| {
                if no_keyring() {
                    return Msg::ImmichSaved(Err("keyring disabled (QICASA_NO_KEYRING)".to_owned()));
                }
                Msg::ImmichSaved(api::immich::immich_set_config(&env.state, url, key))
            });
        }
    }

    fn save_places(&mut self, config: PlacesConfig) {
        self.run(move |env| Msg::PlacesSaved(api::places::places_set_config(&env.state, config)));
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Out {
        self.poll(ctx);
        let mut out = Out::default();
        let spec = Spec { title: "Settings", width: WIDTH, buttons: &[], enter: None };
        let height = (ctx.content_rect().height() * 0.72).max(240.0);
        let outcome = modal::show(ctx, Id::unique("settings-dialog"), &spec, |ui| {
            egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                ui.set_width(WIDTH - 24.0 - 8.0);
                self.immich_section(ui);
                section_gap(ui);
                self.faces_section(ui, &mut out);
                section_gap(ui);
                self.videos_section(ui);
                section_gap(ui);
                self.places_section(ui);
            });
        });
        if outcome == Outcome::Dismissed {
            out.close = true;
        }
        out.places_changed = std::mem::take(&mut self.places_changed);
        out.rescan_all = std::mem::take(&mut self.rescan_all);
        out
    }

    // ── Immich ──────────────────────────────────────────────────────────────

    fn immich_section(&mut self, ui: &mut egui::Ui) {
        title(ui, "Immich");
        field(ui, "Server URL", |ui| {
            input(ui, &mut self.server_url, "http://host:2283", true, false);
        });
        field(ui, "API key", |ui| {
            ui.horizontal(|ui| {
                let clear_w = if self.has_key { 46.0 } else { 0.0 };
                let hint = if self.has_key { "(key stored)" } else { "no key stored" };
                let before = self.key_input.clone();
                let w = ui.available_width() - clear_w;
                ui.add(egui::TextEdit::singleline(&mut self.key_input).password(true).hint_text(muted(hint)).desired_width(w).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)));
                if self.key_input != before {
                    self.key_dirty = true;
                }
                if self.has_key && small_button(ui, "Clear", true).on_hover_text("Remove the stored key").clicked() {
                    self.key_input.clear();
                    self.key_dirty = true;
                }
            });
        });
        let testing = matches!(self.test, Test::Testing);
        let (save, test) = (if self.saving { "Saving\u{2026}" } else { "Save" }, if testing { "Testing\u{2026}" } else { "Test connection" });
        match actions(ui, &[btn(save, true, !self.saving), btn(test, false, !testing)]) {
            Some(0) => self.save_immich(false),
            Some(_) => self.save_immich(true),
            None => {}
        }
        if let Some(e) = &self.immich_error {
            status(ui, e, ERROR);
        }
        match &self.test {
            Test::Ok { albums, version } => status(ui, &format!("Connected: server {version}, {albums} {} visible", if *albums == 1 { "album" } else { "albums" }), SUCCESS),
            Test::Failed(e) => status(ui, e, ERROR),
            Test::Idle if self.immich_error.is_none() => {
                if let Some(v) = &self.server_version {
                    status(ui, &format!("Last known server version: {v}"), TEXT_MUTED);
                }
            }
            _ => {}
        }
        ui.add_space(6.0);
        let loaded = self.videos.is_some();
        let mut import = self.videos.as_ref().is_some_and(|c| c.immich_import_videos);
        if ui.add_enabled(loaded, egui::Checkbox::new(&mut import, RichText::new("Import videos").size(12.0).color(TEXT))).changed() {
            self.update_videos(|c| c.immich_import_videos = import);
        }
        ui.add(egui::Label::new(RichText::new("Off by default: an import leaves an album's videos on the server.").size(11.0).color(TEXT_MUTED)).wrap());
    }

    // ── Videos ──────────────────────────────────────────────────────────────

    fn videos_section(&mut self, ui: &mut egui::Ui) {
        title(ui, "Videos");
        let loaded = self.videos.is_some();
        let mut include = self.videos.as_ref().is_some_and(|c| c.include_videos);
        if ui.add_enabled(loaded, egui::Checkbox::new(&mut include, RichText::new("Include videos").size(12.0).color(TEXT))).changed() {
            self.update_videos(|c| c.include_videos = include);
        }
        ui.add(egui::Label::new(RichText::new("Off by default: qicasa leaves video files alone and never reads them. Changing this rescans your folders.").size(11.0).color(TEXT_MUTED)).wrap());
        if let Some(e) = &self.videos_error {
            status(ui, e, ERROR);
        }
        match &self.tools {
            None => status(ui, "Looking for ffmpeg\u{2026}", TEXT_MUTED),
            Some(t) => {
                let (text, colour) = tools_line(t);
                status(ui, &text, colour);
            }
        }
    }

    // ── Name tags ───────────────────────────────────────────────────────────

    fn faces_section(&mut self, ui: &mut egui::Ui, out: &mut Out) {
        title(ui, "Name tags");
        let loaded = self.faces.is_some();
        let mut enabled = self.faces.as_ref().is_some_and(|c| c.enabled);
        if ui.add_enabled(loaded, egui::Checkbox::new(&mut enabled, RichText::new("Enable face detection").size(12.0).color(TEXT))).changed() {
            self.update_faces(|c| c.enabled = enabled);
        }
        ui.add_space(6.0);
        let join = self.faces.as_ref().map_or(0.55, |c| c.join_threshold);
        let suggest = self.faces.as_ref().map_or(0.45, |c| c.suggest_threshold);
        if let Some(v) = threshold(ui, &format!("Cluster threshold ({join:.2})"), join, 0.4..=0.7, loaded, None) {
            self.update_faces(|c| c.join_threshold = v);
        }
        if let Some(v) = threshold(ui, &format!("Suggestion threshold ({suggest:.2})"), suggest, 0.3..=0.6, loaded, Some("Lower offers more, less certain suggestions.")) {
            self.update_faces(|c| c.suggest_threshold = v);
        }

        field(ui, "Picasa data folder", |ui| {
            let dir = self.faces.as_ref().and_then(|c| c.picasa_data_dir.clone());
            ui.horizontal(|ui| {
                let buttons_w = 54.0 + if dir.is_some() { 46.0 } else { 0.0 };
                let mut shown = dir.clone().unwrap_or_default();
                ui.add(egui::TextEdit::singleline(&mut shown).hint_text(muted("Picasa2 or Picasa3 folder, optional")).desired_width(ui.available_width() - buttons_w).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)).interactive(false));
                if small_button(ui, "Browse", loaded).clicked() {
                    out.browse = true;
                }
                if dir.is_some() && small_button(ui, "Clear", true).on_hover_text("Clear the configured data folder").clicked() {
                    self.update_faces(|c| c.picasa_data_dir = None);
                    self.probe = Probe::Idle;
                }
            });
            ui.add(egui::Label::new(RichText::new("Picasa's own database folder (Picasa2 under AppData\\Local\\Google on Windows, Picasa3 under Library/Application Support/Google on a Mac). Copy it from the old machine; it does not need to be beside the photos. Used by the Picasa import.").size(11.0).color(TEXT_MUTED)).wrap());
            match &self.probe {
                Probe::Checking => status(ui, "Checking\u{2026}", TEXT_MUTED),
                Probe::Done(p) if p.person_names > 0 || p.contacts_names > 0 => status(ui, &format!("db3: {} people; contacts.xml: {} names", p.person_names, p.contacts_names), TEXT_MUTED),
                Probe::Done(_) => status(ui, "Nothing recognised in this folder", ERROR),
                Probe::Failed(e) => status(ui, e, ERROR),
                Probe::Idle => {}
            }
        });

        field(ui, "Picasa saw this library at", |ui| {
            // Kept apart from the config while typing: a save per keystroke would let a slow reply overwrite newer typing.
            let saved = self.faces.as_ref().map(|c| c.picasa_path_prefix.clone());
            if self.prefix_for != saved {
                self.prefix_draft = saved.clone().flatten().unwrap_or_default();
                self.prefix_for = saved.clone();
            }
            let resp = ui.add_enabled(loaded, egui::TextEdit::singleline(&mut self.prefix_draft).hint_text(muted("C:\\Users\\you\\Pictures, optional")).desired_width(ui.available_width()).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)));
            if resp.lost_focus() {
                let next = Some(self.prefix_draft.trim().to_owned()).filter(|s| !s.is_empty());
                if loaded && next != saved.flatten() {
                    self.update_faces(|c| c.picasa_path_prefix = next);
                }
            }
            let prefix_hint = if cfg!(windows) { " Left empty it defaults to the library folder itself." } else { "" };
            ui.add(egui::Label::new(RichText::new(format!("Where the old machine kept the folder you import (its path as Picasa recorded it). With this and the data folder set, the Picasa import also reads the faces Picasa's database holds for each photo.{prefix_hint}")).size(11.0).color(TEXT_MUTED)).wrap());
        });
        if let Some(e) = &self.faces_error {
            status(ui, e, ERROR);
        }
        let running = matches!(self.recluster, Recluster::Running);
        let pass_running = matches!(&self.status, Some(Ok(s)) if s.running);
        let text = if running { "Re-clustering\u{2026}" } else { "Re-cluster unnamed faces" };
        if let Some(0) = actions(ui, &[btn(text, false, !running && !pass_running)]) {
            self.recluster = Recluster::Running;
            self.run(|env| Msg::Recluster(api::faces::recluster_unnamed(&env.state, &env.emitter)));
        }
        match &self.recluster {
            Recluster::Done(r) => status(ui, &format!("Reassigned {} faces, {} people before, {} after", r.reassigned, r.people_before, r.people_after), SUCCESS),
            Recluster::Failed(e) => status(ui, e, ERROR),
            _ => {}
        }
        match &self.status {
            Some(Ok(s)) => status(ui, &format!("{} / {} photos, {} faces, {} people", s.scanned, s.total, s.faces, s.people), TEXT_MUTED),
            Some(Err(e)) => status(ui, e, TEXT_MUTED),
            None => status(ui, "Loading status\u{2026}", TEXT_MUTED),
        }
    }

    // ── Places ──────────────────────────────────────────────────────────────

    fn places_section(&mut self, ui: &mut egui::Ui) {
        title(ui, "Places");
        let loaded = self.places.is_some();
        let mut online = self.places.as_ref().is_some_and(|c| c.online_tiles);
        if ui.add_enabled(loaded, egui::Checkbox::new(&mut online, RichText::new("Enable online map tiles (OpenStreetMap)").size(12.0).color(TEXT))).changed() {
            if let Some(cfg) = self.places.clone() {
                self.save_places(PlacesConfig { online_tiles: online, ..cfg });
            }
        }
        ui.add(egui::Label::new(RichText::new("Off by default: tiles are fetched by qicasa, and each one reveals an area you are viewing.").size(11.0).color(TEXT_MUTED)).wrap());
        ui.add_space(6.0);
        for (i, name) in ["Tile URL template", "Attribution", "Nominatim endpoint"].into_iter().enumerate() {
            field(ui, name, |ui| {
                ui.add_enabled(loaded, egui::TextEdit::singleline(&mut self.draft[i]).desired_width(ui.available_width()).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)));
            });
        }
        let dirty = self.places.as_ref().is_some_and(|c| [&c.tile_url, &c.attribution, &c.nominatim_url].iter().zip(&self.draft).any(|(a, b)| *a != b));
        let mb = self.cache.as_ref().map_or(0.0, |c| c.bytes as f64 / (1024.0 * 1024.0));
        let clear = format!("Clear tile cache ({mb:.1} MB)");
        let has_files = self.cache.as_ref().is_some_and(|c| c.files > 0);
        match actions(ui, &[btn("Save", false, dirty), btn(&clear, false, has_files)]) {
            Some(0) => {
                if let Some(cfg) = self.places.clone() {
                    let [tile_url, attribution, nominatim_url] = self.draft.clone();
                    self.save_places(PlacesConfig { tile_url, attribution, nominatim_url, ..cfg });
                }
            }
            Some(_) => self.run(|env| Msg::CacheCleared(api::places::clear_tile_cache(&env.state))),
            None => {}
        }
        if let Some(e) = &self.places_error {
            status(ui, e, ERROR);
        }
    }
}

// ── Pieces ──────────────────────────────────────────────────────────────────

/// The Videos section's ffmpeg line: what is installed, and what it cannot
/// decode of what phones record (H.264, and HEVC on iPhones).
fn tools_line(t: &Tools) -> (String, egui::Color32) {
    match (&t.ffmpeg, t.ffprobe) {
        (None, _) => ("ffmpeg is not installed. Install it to see video thumbnails and lengths.".to_owned(), WARNING),
        (Some(_), false) => ("ffprobe is not installed (it usually comes with ffmpeg). Videos will have no date or length.".to_owned(), WARNING),
        (Some(v), true) => {
            let missing: Vec<&str> = [(t.h264, "H.264"), (t.hevc, "HEVC")].into_iter().filter(|(ok, _)| !ok).map(|(_, n)| n).collect();
            if missing.is_empty() {
                (format!("ffmpeg {v}: decodes H.264 and HEVC."), TEXT_MUTED)
            } else {
                (format!("ffmpeg {v} cannot decode {}. Videos in that format get no thumbnail; a full ffmpeg build fixes this.", missing.join(" or ")), WARNING)
            }
        }
    }
}

/// Test runs set `QICASA_NO_KEYRING=1` so nothing reaches the system keyring (a read can
/// activate a secret service and raise an unlock prompt). Settings then shows "no key stored".
fn no_keyring() -> bool {
    std::env::var_os("QICASA_NO_KEYRING").is_some_and(|v| v != "0" && !v.is_empty())
}

/// A placeholder in muted text colour.
fn muted(text: &str) -> RichText {
    RichText::new(text).color(TEXT_MUTED)
}

/// Settings section title: 12 px, secondary colour, bold.
fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).strong().color(TEXT_DIM));
    ui.add_space(4.0);
}

/// The line between two settings sections is their padding; a rule makes it visible here.
fn section_gap(ui: &mut egui::Ui) {
    ui.add_space(8.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, BORDER));
    ui.add_space(8.0);
}

/// Settings field: a muted label over its input, 10 px below.
fn field(ui: &mut egui::Ui, name: &str, body: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(2.0);
    label(ui, name);
    body(ui);
    ui.add_space(6.0);
}

/// Settings status: 11 px lines under a section.
fn status(ui: &mut egui::Ui, text: &str, colour: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(text).size(11.0).color(colour)).wrap());
}

/// A single-line text input, 12 px, with a muted hint.
fn input(ui: &mut egui::Ui, text: &mut String, hint: &str, enabled: bool, password: bool) -> egui::Response {
    ui.add_enabled(enabled, egui::TextEdit::singleline(text).hint_text(muted(hint)).password(password).desired_width(ui.available_width()).margin(egui::Margin::symmetric(8, 5)).font(egui::FontId::proportional(12.0)))
}

/// Settings key clear button: a small outlined button beside an input.
fn small_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(RichText::new(text).size(11.0).color(TEXT_MUTED)).fill(egui::Color32::TRANSPARENT).stroke(Stroke::new(1.0, BORDER)).min_size(Vec2::new(0.0, 24.0)))
}

/// A labelled slider; the new value once it is released (or changed without a drag).
fn threshold(ui: &mut egui::Ui, text: &str, value: f32, range: std::ops::RangeInclusive<f32>, enabled: bool, hint: Option<&str>) -> Option<f32> {
    label(ui, text);
    let mut v = value;
    ui.spacing_mut().slider_width = ui.available_width();
    let resp = ui.add_enabled(enabled, egui::Slider::new(&mut v, range).step_by(0.01).show_value(false));
    if let Some(h) = hint {
        ui.add(egui::Label::new(RichText::new(h).size(11.0).color(TEXT_MUTED)));
    }
    ui.add_space(6.0);
    let done = resp.drag_stopped() || (resp.changed() && !resp.dragged());
    done.then_some(v)
}
