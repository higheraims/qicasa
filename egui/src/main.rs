#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! egui app for qicasa, built on qicasa-core.
//!
//! Opens the library through `AppState`, so it scans, watches and writes. A
//! lock file in the data directory keeps a second copy from using one library
//! at the same time.
//! Every folder is shown in one scroll, the way Picasa's library did. Thumbnails
//! come from the cache; the ones that do not exist yet are requested from core
//! and appear when it reports the folder changed.
//!
//! Run from the repo root:  cargo run -p qicasa --release
//! QICASA_DATA_DIR / QICASA_CACHE_DIR override where the library is looked for.
//! QICASA_EGUI_BENCH=scroll scrolls the whole grid top to bottom once the library
//! is listed, prints frame-time percentiles to stderr, then closes the window.
//! QICASA_EGUI_BENCH_SPEED sets the scroll speed in screens per second (default 3).
//! QICASA_EGUI_SMOKE runs scripted clicks and keys, see smoke.rs.
//! QICASA_EGUI_PICK_DIR answers the folder picker (Add Folder, the Picasa data folder) without a dialog, for smoke runs.
//! QICASA_EGUI_DEBUG=1 adds the prototype's timing figures to the status bar.
//! View settings (folder view, sort, thumbnail size, ...) are kept in egui-ui.json in the data directory.

mod albums;
mod app;
mod bench;
mod chrome;
mod commands;
mod dates;
mod dialogs;
mod export;
mod fatal;
mod grid;
mod immich;
mod imports;
mod library;
mod manager;
mod menu_keys;
mod menu_ui;
mod modal;
mod ops;
mod order;
mod people;
mod photo_dialogs;
mod picker;
mod places;
mod restore;
mod reveal;
mod search;
mod selection;
mod settings;
mod single;
mod sheet_dialog;
mod sidebar;
mod smoke;
mod status;
mod style;
mod tags_panel;
mod thumbs;
mod tray;
mod tree;
mod uistate;
mod update_check;
mod viewer;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use qicasa_core::AppState;

/// Window app_id. The compositor pairs the window with the desktop file of the same
/// basename (`packaging/net.higheraims.qicasa.desktop`), and takes the icon from it.
const APP_ID: &str = "net.higheraims.qicasa";

/// The 256 px qicasa icon, also what the desktop file's icon is installed from.
pub(crate) const ICON_PNG: &[u8] = include_bytes!("../../icons/128x128@2x.png");

/// The data and cache folders are named after this (the same names earlier versions used).
#[cfg(unix)]
const APP_IDENTIFIER: &str = "net.higheraims.qicasa";

fn main() {
    fatal::install_panic_hook();
    let (data_dir, cache_dir) = match library_dirs() {
        Some(d) => d,
        None => fatal::exit("Cannot find the library folder: set QICASA_DATA_DIR and QICASA_CACHE_DIR."),
    };
    // A running instance of this app takes over: ask it to raise its window and leave.
    if single::notify_running(&data_dir) {
        return;
    }
    let state = match AppState::open(&data_dir, &cache_dir) {
        Ok(state) => Arc::new(state),
        Err(e) => fatal::exit(&format!("Cannot open the library: {e}")),
    };

    let options = |renderer: eframe::Renderer| eframe::NativeOptions {
        renderer,
        viewport: egui::ViewportBuilder::default()
            .with_title("qicasa")
            .with_app_id(APP_ID)
            .with_icon(eframe::icon_data::from_png_bytes(ICON_PNG).expect("the bundled icon is a valid PNG"))
            .with_decorations(false)
            .with_inner_size([1400.0, 900.0]),
        ..Default::default()
    };
    let creator = || -> eframe::AppCreator<'static> {
        let (state, data_dir, cache_dir) = (state.clone(), data_dir.clone(), cache_dir.clone());
        Box::new(move |cc| {
            let raise = single::listen(&data_dir, cc.egui_ctx.clone());
            let mut app = app::App::new(&cc.egui_ctx, state, data_dir, cache_dir);
            app.raise_on(raise);
            Ok(Box::new(app))
        })
    };
    let result = eframe::run_native("qicasa", options(eframe::Renderer::Glow), creator());
    // No usable OpenGL (2.0 or newer): virtual machines without 3D acceleration only
    // have Windows' OpenGL 1.1. Direct3D 12 works everywhere, in software if need be.
    // eframe keeps its event loop, so a second window can be opened in this process.
    #[cfg(windows)]
    let result = match result {
        Err(e @ (eframe::Error::Glutin(_) | eframe::Error::NoGlutinConfigs(..) | eframe::Error::OpenGL(_))) => {
            eprintln!("OpenGL failed ({e}); trying Direct3D");
            eframe::run_native("qicasa", options(eframe::Renderer::Wgpu), creator())
        }
        other => other,
    };
    if let Err(e) = result {
        fatal::exit(&format!("Cannot open the window: {e}"));
    }
}

/// The platform's per-app data and cache folders: `APP_IDENTIFIER` under the XDG
/// directories, under `~/Library/Application Support` (data) and `~/Library/Caches`
/// (cache) on macOS, or `qicasa` under `%APPDATA%` (data) and `%LOCALAPPDATA%` (cache)
/// on Windows.
fn library_dirs() -> Option<(PathBuf, PathBuf)> {
    #[cfg(windows)]
    let (default_data, default_cache) = {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute()).map(|p| p.join("qicasa"));
        (var("APPDATA"), var("LOCALAPPDATA"))
    };
    #[cfg(target_os = "macos")]
    let (default_data, default_cache) = {
        let library = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library"));
        let under = |dir: &str| library.as_ref().map(|l| l.join(dir).join(APP_IDENTIFIER));
        (under("Application Support"), under("Caches"))
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let (default_data, default_cache) = {
        let xdg = |var: &str, fallback: &str| -> Option<PathBuf> {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
                .map(|base| base.join(APP_IDENTIFIER))
        };
        (xdg("XDG_DATA_HOME", ".local/share"), xdg("XDG_CACHE_HOME", ".cache"))
    };
    let data = std::env::var_os("QICASA_DATA_DIR").map(PathBuf::from).or(default_data)?;
    let cache = std::env::var_os("QICASA_CACHE_DIR").map(PathBuf::from).or(default_cache)?;
    Some((data, cache))
}
