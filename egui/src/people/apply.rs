//! What the user's actions do: each is a core call on a background thread (`ops::spawn_core`),
//! and the people refresh that follows re-reads whatever is on screen.

use qicasa_core::api;
use qicasa_core::faces::db::FaceRow;

use super::ops::spawn_core;
use super::picker::Picker;
use super::{Ev, OpenReady, PeoplePage, Reply};
use crate::library::Library;

impl PeoplePage {
    pub(super) fn apply(&mut self, ev: Ev, lib: &mut Library) {
        match ev {
            Ev::Open { face, siblings, cluster } => self.open_face(face, siblings, cluster),
            Ev::Confirm(ids) => {
                if !ids.is_empty() {
                    spawn_core(lib, move |s, _| api::faces::confirm_faces(s, ids), |_| {});
                }
            }
            Ev::Ignore(ids) => spawn_core(lib, move |s, _| api::faces::ignore_faces(s, ids), |_| {}),
            Ev::IgnoreCluster(id) => {
                // "Ignore all" covers the whole cluster, not just the preview tiles.
                spawn_core(
                    lib,
                    move |s, _| {
                        let all = api::faces::person_faces(s, id)?;
                        if all.is_empty() {
                            return Ok(());
                        }
                        api::faces::ignore_faces(s, all.into_iter().map(|f| f.id).collect())
                    },
                    |_| {},
                );
            }
            Ev::IgnoreFocused(ids) => {
                let tx = self.tx.clone();
                spawn_core(
                    lib,
                    move |s, _| api::faces::ignore_faces(s, ids),
                    move |r| {
                        if r.is_ok() {
                            let _ = tx.send(Reply::CloseFocus);
                        }
                    },
                );
            }
            Ev::Move { face, to } => spawn_core(lib, move |s, _| api::faces::move_face(s, face, to), |_| {}),
            Ev::PickMove { face, at, exclude } => self.picker = Some(Picker::new(face, at, exclude)),
            Ev::Name { cluster, name, close_focus } => {
                let tx = self.tx.clone();
                spawn_core(
                    lib,
                    move |s, _| api::faces::name_person(s, cluster, name).map(|_| ()),
                    move |r| {
                        // The cluster is somebody now, so a focused view of it has nothing to show.
                        if close_focus && r.is_ok() {
                            let _ = tx.send(Reply::CloseFocus);
                        }
                    },
                );
            }
            Ev::Focus(id) => {
                self.focus = Some(id);
                self.focus_faces.select(id);
            }
            Ev::Back => {
                self.focus = None;
                self.focus_faces.clear();
            }
            Ev::Decide { accept, cluster, person } => {
                self.busy.insert(cluster);
                let tx = self.tx.clone();
                spawn_core(
                    lib,
                    move |s, e| {
                        if accept {
                            api::faces::accept_suggestion(s, e, cluster, person).map(|_| ())
                        } else {
                            api::faces::reject_suggestion(s, e, cluster, person)
                        }
                    },
                    move |r| {
                        let _ = tx.send(Reply::Decided { cluster, ok: r.is_ok() });
                    },
                );
            }
            Ev::Rename(id, name) => super::ops::rename(lib, id, name),
        }
    }

    /// Resolve a face's photo and the photos of its siblings, then hand them to the viewer.
    /// The clicked face's photo is hashed on the spot when it has no hash yet;
    /// a face whose photo is gone says so rather than doing nothing.
    fn open_face(&mut self, face: FaceRow, siblings: Vec<i64>, cluster: Option<i64>) {
        let (state, tx, ctx) = (self.state.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            // A cluster's strip opens with the whole cluster to step through, not just the preview.
            let ids = match cluster.map(|c| api::faces::person_faces(&state, c)) {
                Some(Ok(all)) if all.iter().any(|f| f.id == face.id) => all.into_iter().map(|f| f.id).collect(),
                _ => siblings,
            };
            let result = api::faces::face_files(&state, ids, Some(face.id)).and_then(|rows| match rows.iter().position(|r| r.hash.as_deref() == Some(face.hash.as_str())) {
                Some(index) => Ok(OpenReady { rows, index, face_id: face.id }),
                None => Err("This face's photo is not in the library any more: it was moved or deleted.".to_owned()),
            });
            let _ = tx.send(Reply::Open(result));
            ctx.request_repaint();
        });
        self.notice = None;
    }
}
