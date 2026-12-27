//! Help > Check for Updates: asks core to look up the latest GitHub release when the dialog
//! opens, and says what it found. A newer release gets a button to its download page.

use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Id, RichText};
use qicasa_core::updates::{self, Check};

use crate::modal::{self, Button, Outcome, Spec};
use crate::style::*;

pub struct UpdateCheck {
    rx: Receiver<Result<Check, String>>,
    result: Option<Result<Check, String>>,
}

const CLOSE: [Button; 1] = [Button { label: "Close", primary: false }];
const DOWNLOAD: [Button; 2] = [Button { label: "Open Download Page", primary: true }, Button { label: "Close", primary: false }];

impl UpdateCheck {
    /// Start the check on a thread of its own; the dialog says "Checking" until it answers.
    pub fn start(ctx: &egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::places::tiles::block_on(updates::check()));
            ctx.request_repaint();
        });
        Self { rx, result: None }
    }

    /// Draw the dialog for this frame. False once it is closed.
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        if self.result.is_none() {
            self.result = self.rx.try_recv().ok();
        }
        let current = updates::CURRENT_VERSION;
        let (buttons, enter): (&[Button], _) = match &self.result {
            Some(Ok(Check::Newer(_))) => (&DOWNLOAD, Some(0)),
            _ => (&CLOSE, Some(0)),
        };
        let spec = Spec { title: "Check for updates", width: 360.0, buttons, enter };
        let outcome = modal::show(ctx, Id::unique("update-check"), &spec, |ui| {
            let line = |ui: &mut egui::Ui, text: String, color| ui.label(RichText::new(text).size(12.0).color(color));
            match &self.result {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        line(ui, "Asking GitHub for the latest release".to_owned(), TEXT);
                    });
                }
                Some(Ok(Check::Newer(r))) => {
                    line(ui, format!("qicasa {} is available.", r.version), TEXT);
                    line(ui, format!("You have {current}."), TEXT_DIM);
                }
                Some(Ok(Check::Current(r))) if r.version == current => {
                    line(ui, format!("qicasa {current} is the latest version."), TEXT);
                }
                Some(Ok(Check::Current(r))) => {
                    line(ui, format!("This is qicasa {current}, newer than the latest release ({}).", r.version), TEXT);
                }
                Some(Err(e)) => {
                    line(ui, "Could not check for updates.".to_owned(), TEXT);
                    let mut chars = e.chars();
                    let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
                    line(ui, format!("{first}{}.", chars.as_str()), TEXT_DIM);
                }
            }
        });
        match outcome {
            Outcome::Open => true,
            Outcome::Button(0) => {
                if let Some(Ok(Check::Newer(r))) = &self.result {
                    ctx.open_url(egui::OpenUrl::new_tab(&r.page_url));
                }
                false
            }
            _ => false,
        }
    }
}
