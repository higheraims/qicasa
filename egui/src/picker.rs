//! The native folder picker, for Add Folder to qicasa, Settings' Picasa data
//! folder and the Export and Contact Sheet destinations.
//!
//! It goes through the XDG desktop portal (`rfd`'s `xdg-portal` backend), so it works on Wayland and under
//! Flatpak. The portal call is async and runs on a thread of its own with a small
//! tokio runtime, so the UI thread never waits on the dialog; the answer comes
//! back on a channel the app polls each frame.
//!
//! `QICASA_EGUI_PICK_DIR` answers the picker without any dialog, for the smoke
//! runs that cannot drive a portal window.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use eframe::egui;

/// What a pick is for, so the answer reaches the right place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Purpose {
    /// File > Add Folder to qicasa.
    AddFolder,
    /// Settings > Name tags > Picasa data folder.
    PicasaDataDir,
    /// File > Export to Folder, and Export Album: the folder the copies go to.
    ExportDest,
    /// File > Print Contact Sheet: the folder the sheets go to.
    SheetDest,
    /// A remote Immich album's Import buttons: the folder the downloads go to.
    ImmichDest,
}

#[derive(Default)]
pub struct Picker {
    pending: Option<(Purpose, Receiver<Option<PathBuf>>)>,
}

/// `QICASA_EGUI_PICK_DIR`, if it is set to something.
fn override_dir(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    value.filter(|v| !v.is_empty()).map(PathBuf::from)
}

impl Picker {
    /// A dialog is up (or about to answer): a second one is not started.
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Open the picker for `purpose`. Does nothing while one is already open.
    pub fn start(&mut self, ctx: &egui::Context, purpose: Purpose, title: &'static str) {
        if self.busy() {
            return;
        }
        let (tx, rx) = channel();
        self.pending = Some((purpose, rx));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = match override_dir(std::env::var_os("QICASA_EGUI_PICK_DIR")) {
                Some(dir) => Some(dir),
                None => portal_pick(title),
            };
            let _ = tx.send(picked);
            ctx.request_repaint();
        });
    }

    /// The folder chosen since the last call, with what it was chosen for. A cancelled
    /// dialog gives nothing.
    pub fn poll(&mut self) -> Option<(Purpose, PathBuf)> {
        let (purpose, rx) = self.pending.as_ref()?;
        let purpose = *purpose;
        match rx.try_recv() {
            Ok(picked) => {
                self.pending = None;
                picked.map(|p| (purpose, p))
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }
}

/// Ask the portal for a folder; `None` when the user cancels or no portal answers.
fn portal_pick(title: &str) -> Option<PathBuf> {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[egui] folder picker: no runtime: {e}");
            return None;
        }
    };
    let handle = runtime.block_on(rfd::AsyncFileDialog::new().set_title(title).pick_folder());
    handle.map(|h| h.path().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_override_needs_a_value() {
        assert_eq!(override_dir(None), None);
        assert_eq!(override_dir(Some("".into())), None);
        assert_eq!(override_dir(Some("/tmp/x".into())), Some(PathBuf::from("/tmp/x")));
    }

    #[test]
    fn a_pick_comes_back_once_with_its_purpose() {
        let mut p = Picker::default();
        let (tx, rx) = channel();
        p.pending = Some((Purpose::PicasaDataDir, rx));
        assert!(p.busy());
        assert_eq!(p.poll(), None);
        tx.send(Some(PathBuf::from("/tmp/d"))).unwrap();
        assert_eq!(p.poll(), Some((Purpose::PicasaDataDir, PathBuf::from("/tmp/d"))));
        assert!(!p.busy());
        assert_eq!(p.poll(), None);
    }

    #[test]
    fn a_cancelled_dialog_gives_nothing_and_frees_the_picker() {
        let mut p = Picker::default();
        let (tx, rx) = channel();
        p.pending = Some((Purpose::AddFolder, rx));
        tx.send(None).unwrap();
        assert_eq!(p.poll(), None);
        assert!(!p.busy());
    }
}
