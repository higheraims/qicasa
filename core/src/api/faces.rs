//! Faces-area operations: people, clusters, suggestions, manual faces, the
//! face-pass settings and the XMP face-region import. Distinct from the
//! `crate::faces` engine module these call into.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::db::Db;
use crate::faces::db::{ClusterKind, FaceRow, FacesStatus, PersonRow, RawFaceRow, UnnamedSummary};
use crate::scanner::ScanEmitter;
use crate::state::AppState;
use crate::types::FileRow;
use crate::{ensure_file_hash, scanner, sidecar, thumbnails};

/// Resolves each raw face row's `hash -> file_id` against the main library
/// DB. `faces/db.rs` knows nothing about that DB (it's keyed by content
/// hash so it survives a schema bump or a rename); this is the join the
/// commands below need. `file_id` is `None` when the hash no longer matches
/// any file (moved out of every root, or deleted). Hash lookups are cached
/// per call since `file_faces` resolves many rows sharing one hash.
fn resolve_face_rows(db: &Db, raws: Vec<RawFaceRow>) -> Vec<FaceRow> {
    let mut cache: HashMap<String, Option<i64>> = HashMap::new();
    raws.into_iter()
        .map(|raw| {
            let file_id = *cache
                .entry(raw.hash.clone())
                .or_insert_with(|| db.find_file_by_hash(raw.hash.clone()).ok().flatten().map(|f| f.id));
            FaceRow::from_raw(raw, file_id)
        })
        .collect()
}

/// Named people only, alphabetical. It replaced a `list_people` command that
/// also returned every unnamed cluster; the unnamed half is now counted by
/// `unnamed_summary` and paged by `unnamed_clusters`.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn list_named_people(state: &AppState) -> Result<Vec<PersonRow>, String> {
    let mut people = state.faces.faces_db.list_named_people().map_err(|e| e.to_string())?;
    // How many queue suggestions each person has, for the sidebar badge and
    // the person page's Suggestions button.
    let ranked = state.faces.suggestions(crate::faces::suggest::current_suggest_threshold()).map_err(|e| e.to_string())?;
    let mut queued: HashMap<i64, i64> = HashMap::new();
    for s in ranked {
        *queued.entry(s.person_id).or_insert(0) += 1;
    }
    for p in &mut people {
        p.queued_count = queued.get(&p.id).copied().unwrap_or(0);
    }
    Ok(people)
}

/// Face, multi-face cluster and single-face cluster totals for the unnamed
/// set.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn unnamed_summary(state: &AppState) -> Result<UnnamedSummary, String> {
    state.faces.faces_db.unnamed_summary().map_err(|e| e.to_string())
}

/// One unnamed cluster and its preview faces, as returned by `unnamed_clusters`.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterPreviewRow {
    pub id: i64,
    pub face_count: i64,
    pub faces: Vec<FaceRow>,
}

/// One page of unnamed clusters with up to `faces_per_cluster` preview faces
/// each, in two queries total. `kind` is `"multi"` (two or more faces) or
/// `"single"`; clusters come biggest first.
///
/// `file_id` is left `None` on every face. Resolving it costs one
/// `find_file_by_hash` per distinct hash, about 34,000 queries for a full
/// page, and the UI only needs it when a tile is opened; see `face_files`.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn unnamed_clusters(
    state: &AppState,
    kind: String,
    offset: i64,
    limit: i64,
    faces_per_cluster: i64,
) -> Result<Vec<ClusterPreviewRow>, String> {
    let kind = match kind.as_str() {
        "multi" => ClusterKind::Multi,
        "single" => ClusterKind::Single,
        other => return Err(format!("unknown cluster kind {other:?}, expected \"multi\" or \"single\"")),
    };
    let clusters = state
        .faces
        .faces_db
        .unnamed_clusters(kind, offset, limit, faces_per_cluster)
        .map_err(|e| e.to_string())?;
    Ok(clusters
        .into_iter()
        .map(|c| ClusterPreviewRow {
            id: c.id,
            face_count: c.face_count,
            faces: c.faces.into_iter().map(|raw| FaceRow::from_raw(raw, None)).collect(),
        })
        .collect())
}

