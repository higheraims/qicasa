//! Immich: the sidebar's list of remote albums, the page that browses one, and
//! importing from it.
//!
//! Every call to the server goes through core's async `api::immich` functions, run with
//! `block_on` on a thread of their own, so the UI thread never waits on the network. Answers
//! come back on a channel the app drains each frame.

pub mod page;
pub mod sidebar;

use std::collections::HashSet;
use std::sync::mpsc;
use std::sync::Arc;

use eframe::egui;
use qicasa_core::api;
use qicasa_core::immich::{Album, AssetSummary, ImmichImportReport};
use qicasa_core::AppState;

use crate::places::tiles::block_on;

/// What the sidebar knows about the server: whether it is configured, its
/// albums and the last error, in one value.
#[derive(Clone, Debug, PartialEq)]
pub enum Albums {
    /// The config file has not been read yet. Nothing is shown.
    Unknown,
    /// No server URL is saved: the section is absent.
    Unconfigured,
    /// A URL is saved and the album list has been asked for.
    Loading,
    Ready(Vec<Album>),
    /// The list could not be fetched; the text is what the badge's tooltip shows.
    Failed(String),
}

/// The assets of the album being browsed (`immichAlbumDetail` and `immichAlbumError`).
pub enum Detail {
    Loading,
    Ready(Vec<AssetSummary>),
    /// The fetch failed; the text is shown in place of the grid.
    Failed(String),
}

/// The remote album page: one album, its assets and the click selection over them. The
/// selection is local to the page; a remote asset never joins the local grid's selection.
pub struct OpenAlbum {
    pub id: String,
    pub name: String,
    pub detail: Detail,
    /// The selected asset ids.
    pub selected: HashSet<String>,
    /// What the last import turned up: its counts, or why it could not run. Either clears when
    /// the selection changes or the assets are fetched again.
    pub result: Option<ImmichImportReport>,
    pub import_error: Option<String>,
    /// Which opening this is, so the grid starts at the top for each album.
    token: u64,
}

impl OpenAlbum {
    /// A click on an asset: with Ctrl it toggles, otherwise it becomes the only one selected.
    pub fn click(&mut self, id: &str, additive: bool) {
        self.result = None;
        self.import_error = None;
        if additive {
            if !self.selected.remove(id) {
                self.selected.insert(id.to_owned());
            }
        } else {
            self.selected.clear();
            self.selected.insert(id.to_owned());
        }
    }

    pub fn assets(&self) -> &[AssetSummary] {
        match &self.detail {
            Detail::Ready(a) => a,
            _ => &[],
        }
    }
}

enum Msg {
    /// The config file was read: is a server URL saved?
    Config(u64, bool),
    /// The album list answered.
    Albums(u64, Result<Vec<Album>, String>),
    /// The assets of the album opened as `token` answered.
    Detail(u64, Result<Vec<AssetSummary>, String>),
    /// An import into the library finished: the album it came from and its outcome.
    Imported(String, Result<ImmichImportReport, String>),
}

pub struct Immich {
    state: Arc<AppState>,
    ctx: egui::Context,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    pub albums: Albums,
    /// Requests counter: an answer to an older refresh is dropped.
    gen: u64,
    /// The first refresh has answered, one way or the other (`immichLoaded`).
    pub loaded: bool,
    /// The album the page shows, once one has been opened.
    pub page: Option<OpenAlbum>,
    opened: u64,
    /// An import is running, with its progress: (done, total). `immichImportProgress`.
    pub importing: Option<(usize, usize)>,
    /// A click on an Import button waiting for the app to ask for a folder: the album and the
    /// assets to bring in.
    pub ask: Option<(String, Vec<String>)>,
}

/// `ImportResultLine`: "3 imported, 1 skipped", and ", 2 failed" when any did.
pub fn result_line(r: &ImmichImportReport) -> String {
    let mut parts = vec![format!("{} imported", r.imported), format!("{} skipped", r.skipped)];
    if r.videos_left_out > 0 {
        parts.push(format!("{} {} not imported", r.videos_left_out, if r.videos_left_out == 1 { "video" } else { "videos" }));
    }
    if !r.failed.is_empty() {
        parts.push(format!("{} failed", r.failed.len()));
    }
    parts.join(", ")
}

