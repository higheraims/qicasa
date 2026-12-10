//! `faces.db` -> sidecars: the persister that turns a
//! naming/moving/confirming/ignoring action into the sidecar's durable
//! `faces` tag list. Runs on its own thread, fed by a channel of affected
//! hashes and coalesced for one second, so naming a 500-face cluster is one
//! sidecar write per touched folder, not five hundred.
//!
//! Per batch this resolves every file row sharing each hash from the main
//! library DB, groups the whole batch by folder (a hash can appear in more
//! than one folder -- duplicate content, or the same photo indexed under
//! two roots), loads each touched folder's sidecar once, sets every
//! affected entry's `faces` to that hash's full confirmed-named list (or
//! clears it to `None` if nothing is confirmed-and-named for that hash any
//! more), saves once, and updates `folders.sidecar_mtime` the same way
//! `lib.rs`'s `write_sidecar_field` does, so the scanner never re-reads
//! this as an external sidecar change.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::db::Db;
use crate::sidecar::{self, FaceTag};

use super::db::FacesDb;

/// How long the persister waits after the first hash in a batch before it
/// starts processing, so a burst of mutations becomes one write per folder.
const COALESCE: Duration = Duration::from_secs(1);

/// Spawns the persister thread, returning the sender `FacesState` hands to
/// every mutating command. The thread runs for the life of the app -- there
/// is no shutdown signal, because a sidecar write in flight at exit is no
/// worse than any other write in flight at exit, and this drains a small
/// queue in well under the second it waits to coalesce.
pub fn spawn(db: Db, faces_db: FacesDb) -> mpsc::Sender<String> {
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || run(db, faces_db, rx));
    tx
}

fn run(db: Db, faces_db: FacesDb, rx: mpsc::Receiver<String>) {
    // Ends when the sender half drops (app shutting down).
    while let Ok(first) = rx.recv() {
        let mut batch: HashSet<String> = HashSet::new();
        batch.insert(first);

        let deadline = Instant::now() + COALESCE;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining) {
                Ok(hash) => {
                    batch.insert(hash);
                }
                Err(_) => break, // timeout, or the sender dropped mid-wait
            }
        }

        if let Err(e) = process_batch(&db, &faces_db, &batch) {
            eprintln!("[faces] persister error: {e}");
        }
    }
}