/// Faces belonging to one person, score desc, for the People view.
///
/// `file_id` is `None` on every row: the grid resolves the whole set in one
/// go through `face_files` when a tile is opened, instead of one query per
/// distinct hash on every view.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn person_faces(state: &AppState, person_id: i64) -> Result<Vec<FaceRow>, String> {
    let raws = state.faces.faces_db.person_faces(person_id).map_err(|e| e.to_string())?;
    Ok(raws.into_iter().map(|raw| FaceRow::from_raw(raw, None)).collect())
}

/// The photos behind an ordered list of faces: one row per distinct photo,
/// still in the order the faces were given.
///
/// This is what lets the Viewer's arrows walk a People grid. The grid hands
/// over every face it is showing and gets back a navigation list, so opening
/// a tile behaves like opening a thumbnail in a folder or an album. Faces
/// whose hash no longer matches a file are dropped, and several faces in one
/// photo collapse to a single row, so the answer is often shorter than
/// `face_ids`.
///
/// Two bulk queries, not one per tile: the largest person in the test library
/// has 5,505 faces, and resolving hash -> file one at a time is exactly what
/// the list endpoints avoid.
///
/// A photo whose file row has no hash yet is resolved two ways. The clicked
/// face, `open_face_id`, must open: its `face_scans.last_path` hint finds the
/// file row, which is hashed on the spot and kept if the hash matches. Every
/// other unresolved photo is handed to the live pass queue instead of hashed
/// here, since a person can have thousands of faces and the viewer is waiting
/// on this call.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn face_files(
    state: &AppState,
    face_ids: Vec<i64>,
    open_face_id: Option<i64>,
) -> Result<Vec<FileRow>, String> {
    let hashes = state.faces.faces_db.face_hashes(&face_ids).map_err(|e| e.to_string())?;

    // Tile order, each hash once: two faces of the same person in one photo
    // must not become two stops in the viewer.
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for id in &face_ids {
        if let Some(hash) = hashes.get(id) {
            if seen.insert(hash.as_str()) {
                ordered.push(hash.clone());
            }
        }
    }

    let mut rows = state.db.files_by_hashes(&ordered).map_err(|e| e.to_string())?;

    let open_hash = open_face_id.and_then(|id| hashes.get(&id)).filter(|h| !rows.contains_key(*h));
    if let Some(hash) = open_hash {
        match open_unhashed_photo(state, hash) {
            Ok(row) => {
                rows.insert(hash.clone(), row);
            }
            Err(why) => eprintln!("[faces] cannot open a photo for a face tile: {why}"),
        }
    }

    let unresolved: Vec<String> = ordered.iter().filter(|h| !rows.contains_key(*h)).cloned().collect();
    prioritise_hashes(state, &unresolved);

    Ok(ordered.iter().filter_map(|hash| rows.remove(hash)).collect())
}

/// Locates the file behind `hash` from its `face_scans.last_path` hint,
/// hashes it if needed, and returns its row when the hash matches. The hint
/// is not identity, so a file that changed since the scan is refused.
fn open_unhashed_photo(state: &AppState, hash: &str) -> Result<FileRow, String> {
    let hints = state.faces.faces_db.scan_paths(&[hash.to_string()]).map_err(|e| e.to_string())?;
    let path = hints.get(hash).ok_or("no path hint for the hash")?;
    let file_id = state
        .db
        .file_id_by_path(path)
        .map_err(|e| e.to_string())?
        .ok_or("the hinted path has no file row")?;
    let found = scanner::ensure_hash(&state.db, file_id).map_err(|e| format!("{e:?}"))?;
    if found != hash {
        return Err("the file at the hinted path no longer matches the hash".to_string());
    }
    let mut rows = state.db.files_by_ids(&[file_id]).map_err(|e| e.to_string())?;
    rows.remove(&file_id).ok_or_else(|| "the file row is not visible".to_string())
}

/// Hands the files behind `hashes` to the live face pass, front of its
/// queue, via the `last_path` hints. Best effort: a hash with no hint or no
/// file row is skipped, and with no pass running nothing happens.
fn prioritise_hashes(state: &AppState, hashes: &[String]) -> usize {
    if hashes.is_empty() {
        return 0;
    }
    let run = || -> Result<usize, String> {
        let hints = state.faces.faces_db.scan_paths(hashes).map_err(|e| e.to_string())?;
        let mut file_ids: Vec<i64> = Vec::new();
        for hash in hashes {
            if let Some(path) = hints.get(hash) {
                if let Some(id) = state.db.file_id_by_path(path).map_err(|e| e.to_string())? {
                    file_ids.push(id);
                }
            }
        }
        let candidates = state.db.face_candidates_by_ids(&file_ids).map_err(|e| e.to_string())?;
        Ok(state.faces.prioritise(candidates))
    };
    run().unwrap_or_else(|e| {
        eprintln!("[faces] prioritise error: {e}");
        0
    })
}