/// The failures under the counts: "name: error; name: error".
pub fn failures_line(r: &ImmichImportReport) -> Option<String> {
    (!r.failed.is_empty()).then(|| r.failed.iter().map(|f| format!("{}: {}", f.file_name, f.error)).collect::<Vec<_>>().join("; "))
}

/// The albums by name, ignoring case (`localeCompare` with base sensitivity).
pub fn sorted(albums: &[Album]) -> Vec<&Album> {
    let mut v: Vec<&Album> = albums.iter().collect();
    v.sort_by_key(|a| a.album_name.to_lowercase());
    v
}

impl Immich {
    pub fn new(ctx: &egui::Context, state: Arc<AppState>) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut immich = Immich { state, ctx: ctx.clone(), tx, rx, albums: Albums::Unknown, gen: 0, loaded: false, page: None, opened: 0, importing: None, ask: None };
        immich.refresh();
        immich
    }

    /// Read the config and, when a server is set, fetch its album list (`refreshImmichConfig`).
    /// Run at start, when Settings closes and from the offline badge.
    pub fn refresh(&mut self) {
        self.gen += 1;
        let (gen, state, tx, ctx) = (self.gen, Arc::clone(&self.state), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let configured = qicasa_core::immich::load(&state.immich_config_path).ok().flatten().is_some_and(|c| !c.server_url.trim().is_empty());
            let _ = tx.send(Msg::Config(gen, configured));
            ctx.request_repaint();
            if configured {
                let _ = tx.send(Msg::Albums(gen, block_on(api::immich::immich_list_albums(&state))));
                ctx.request_repaint();
            }
        });
    }

    /// Show the album `id` and fetch its assets. A thumbnail that
    /// failed earlier gets another try.
    pub fn open(&mut self, id: String, name: String, tex: &mut crate::thumbs::Textures) {
        tex.retry_remote();
        self.opened += 1;
        let (token, state, tx, ctx, album) = (self.opened, Arc::clone(&self.state), self.tx.clone(), self.ctx.clone(), id.clone());
        std::thread::spawn(move || {
            let result = block_on(api::immich::immich_album_detail(&state, album)).map(|d| d.assets);
            let _ = tx.send(Msg::Detail(token, result));
            ctx.request_repaint();
        });
        self.page = Some(OpenAlbum { id, name, detail: Detail::Loading, selected: HashSet::new(), result: None, import_error: None, token: self.opened });
    }

    /// Apply what the threads have answered.
    pub fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Config(gen, configured) if gen == self.gen => {
                    if !configured {
                        self.albums = Albums::Unconfigured;
                        self.loaded = true;
                    } else if matches!(self.albums, Albums::Unknown | Albums::Unconfigured) {
                        self.albums = Albums::Loading;
                    }
                }
                Msg::Albums(gen, result) if gen == self.gen => {
                    self.albums = match result {
                        Ok(list) => Albums::Ready(list),
                        Err(e) => Albums::Failed(e),
                    };
                    self.loaded = true;
                }
                Msg::Detail(token, result) => {
                    // An answer for an album since replaced by another is dropped. New assets
                    // clear the selection, as in `ImmichAlbumView`.
                    if let Some(page) = self.page.as_mut().filter(|p| p.token == token) {
                        page.selected.clear();
                        page.result = None;
                        page.import_error = None;
                        page.detail = match result {
                            Ok(assets) => Detail::Ready(assets),
                            Err(e) => Detail::Failed(e),
                        };
                    }
                }
                Msg::Imported(album, result) => {
                    self.importing = None;
                    if let Some(page) = self.page.as_mut().filter(|p| p.id == album) {
                        match result {
                            Ok(report) => page.result = Some(report),
                            Err(e) => page.import_error = Some(e),
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Import `asset_ids` of the remote album `album_id` into `dest`, a folder inside a watched
    /// root. Core downloads one at a time and scans the folder afterwards; its progress reaches
    /// the status bar through `set_progress`. A second request while one runs is ignored.
    pub fn start_import(&mut self, lib: &crate::library::Library, album_id: String, asset_ids: Vec<String>, dest: String) {
        if self.importing.is_some() || asset_ids.is_empty() {
            return;
        }
        if let Some(page) = self.page.as_mut().filter(|p| p.id == album_id) {
            page.result = None;
            page.import_error = None;
        }
        self.importing = Some((0, asset_ids.len()));
        let (state, emitter, tx, ctx) = (Arc::clone(&self.state), lib.emitter(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let result = block_on(api::immich::immich_import(&state, &emitter, album_id.clone(), asset_ids, dest));
            let _ = tx.send(Msg::Imported(album_id, result));
            ctx.request_repaint();
        });
    }

    /// Core reported another asset done (`immich:import-progress`).
    pub fn set_progress(&mut self, done: usize, total: usize) {
        if self.importing.is_some() {
            self.importing = Some((done, total));
        }
    }

    /// For the smoke script's summary line.
    pub fn summary(&self) -> String {
        match &self.page {
            None => "immich:none".to_owned(),
            Some(p) => {
                let state = match &p.detail {
                    Detail::Loading => "loading".to_owned(),
                    Detail::Ready(a) => format!("assets={}", a.len()),
                    Detail::Failed(e) => format!("failed={e}"),
                };
                let result = match (&p.result, &p.import_error) {
                    (Some(r), _) => format!(" result={}", result_line(r)),
                    (_, Some(e)) => format!(" import_error={e}"),
                    _ => String::new(),
                };
                format!("immich:{} {state} selected={}{result} importing={:?}", p.name, p.selected.len(), self.importing)
            }
        }
    }

    /// The section is shown once a server URL is saved.
    pub fn configured(&self) -> bool {
        matches!(self.albums, Albums::Loading | Albums::Ready(_) | Albums::Failed(_))
    }

    /// `immichAlbums`: empty until the list has arrived, and while it cannot be had.
    pub fn list(&self) -> &[Album] {
        match &self.albums {
            Albums::Ready(list) => list,
            _ => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: &str, name: &str) -> Album {
        Album { id: id.into(), album_name: name.into(), asset_count: 3, thumbnail_asset_id: None }
    }

    fn open_album() -> OpenAlbum {
        OpenAlbum { id: "a".into(), name: "A".into(), detail: Detail::Loading, selected: HashSet::new(), result: None, import_error: None, token: 1 }
    }

    fn report(imported: usize, skipped: usize, failed: &[(&str, &str)]) -> ImmichImportReport {
        ImmichImportReport {
            imported,
            skipped,
            videos_left_out: 0,
            failed: failed.iter().map(|(f, e)| qicasa_core::immich::ImmichImportFailure { file_name: (*f).into(), error: (*e).into() }).collect(),
        }
    }

    #[test]
    fn the_result_line_counts_and_names_failures_only_when_there_are_some() {
        assert_eq!(result_line(&report(3, 1, &[])), "3 imported, 1 skipped");
        assert_eq!(failures_line(&report(3, 1, &[])), None);
        let r = report(1, 0, &[("a.jpg", "boom"), ("b.jpg", "bang")]);
        assert_eq!(result_line(&r), "1 imported, 0 skipped, 2 failed");
        assert_eq!(failures_line(&r).as_deref(), Some("a.jpg: boom; b.jpg: bang"));
        let r = ImmichImportReport { videos_left_out: 2, ..report(1, 0, &[]) };
        assert_eq!(result_line(&r), "1 imported, 0 skipped, 2 videos not imported");
    }

    #[test]
    fn a_click_clears_the_last_result_and_error() {
        let mut p = open_album();
        p.result = Some(report(1, 0, &[]));
        p.import_error = Some("x".into());
        p.click("a", false);
        assert!(p.result.is_none() && p.import_error.is_none());
    }

    #[test]
    fn a_plain_click_selects_only_that_asset_and_ctrl_toggles() {
        let mut p = open_album();
        p.click("x", false);
        p.click("y", false);
        assert_eq!(p.selected, HashSet::from(["y".to_owned()]));
        p.click("x", true);
        assert_eq!(p.selected.len(), 2);
        p.click("y", true);
        assert_eq!(p.selected, HashSet::from(["x".to_owned()]));
        p.click("z", false);
        assert_eq!(p.selected, HashSet::from(["z".to_owned()]));
    }

    #[test]
    fn albums_sort_by_name_ignoring_case() {
        let list = [album("1", "beach"), album("2", "Archive"), album("3", "Cats")];
        let names: Vec<&str> = sorted(&list).iter().map(|a| a.album_name.as_str()).collect();
        assert_eq!(names, ["Archive", "beach", "Cats"]);
    }
}