/// Resolves and writes one coalesced batch of hashes: group by folder
/// first, so a folder touched by two different hashes in the same batch
/// gets exactly one load and one save.
pub fn process_batch(db: &Db, faces_db: &FacesDb, batch: &HashSet<String>) -> Result<(), String> {
    let mut tags_by_hash: HashMap<String, Vec<FaceTag>> = HashMap::new();
    // folder_id -> (folder_path, [(name, hash)])
    let mut by_folder: HashMap<i64, (String, Vec<(String, String)>)> = HashMap::new();

    for hash in batch {
        let tags = confirmed_named_tags(faces_db, hash).map_err(|e| e.to_string())?;
        tags_by_hash.insert(hash.clone(), tags);

        for (folder_id, folder_path, name) in db.files_by_hash(hash).map_err(|e| e.to_string())? {
            by_folder.entry(folder_id).or_insert_with(|| (folder_path, Vec::new())).1.push((name, hash.clone()));
        }
    }

    for (folder_id, (folder_path, names)) in by_folder {
        let folder_dir = PathBuf::from(&folder_path);

        {
            // Held for the whole load-modify-save span: `write_sidecar_field`
            // and `picasa::import_root` can touch this same folder while the
            // persister is mid-batch, and without this lock whichever of them
            // saves last would drop the other's change.
            let _sidecar_lock = sidecar::write_lock();
            let mut sf = sidecar::load(&folder_dir)
                .map_err(|e| format!("sidecar load error in {folder_path}: {e}"))?
                .unwrap_or_else(sidecar::SidecarFile::new);

            for (name, hash) in &names {
                let entry = sf.files.entry(name.clone()).or_default();
                entry.hash = hash.clone();
                let tags = tags_by_hash.get(hash).cloned().unwrap_or_default();
                entry.faces = if tags.is_empty() { None } else { Some(tags) };
            }

            sidecar::save(&folder_dir, &sf).map_err(|e| format!("sidecar save error in {folder_path}: {e}"))?;
        }

        let new_mtime = folder_dir
            .join(sidecar::SIDECAR_FILENAME)
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        db.set_folder_sidecar_mtime(folder_id, new_mtime).map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// A hash's full confirmed, named tag list -- what the sidecar's `faces`
/// field should hold ("only confirmed faces of named people are written").
/// Unconfirmed suggestions and unnamed people never reach a sidecar.
fn confirmed_named_tags(faces_db: &FacesDb, hash: &str) -> rusqlite::Result<Vec<FaceTag>> {
    let raws = faces_db.faces_for_hash(hash)?;
    Ok(raws
        .into_iter()
        .filter(|f| f.confirmed)
        .filter_map(|f| f.person_name.map(|name| FaceTag { rect: f.rect, name }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faces::db::{NewFace, MODEL_VER};
    use std::path::Path;
    use std::time::Duration as StdDuration;

    fn embedding(seed: f32) -> [f32; 128] {
        let mut v = [0f32; 128];
        v[0] = seed;
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in v.iter_mut() {
            *x /= norm;
        }
        v
    }

    fn one_face(person_id: i64) -> NewFace {
        NewFace { rect: [0.1, 0.1, 0.5, 0.5], score: 0.9, kps: [[0.2, 0.2]; 5], embedding: embedding(0.5), person_id }
    }

    /// Sets up a folder containing one file (`photo.jpg`, hash `h1`) in a
    /// fresh temp library DB, and returns everything a persister test
    /// needs: the `Db`, the file's folder id, and the folder directory.
    fn fixture(dir: &Path) -> (Db, i64, PathBuf) {
        let db = Db::open(&dir.join("lib.db")).unwrap();
        let root_id = db.add_root(dir, None).unwrap();
        let folder_id = db.upsert_folder(root_id, dir).unwrap();
        db.upsert_files_stat(vec![crate::types::FileStat {
            folder_id,
            name: "photo.jpg".to_string(),
            size: 123,
            mtime: 1,
            kind: crate::types::FileKind::SupportedImage,
        }])
        .unwrap();
        let files = db.list_files(folder_id).unwrap();
        db.set_file_hash(files[0].id, "h1".to_string()).unwrap();
        (db, folder_id, dir.to_path_buf())
    }

    #[test]
    fn process_batch_writes_confirmed_named_tags_into_the_sidecar() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (db, folder_id, folder_dir) = fixture(tmp.path());

        let faces_db = FacesDb::open_in_memory().unwrap();
        let alice = faces_db.find_or_create_person("Alice").unwrap();
        let ids = faces_db.record_scan("h1", MODEL_VER, 100, 100, &[one_face(alice)]).unwrap().face_ids;
        faces_db.set_face_person_confirmed(ids[0], alice).unwrap();

        let batch: HashSet<String> = ["h1".to_string()].into_iter().collect();
        process_batch(&db, &faces_db, &batch).unwrap();

        let sf = sidecar::load(&folder_dir).unwrap().unwrap();
        let entry = &sf.files["photo.jpg"];
        assert_eq!(entry.hash, "h1");
        let tags = entry.faces.as_ref().expect("faces should be written");
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Alice");

        // folders.sidecar_mtime was updated to match the write.
        let folders = db.list_folders().unwrap();
        let folder = folders.iter().find(|f| f.id == folder_id).unwrap();
        assert!(folder.sidecar_mtime.is_some());
    }

    #[test]
    fn process_batch_clears_faces_when_nothing_is_confirmed_and_named() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (db, _folder_id, folder_dir) = fixture(tmp.path());

        // Pre-seed a sidecar with a stale tag, as if an earlier persist run
        // (or a hand edit) had written one.
        let mut sf = sidecar::load(&folder_dir).unwrap().unwrap_or_default();
        sf.files.entry("photo.jpg".to_string()).or_default().faces =
            Some(vec![FaceTag { rect: [0.0, 0.0, 0.1, 0.1], name: "Stale".to_string() }]);
        sf.files.get_mut("photo.jpg").unwrap().hash = "h1".to_string();
        sidecar::save(&folder_dir, &sf).unwrap();

        // faces.db now has nothing confirmed for h1 (an unnamed, unconfirmed
        // suggestion only).
        let faces_db = FacesDb::open_in_memory().unwrap();
        let unnamed = faces_db.create_person().unwrap();
        faces_db.record_scan("h1", MODEL_VER, 100, 100, &[one_face(unnamed)]).unwrap();

        let batch: HashSet<String> = ["h1".to_string()].into_iter().collect();
        process_batch(&db, &faces_db, &batch).unwrap();

        let sf2 = sidecar::load(&folder_dir).unwrap();
        // The entry had only a hash left once faces cleared -- default
        // meta, so `save` drops it and the whole sidecar goes with it.
        assert!(
            sf2.is_none() || !sf2.unwrap().files.contains_key("photo.jpg"),
            "a cleared, otherwise-default entry should not linger"
        );
    }

    #[test]
    fn confirmed_named_tags_excludes_unconfirmed_and_unnamed() {
        let faces_db = FacesDb::open_in_memory().unwrap();
        let named = faces_db.find_or_create_person("Alice").unwrap();
        let unnamed = faces_db.create_person().unwrap();
        let ids = faces_db
            .record_scan("h1", MODEL_VER, 100, 100, &[one_face(named), one_face(named), one_face(unnamed)])
            .unwrap()
            .face_ids;
        // Only the first of Alice's two faces gets confirmed.
        faces_db.set_face_person_confirmed(ids[0], named).unwrap();

        let tags = confirmed_named_tags(&faces_db, "h1").unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Alice");
    }

    /// End-to-end via `FacesState`'s wrapper methods: confirming a face
    /// enqueues its hash, and the persister (started for real, not called
    /// as a bare function) writes the sidecar within the coalesce window.
    #[test]
    fn faces_state_confirm_faces_persists_within_the_coalesce_window() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (db, _folder_id, folder_dir) = fixture(tmp.path());

        let faces_db = FacesDb::open_in_memory().unwrap();
        let alice = faces_db.find_or_create_person("Alice").unwrap();
        let ids = faces_db.record_scan("h1", MODEL_VER, 100, 100, &[one_face(alice)]).unwrap().face_ids;
        // Move (not just confirm) so the face is actually attributed to
        // Alice by name -- confirm_faces alone doesn't set person_id.
        faces_db.set_face_person_confirmed(ids[0], alice).unwrap();

        let state = super::super::pass::FacesState::new(faces_db);
        state.start_persister(db);
        state.confirm_faces(&ids).unwrap();

        let deadline = std::time::Instant::now() + StdDuration::from_secs(5);
        loop {
            if let Ok(Some(sf)) = sidecar::load(&folder_dir) {
                if sf.files.get("photo.jpg").is_some_and(|e| e.has_faces()) {
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "persister did not write within the deadline");
            std::thread::sleep(StdDuration::from_millis(50));
        }
    }
}