/// Moves the photos behind the faces on screen to the front of the face pass,
/// skipping any that already resolve to a hashed file. Returns how many were
/// moved; 0 when no pass is live.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn faces_prioritise(state: &AppState, face_ids: Vec<i64>) -> Result<usize, String> {
    let hashes = state.faces.faces_db.face_hashes(&face_ids).map_err(|e| e.to_string())?;
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for id in &face_ids {
        if let Some(hash) = hashes.get(id) {
            if seen.insert(hash.as_str()) {
                ordered.push(hash.clone());
            }
        }
    }
    let resolved = state.db.files_by_hashes(&ordered).map_err(|e| e.to_string())?;
    ordered.retain(|h| !resolved.contains_key(h));
    Ok(prioritise_hashes(state, &ordered))
}

/// Adds a face the user drew by hand: `rect` is normalised to the oriented
/// image like every other rect, and the face is a real, confirmed row with
/// `name`'s person but no detection behind it. The photo is decoded the way
/// the pass does and embedded, so the face counts toward the person's
/// centroid; if the engine cannot embed it, the face is kept with a zero
/// embedding. Needs the photo to have been scanned already (the face hangs
/// off its `face_scans` row). Persists the hash to the sidecar, invalidates
/// suggestions and emits `people:changed`.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn add_manual_face<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    rect: [f32; 4],
    name: String,
) -> Result<FaceRow, String> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("a face needs a name".to_string());
    }
    let valid = rect.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)) && rect[0] < rect[2] && rect[1] < rect[3];
    if !valid {
        return Err("rectangle must be normalised with left < right and top < bottom".to_string());
    }
    let row = state
        .db
        .files_by_ids(&[file_id])
        .map_err(|e| e.to_string())?
        .remove(&file_id)
        .ok_or_else(|| "no such file".to_string())?;
    let hash = row.hash.clone().ok_or_else(|| "file has not been hashed yet".to_string())?;
    if !state.faces.faces_db.has_any_scan(&hash).map_err(|e| e.to_string())? {
        return Err("file has not been scanned for faces yet".to_string());
    }
    let meta = state
        .db
        .get_file_meta_for_write(file_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no such file".to_string())?;

    let kps = crate::faces::seed::manual_kps(rect);
    let path = PathBuf::from(&meta.folder_path).join(&meta.name);
    let mut oriented = None;
    let mut embedding = None;
    match crate::faces::seed::decode_oriented(&path, row.orientation) {
        Ok(img) => {
            match crate::faces::engine::Engine::load() {
                Ok(mut engine) => embedding = crate::faces::seed::embed_in(&mut engine, &img, &kps),
                Err(e) => eprintln!("[faces] manual face engine error: {e}"),
            }
            oriented = Some(img);
        }
        Err(e) => eprintln!("[faces] manual face decode error for {}: {e}", path.display()),
    }

    let faces_db = &state.faces.faces_db;
    let person_id = faces_db.find_or_create_person(&name).map_err(|e| e.to_string())?;
    let face_id = faces_db
        .insert_manual_face(&hash, rect, &kps, &embedding.unwrap_or([0f32; 128]), person_id)
        .map_err(|e| e.to_string())?;
    if let Some(img) = &oriented {
        crate::faces::pass::write_face_thumb(img, rect, face_id, &state.cache_dir);
    }
    state.faces.enqueue_persist(hash.clone());
    state.faces.invalidate_suggestions();
    emitter.emit_people_changed();

    let raw = faces_db
        .faces_for_hash(&hash)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|f| f.id == face_id)
        .ok_or_else(|| "face vanished after insert".to_string())?;
    Ok(FaceRow::from_raw(raw, Some(file_id)))
}

/// Faces detected on one file, for the viewer's `FaceOverlay`. Empty if the
/// file has no hash yet or hasn't been reached by the face pass.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn file_faces(state: &AppState, file_id: i64) -> Result<Vec<FaceRow>, String> {
    let hash = match state.db.get_file_meta_for_write(file_id).map_err(|e| e.to_string())? {
        Some(meta) => meta.hash,
        None => return Ok(Vec::new()),
    };
    let Some(hash) = hash else {
        return Ok(Vec::new());
    };
    let raws = state.faces.faces_db.faces_for_hash(&hash).map_err(|e| e.to_string())?;
    Ok(resolve_face_rows(&state.db, raws))
}

/// Renames a person (trimmed; empty is an error), merging into an existing
/// person with the same name (case-insensitive) if one exists. Returns the
/// survivor.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn name_person(state: &AppState, person_id: i64, name: String) -> Result<PersonRow, String> {
    state.faces.name_person(person_id, &name).map_err(|e| e.to_string())
}

/// Repoints one face to `person_id`, or to a freshly-created unnamed person
/// when `person_id` is `None`.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn move_face(state: &AppState, face_id: i64, person_id: Option<i64>) -> Result<(), String> {
    state.faces.move_face(face_id, person_id).map_err(|e| e.to_string())
}

/// Names one face only (the viewer's name box): the face joins the person
/// with that name, or a new one, and its cluster is left alone. Emits
/// `people:changed` because the name may have created a person.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn name_face<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    face_id: i64,
    name: String,
) -> Result<PersonRow, String> {
    let person = state.faces.name_face(face_id, &name).map_err(|e| e.to_string())?;
    emitter.emit_people_changed();
    Ok(person)
}

/// Sets `confirmed = 1` on every listed face ("Confirm all" in the People
/// view).
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn confirm_faces(state: &AppState, face_ids: Vec<i64>) -> Result<(), String> {
    state.faces.confirm_faces(&face_ids).map_err(|e| e.to_string())
}

/// Ignores a set of faces, clearing their person assignment.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn ignore_faces(state: &AppState, face_ids: Vec<i64>) -> Result<(), String> {
    state.faces.ignore_faces(&face_ids).map_err(|e| e.to_string())
}

/// Deletes a person outright: every face goes back to one fresh unnamed,
/// unconfirmed cluster (returned as `person_id`) rather than vanishing, so a
/// mis-click is a rename away from undone. Emits `people:changed` since this
/// changes the sidebar's own person list, not just one person's faces (same
/// event as `recluster_unnamed`).
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn delete_person<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    person_id: i64,
) -> Result<i64, String> {
    let new_person = state.faces.delete_person(person_id).map_err(|e| e.to_string())?;
    emitter.emit_people_changed();
    Ok(new_person)
}

/// Merges `source_id` into `target_id` (sidebar drag-to-merge), returning the
/// survivor. Emits `people:changed` for the same reason `delete_person` does:
/// the person list itself changed.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn merge_people<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    source_id: i64,
    target_id: i64,
) -> Result<PersonRow, String> {
    let survivor = state.faces.merge_people(source_id, target_id).map_err(|e| e.to_string())?;
    emitter.emit_people_changed();
    Ok(survivor)
}

/// How many suggestions the queue currently offers, for the sidebar's
/// "Suggestions (N)" row. Ranks the whole index: cheap next to the build it
/// may trigger, which is cached afterwards.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn suggestion_summary(state: &AppState) -> Result<crate::faces::suggest::SuggestionSummary, String> {
    let ranked = state.faces.suggestions(crate::faces::suggest::current_suggest_threshold()).map_err(|e| e.to_string())?;
    Ok(crate::faces::suggest::SuggestionSummary { total: ranked.len() as i64 })
}

/// How many manual faces the library has, for the sidebar's "Manual faces
/// (N)" review row. Nothing distinguishes a manual face in People or the
/// viewer, which is Picasa's behaviour, so this list is the one place to see
/// what an import or a hand-drawn rectangle produced.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn manual_faces_summary(state: &AppState) -> Result<crate::faces::db::ManualFacesSummary, String> {
    state.faces.faces_db.manual_faces_summary().map_err(|e| e.to_string())
}

/// One page of manual faces, newest first, each with its `file_id`
/// resolved so a row can open the photo. A face whose photo has left the
/// library keeps a null `file_id`, so the page has no holes against the
/// summary's count.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn list_manual_faces(state: &AppState, offset: i64, limit: i64) -> Result<Vec<FaceRow>, String> {
    let raws = state.faces.faces_db.list_manual_faces(offset, limit).map_err(|e| e.to_string())?;
    Ok(resolve_face_rows(&state.db, raws))
}

/// One suggestion as the People page shows it: the cluster with its
/// preview faces, the person it is offered as, and how close they are.
#[derive(Debug, Clone, Serialize)]
pub struct SuggestionRow {
    pub cluster: ClusterPreviewRow,
    pub person: PersonRow,
    pub similarity: f32,
}

/// One page of the suggestion queue, most similar first, with up to
/// `faces_per_cluster` preview faces per cluster -- the same shape and the
/// same two-query cost as `unnamed_clusters`. A cluster the cached index
/// still lists but the DB no longer has (a pass or another window moved it)
/// is skipped rather than shown empty.
///
/// With `person_id`, only the clusters offered as that person, for their own
/// page.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn suggestions(
    state: &AppState,
    offset: i64,
    limit: i64,
    faces_per_cluster: i64,
    person_id: Option<i64>,
) -> Result<Vec<SuggestionRow>, String> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let ranked = state.faces.suggestions(crate::faces::suggest::current_suggest_threshold()).map_err(|e| e.to_string())?;
    let page: Vec<crate::faces::suggest::Suggestion> = ranked
        .into_iter()
        .filter(|s| person_id.is_none_or(|p| s.person_id == p))
        .skip(offset.max(0) as usize)
        .take(limit as usize)
        .collect();
    if page.is_empty() {
        return Ok(Vec::new());
    }
    let people: HashMap<i64, PersonRow> = state
        .faces
        .faces_db
        .list_named_people()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|p| (p.id, p))
        .collect();
    let wanted: Vec<(i64, i64)> = page.iter().map(|s| (s.cluster_id, s.face_count)).collect();
    let previews = state
        .faces
        .faces_db
        .cluster_previews(&wanted, faces_per_cluster)
        .map_err(|e| e.to_string())?;
    Ok(page
        .into_iter()
        .zip(previews)
        .filter(|(_, c)| !c.faces.is_empty())
        .filter_map(|(s, c)| {
            let person = people.get(&s.person_id)?.clone();
            Some(SuggestionRow {
                cluster: ClusterPreviewRow {
                    id: c.id,
                    face_count: c.face_count,
                    faces: c.faces.into_iter().map(|raw| FaceRow::from_raw(raw, None)).collect(),
                },
                person,
                similarity: s.similarity,
            })
        })
        .collect())
}

/// Accepts "cluster `cluster_id` is `person_id`": the faces become confirmed
/// faces of the person and the cluster goes away. Emits `people:changed`, as
/// the person list changed.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn accept_suggestion<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    cluster_id: i64,
    person_id: i64,
) -> Result<PersonRow, String> {
    let person = state.faces.accept_suggestion(cluster_id, person_id).map_err(|e| e.to_string())?;
    emitter.emit_people_changed();
    Ok(person)
}

/// Rejects "cluster `cluster_id` is `person_id`": remembered, so the pair is
/// never offered again. Emits `people:changed` so every open view refetches
/// the queue.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn reject_suggestion<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    cluster_id: i64,
    person_id: i64,
) -> Result<(), String> {
    state.faces.reject_suggestion(cluster_id, person_id).map_err(|e| e.to_string())?;
    emitter.emit_people_changed();
    Ok(())
}

/// Face-pass progress for the status bar ("Finding faces: N / M") and the
/// People sidebar section.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn faces_status(state: &AppState) -> Result<FacesStatus, String> {
    let (scanned, faces, people) =
        state.faces.faces_db.counts(crate::faces::db::MODEL_VER).map_err(|e| e.to_string())?;
    let roots = state.db.list_roots().map_err(|e| e.to_string())?;
    let no_faces = state.faces.no_faces_paths();
    let mut total: i64 = 0;
    for root in roots.iter().filter(|r| r.online) {
        total += state.db.count_face_candidates(root.id, &no_faces).map_err(|e| e.to_string())?;
    }
    Ok(FacesStatus { running: state.faces.is_running(), scanned, total, faces, people })
}

/// Current face-detection options for the settings modal. A missing/corrupt
/// `faces.json` degrades to the documented defaults (enabled, 0.55), same as
/// startup's fallback -- there's no reason for the settings modal to error
/// where startup wouldn't.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn faces_get_config(state: &AppState) -> Result<crate::faces::FacesConfig, String> {
    match crate::faces::load_config(&state.faces_config_path) {
        Ok(c) => Ok(c.unwrap_or_default()),
        Err(e) => {
            eprintln!("[faces] config load error, using defaults: {e}");
            Ok(crate::faces::FacesConfig::default())
        }
    }
}

/// Saves face-detection options. Disabling stops a running pass; enabling
/// starts one for every online root. The join threshold takes effect
/// immediately -- the pass reads it live via
/// `crate::faces::cluster::current_join_threshold`, not this saved copy.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn faces_set_config<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    config: crate::faces::FacesConfig,
) -> Result<crate::faces::FacesConfig, String> {
    crate::faces::save_config(&state.faces_config_path, &config)
        .map_err(|e| format!("writing faces config: {e}"))?;
    crate::faces::cluster::set_join_threshold(config.join_threshold);
    crate::faces::suggest::set_suggest_threshold(config.suggest_threshold);
    state.faces.set_enabled(config.enabled);

    if config.enabled {
        let roots = state.db.list_roots().map_err(|e| e.to_string())?;
        let online: Vec<i64> = roots.iter().filter(|r| r.online).map(|r| r.id).collect();
        if !online.is_empty() {
            crate::faces::pass::start_pass(&state.faces, state.db.clone(), state.cache_dir.clone(), emitter.clone(), online);
        }
    } else {
        state.faces.request_stop();
    }

    Ok(config)
}

/// Re-clusters unnamed faces from scratch against confirmed anchors. Errors
/// while the face pass is running: reclustering rewrites the same `faces.db`
/// rows a live pass's in-memory centroids assume are stable. Reserves the
/// same `running` flag `start_pass` uses (`FacesState::try_reserve`) for its
/// full duration, so a pass that would otherwise start mid-recluster queues
/// instead; the reservation is released (draining anything queued) before
/// this returns, on every path including a DB error.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn recluster_unnamed<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
) -> Result<crate::faces::db::ReclusterResult, String> {
    if !state.faces.try_reserve() {
        return Err("cannot recluster while the face detection pass is running".to_string());
    }
    let threshold = crate::faces::cluster::current_join_threshold();
    let result = state.faces.faces_db.recluster_unnamed(threshold).map_err(|e| e.to_string());
    crate::faces::pass::release(&state.faces, state.db.clone(), state.cache_dir.clone(), emitter.clone());
    let result = result?;
    if result.reassigned > 0 {
        state.faces.invalidate_suggestions();
        emitter.emit_people_changed();
    }
    Ok(result)
}

/// Report returned by [`import_xmp_faces`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct XmpImportReport {
    pub files_scanned: u32,
    pub files_with_regions: u32,
    pub tags_added: u32,
    pub tags_renamed: u32,
    pub faces_seeded: u32,
    pub errors: u32,
}

/// Bytes read up front per candidate before falling back to the whole file:
/// generous enough that the XMP APP1 segment (typically well under 64 KiB)
/// and the SOS marker that ends the header are both inside it for the
/// overwhelming majority of JPEGs, so the fallback read is rare.
const XMP_SWEEP_PREFIX_BYTES: u64 = 512 * 1024;

/// Read at most `limit` bytes from the start of `path`.
fn read_prefix(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(limit.min(file.metadata()?.len()) as usize);
    file.take(limit).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Sweeps every already-indexed JPEG under `root_id` for XMP face regions
/// embedded directly in the file -- Picasa's "store name tags in the photo"
/// setting, a later generation of the same data as a `.picasa.ini` `faces=`
/// line -- merges them into each folder's sidecar, then reseeds `faces.db`
/// from whatever changed. Read-only with respect to the photo files; only
/// sidecars are written.
///
/// Candidates are the same JPEG-only, already-indexed listing the face pass
/// itself queues from (`list_face_candidates`), grouped by folder (the
/// listing is already ordered by folder path, so consecutive rows sharing a
/// `folder_id` group without a second pass). A file's orientation comes
/// from the DB row when known, else its own EXIF header -- the same
/// fallback `picasa::resolve_face_tags_for_file` uses.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn import_xmp_faces<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    root_id: i64,
) -> Result<XmpImportReport, String> {
    let roots = state.db.list_roots().map_err(|e| e.to_string())?;
    if !roots.iter().any(|r| r.id == root_id) {
        return Err(format!("Root {root_id} not found"));
    }

    let mut report = XmpImportReport::default();
    let candidates = state.db.list_face_candidates(root_id, &state.faces.no_faces_paths()).map_err(|e| e.to_string())?;

    let mut i = 0;
    while i < candidates.len() {
        let folder_id = candidates[i].folder_id;
        let folder_path = candidates[i].folder_path.clone();
        let mut j = i;
        while j < candidates.len() && candidates[j].folder_id == folder_id {
            j += 1;
        }
        let group = &candidates[i..j];
        i = j;

        let folder_dir = PathBuf::from(&folder_path);
        let mut folder_touched = false;

        // Held for this folder's whole load-to-save span, same discipline as
        // `picasa::import_root` and the persister.
        let sidecar_lock = sidecar::write_lock();
        let mut sf = match sidecar::load(&folder_dir) {
            Ok(sf) => sf.unwrap_or_else(sidecar::SidecarFile::new),
            Err(e) => {
                eprintln!("[faces] xmp import sidecar load error: {e}");
                report.errors += group.len() as u32;
                continue;
            }
        };

        for candidate in group {
            report.files_scanned += 1;
            let file_path = folder_dir.join(&candidate.name);

            // Only the prefix comes off disk here: XMP sits in an APP1
            // segment near the start of the JPEG, and reading whole files
            // would make the sweep cost the library's full size.
            let prefix = match read_prefix(&file_path, XMP_SWEEP_PREFIX_BYTES) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("[faces] xmp import read error: {e}");
                    report.errors += 1;
                    continue;
                }
            };

            // A prefix that didn't reach SOS before running out might still
            // have XMP further in; the whole file is the only way to know.
            let bytes = match crate::faces::xmp::scan_xmp_packet(&prefix) {
                crate::faces::xmp::XmpScan::Truncated => match std::fs::read(&file_path) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("[faces] xmp import read error: {e}");
                        report.errors += 1;
                        continue;
                    }
                },
                _ => prefix,
            };

            let regions = crate::faces::xmp::regions_from_jpeg(&bytes);
            if regions.is_empty() {
                continue;
            }
            report.files_with_regions += 1;

            let orientation = candidate.orientation.or_else(|| scanner::orientation_of(&bytes, thumbnails::ext_of(&candidate.name)));
            let tags: Vec<sidecar::FaceTag> = regions
                .into_iter()
                .map(|r| sidecar::FaceTag { rect: crate::faces::rotate_rect_raw_to_oriented(r.rect, orientation), name: r.name })
                .collect();

            let entry = sf.files.entry(candidate.name.clone()).or_default();
            // A sidecar entry must carry a hash, same as the Picasa
            // importer's own entries.
            let known = if entry.hash.is_empty() { candidate.hash.clone() } else { Some(entry.hash.clone()) };
            match ensure_file_hash(&state.db, candidate.id, &file_path, known) {
                Ok(hash) => entry.hash = hash,
                Err(e) => {
                    eprintln!("[faces] xmp import hash error: {e}");
                    report.errors += 1;
                    continue;
                }
            }

            let existing = entry.faces.get_or_insert_with(Vec::new);
            let merge = crate::faces::merge_tags_prefer_new(existing, tags);
            report.tags_added += merge.added;
            report.tags_renamed += merge.renamed;
            if merge.added + merge.renamed > 0 {
                folder_touched = true;
            }
        }

        if folder_touched {
            match sidecar::save(&folder_dir, &sf) {
                Ok(()) => emitter.emit_folder_changed(folder_id),
                Err(e) => {
                    eprintln!("[faces] xmp import sidecar save error: {e}");
                    report.errors += 1;
                }
            }
        }
        drop(sidecar_lock);
    }

    let seeded = crate::faces::seed::seed_root(&state.db, &state.faces.faces_db, &state.cache_dir, root_id, &state.faces.no_faces())?;
    report.faces_seeded = (seeded.named + seeded.manual) as u32;
    if seeded.named + seeded.manual > 0 {
        state.faces.invalidate_suggestions();
        emitter.emit_people_changed();
    }

    Ok(report)
}
