//! Metadata operations: rating, caption, hidden, taken date, tags, location.
//! Each one writes the folder sidecar first and the DB cache second, then
//! announces the change through the emitter. Shared with the edit commands
//! via `write_sidecar_field` and `SidecarField`.

use std::path::PathBuf;

use crate::scanner::ScanEmitter;
use crate::state::AppState;
use crate::types::FileRow;
use crate::{db, edits, ensure_file_hash, rfc3339_to_ms, sidecar};

/// Set the star rating (0–5) for a file, writing through the sidecar first.
///
/// Write path:
///   1. Resolve file → folder + name + hash (DB read pool).
///   2. Ensure hash exists (compute SHA-1 if NULL).
///   3. Read-modify-write `.qicasa.json` atomically.
///   4. Update DB cache (rating + sidecar_mtime) in one transaction.
///
/// Returns `Err` if the sidecar write fails; the DB is NOT updated in that case
/// (canonical failed, cache must not lie).
///
/// Rating 0 + no caption clears the entry and may delete the sidecar file
/// (handled by `sidecar::save`).
pub fn set_rating<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    rating: u8,
) -> Result<FileRow, String> {
    if rating > 5 {
        return Err(format!("rating {rating} out of range 0–5"));
    }
    write_sidecar_field(state, emitter, file_id, SidecarField::Rating(rating))
}

/// Picasa's Hide / unhide for one photo: a sidecar flag, so it survives a DB
/// rebuild; the row leaves every listing until "Hidden Pictures" is on.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_hidden<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    hidden: bool,
) -> Result<FileRow, String> {
    write_sidecar_field(state, emitter, file_id, SidecarField::Hidden(hidden))
}

/// Hide / unhide a selection, one sidecar write per folder.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_hidden_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    hidden: bool,
) -> Result<Vec<FileRow>, String> {
    write_sidecar_field_many(state, emitter, file_ids, BatchField::Hidden(hidden))
}

/// Add tags to a selection, one sidecar write per folder.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn add_tags_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    tags: Vec<String>,
) -> Result<Vec<FileRow>, String> {
    let tags = sidecar::normalize_tags(tags.iter().map(String::as_str));
    if tags.is_empty() {
        return Err("no tags given".to_string());
    }
    write_sidecar_field_many(state, emitter, file_ids, BatchField::AddTags(tags))
}

/// Remove tags from a selection.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn remove_tags_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    tags: Vec<String>,
) -> Result<Vec<FileRow>, String> {
    write_sidecar_field_many(state, emitter, file_ids, BatchField::RemoveTags(tags))
}

/// Picasa's Adjust Date and Time for one photo: a sidecar `taken` that every
/// listing and sort uses instead of the EXIF date. The original file is never
/// touched. `None` returns to the EXIF date.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_taken_at<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    taken: Option<String>,
) -> Result<FileRow, String> {
    let taken = validate_taken(taken)?;
    write_sidecar_field(state, emitter, file_id, SidecarField::Taken(taken))
}

/// One taken date for a whole selection, one sidecar write per folder. A
/// per-photo shift is the UI calling `set_taken_at` with each photo's own new
/// value.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_taken_at_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    taken: Option<String>,
) -> Result<Vec<FileRow>, String> {
    let taken = validate_taken(taken)?;
    write_sidecar_field_many(state, emitter, file_ids, BatchField::Taken(taken))
}

/// Empty clears; anything else must parse as `YYYY-MM-DD HH:MM:SS`.
fn validate_taken(taken: Option<String>) -> Result<Option<String>, String> {
    match taken.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()) {
        None => Ok(None),
        Some(t) => {
            sidecar::datetime_to_ms(&t).ok_or_else(|| format!("date '{t}' must be YYYY-MM-DD HH:MM:SS"))?;
            Ok(Some(t))
        }
    }
}

/// One field applied uniformly across a batch.
///
/// Only the two fields that make sense to set identically on many photos.
/// The edit ops stay per file: each one composes with that photo's own log.
enum BatchField {
    Rating(u8),
    Caption(Option<String>),
    Hidden(bool),
    /// One taken date for the whole selection ("set all to").
    Taken(Option<String>),
    /// Add these tags to every file in the selection.
    AddTags(Vec<String>),
    /// Remove these tags (case-insensitive) from every file.
    RemoveTags(Vec<String>),
    /// Set (`Some`) or remove (`None`) the sidecar location.
    Location(Option<(f64, f64)>),
}

/// Write the same sidecar field across many files, grouped by folder.
///
/// The per-file path (`write_sidecar_field`) is the wrong shape for a
/// selection. Per photo it reloads and rewrites the whole folder sidecar, and
/// then calls `list_files` to re-read every row in the folder just to return
/// one of them, so starring 50 photos in a 1,263-file folder did 50 sidecar
/// read-modify-writes and materialised 63,000 rows. Grouping does each
/// sidecar once and each listing once, and collapses the IPC round trips into
/// one.
///
/// Files that have vanished, or whose hash cannot be computed because the
/// original is unreadable, are skipped with a logged reason rather than
/// failing the batch: a selection spanning an offline volume should still
/// apply to everything it can reach. The returned rows are exactly those that
/// were written, so the caller can tell what was skipped by what is missing.
fn write_sidecar_field_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    field: BatchField,
) -> Result<Vec<FileRow>, String> {
    use std::time::UNIX_EPOCH;

    let db = state.db.clone();

    // Group by folder, preserving the order folders were first seen.
    let mut order: Vec<i64> = Vec::new();
    let mut by_folder: std::collections::HashMap<i64, (PathBuf, Vec<(i64, db::FileMeta)>)> =
        std::collections::HashMap::new();
    for id in file_ids {
        let meta = match db.get_file_meta_for_write(id) {
            Ok(Some(m)) => m,
            Ok(None) => {
                eprintln!("[batch write] file {id} not found, skipping");
                continue;
            }
            Err(e) => return Err(format!("DB error: {e}")),
        };
        let folder_id = meta.folder_id;
        let entry = by_folder.entry(folder_id).or_insert_with(|| {
            order.push(folder_id);
            (PathBuf::from(&meta.folder_path), Vec::new())
        });
        entry.1.push((id, meta));
    }

    let now_rfc3339 = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();

    let mut out: Vec<FileRow> = Vec::new();
    for folder_id in order {
        let (folder_dir, metas) = by_folder.remove(&folder_id).expect("folder seen above");

        let mut sf = sidecar::load(&folder_dir)
            .map_err(|e| format!("sidecar load error: {e}"))?
            .unwrap_or_else(sidecar::SidecarFile::new);

        let mut touched: Vec<(i64, String)> = Vec::with_capacity(metas.len());
        for (id, mut meta) in metas {
            let file_path = folder_dir.join(&meta.name);
            let hash = match ensure_file_hash(&db, id, &file_path, meta.hash.take()) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[batch write] skipping {}: {e}", file_path.display());
                    continue;
                }
            };
            let entry = sf.files.entry(meta.name.clone()).or_default();
            entry.hash = hash;
            entry.updated = Some(now_rfc3339.clone());
            // The user is editing a file that exists; any orphan stamp is stale.
            entry.missing_since = None;
            match &field {
                BatchField::Rating(r) => entry.rating = *r,
                BatchField::Caption(c) => entry.caption = c.clone(),
                BatchField::Hidden(h) => entry.hidden = *h,
                BatchField::Taken(t) => entry.taken = t.clone(),
                BatchField::AddTags(t) => {
                    let merged: Vec<String> = entry.tag_list().into_iter().chain(t.iter().cloned()).collect();
                    let merged = sidecar::normalize_tags(merged.iter().map(String::as_str));
                    entry.tags = if merged.is_empty() { None } else { Some(merged) };
                }
                BatchField::Location(loc) => {
                    entry.location = loc.map(|(lat, lon)| sidecar::Location { lat, lon, source: "user".to_string() });
                }
                BatchField::RemoveTags(t) => {
                    let kept: Vec<String> = entry
                        .tag_list()
                        .into_iter()
                        .filter(|have| !t.iter().any(|r| r.trim().eq_ignore_ascii_case(have)))
                        .collect();
                    entry.tags = if kept.is_empty() { None } else { Some(kept) };
                }
            }
            touched.push((id, meta.name));
        }
        if touched.is_empty() {
            continue;
        }

        // One atomic write for the whole folder. As in the single-file path,
        // the DB is only updated once this has landed.
        sidecar::save(&folder_dir, &sf).map_err(|e| format!("sidecar write error: {e}"))?;

        let new_mtime = folder_dir
            .join(".qicasa.json")
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        for (id, name) in &touched {
            // `save` drops entries that ended up all-default, so read back
            // what was actually kept rather than assuming (same rule as the
            // single-file path).
            let kept = sf.files.get(name);
            db.update_file_meta(
                *id,
                folder_id,
                kept.map(|e| e.rating as i64).unwrap_or(0),
                kept.and_then(|e| e.caption.clone()),
                kept.map(|e| e.has_edits()).unwrap_or(false),
                kept.and_then(|e| e.edit_digest()),
                kept.map(|e| e.hidden).unwrap_or(false),
                kept.and_then(|e| e.taken.as_deref().and_then(sidecar::datetime_to_ms)),
                kept.and_then(|e| e.updated.as_deref().map(rfc3339_to_ms)),
                kept.map(|e| e.tag_list()).unwrap_or_default(),
                kept.and_then(|e| e.location.as_ref().map(|l| (l.lat, l.lon, l.source.clone()))),
                new_mtime,
            )
            .map_err(|e| format!("DB update error: {e}"))?;
        }

        let wanted: std::collections::HashSet<i64> = touched.iter().map(|(id, _)| *id).collect();
        let rows = db
            .list_files(folder_id)
            .map_err(|e| format!("DB read error: {e}"))?;
        out.extend(rows.into_iter().filter(|f| wanted.contains(&f.id)));

        // Once per folder, not once per file: the whole point of this path is
        // that a folder is read and written a single time. See the same call
        // in `write_sidecar_field` for why it is needed at all.
        emitter.emit_folder_changed(folder_id);
    }

    Ok(out)
}

/// Set the same rating on many files at once.
pub fn set_rating_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    rating: u8,
) -> Result<Vec<FileRow>, String> {
    if rating > 5 {
        return Err(format!("rating {rating} out of range 0-5"));
    }
    write_sidecar_field_many(state, emitter, file_ids, BatchField::Rating(rating))
}

/// Set the same caption on many files at once.
///
/// `None` or an empty string clears the caption, matching `set_caption`.
pub fn set_caption_many<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    caption: Option<String>,
) -> Result<Vec<FileRow>, String> {
    let caption = caption.filter(|s| !s.is_empty());
    write_sidecar_field_many(state, emitter, file_ids, BatchField::Caption(caption))
}

/// Set the caption for a file, writing through the sidecar first.
///
/// `None` or empty string clears the caption.  See `set_rating` for the full
/// write-path description.
pub fn set_caption<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    caption: Option<String>,
) -> Result<FileRow, String> {
    // Normalise empty string to None so the sidecar omits the field.
    let caption = caption.filter(|s| !s.is_empty());
    write_sidecar_field(state, emitter, file_id, SidecarField::Caption(caption))
}

/// Which field `write_sidecar_field` is updating.
pub enum SidecarField {
    Rating(u8),
    Caption(Option<String>),
    /// Picasa's Hide / unhide.
    Hidden(bool),
    /// Picasa's Adjust Date and Time: `YYYY-MM-DD HH:MM:SS`, `None` returns to
    /// the EXIF date.
    Taken(Option<String>),
    /// Picasa's Retouch: the full stroke list, via `edits::push_retouch`.
    Retouch(Vec<edits::RetouchStroke>),
    /// Picasa's Text: the full item list, via `edits::push_text`.
    Text(Vec<edits::TextItem>),
    /// Append a rotate of `turns` clockwise quarter turns (1 or 3), composed
    /// with the existing edit log via `edits::push_rotate`.
    Rotate(u8),
    /// Replace the trailing crop op with this normalised rect, via
    /// `edits::push_crop`.
    Crop { l: f32, t: f32, r: f32, b: f32 },
    /// Replace the trailing tilt op with this angle, via `edits::push_tilt`.
    Tilt { angle: f32 },
    /// Replace the trailing redeye op with these rects, via
    /// `edits::push_redeye`.
    Redeye(Vec<edits::RedeyeRect>),
    /// Toggle the `autolight` op, via `edits::push_autolight`.
    AutoLight,
    /// Toggle the `autocolor` op, via `edits::push_autocolor`.
    AutoColor,
    /// Toggle the `enhance` op, via `edits::push_enhance`.
    Enhance,
    /// Replace the trailing tune op with these values, via `edits::push_tune`.
    Tune { fill: f32, highlights: f32, shadows: f32, temperature: f32 },
    /// A named effect, via `edits::push_effect`.
    Effect { name: String, amount: f32, color: Option<[u8; 3]>, center: Option<[f32; 2]>, radius: Option<f32> },
    /// Pop the trailing op, via `edits::pop_last` (undo).
    Undo,
    /// Drop the whole edit log at once ("undo all edits").
    ClearEdits,
    /// Replace the whole edit log (paste all effects).
    ReplaceEdits(Vec<edits::EditOp>),
    /// Set or remove a video's trim, via `edits::push_trim`.
    Trim(Option<(i64, i64)>),
}

/// Shared implementation for `set_rating` and `set_caption`.
///
/// Both commands follow the same ordered write path; only the field being
/// mutated differs. What actually keeps two simultaneous sidecar edits to the
/// same folder from interleaving their read-modify-write is `sidecar::
/// write_lock()`, held for the whole load-to-save span below -- the DB writer
/// thread only serialises the cache-row update that follows, not the sidecar
/// file itself.
pub fn write_sidecar_field<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    field: SidecarField,
) -> Result<FileRow, String> {
    use std::time::UNIX_EPOCH;

    let db = state.db.clone();

    // ── Step 1: resolve file info ─────────────────────────────────────────────
    let mut meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;

    let folder_dir = PathBuf::from(&meta.folder_path);
    let file_path = folder_dir.join(&meta.name);

    // ── Step 2: ensure hash exists ────────────────────────────────────────────
    // The viewer's ensure_view usually warms it first; this is the fallback
    // for files opened directly.
    let hash = ensure_file_hash(&db, file_id, &file_path, meta.hash.take())?;

    // ── Step 3: read-modify-write the sidecar ────────────────────────────────
    // Held for the whole load-to-save span below: the process-wide lock
    // that keeps this from interleaving with the
    // face persister or the Picasa importer writing the same folder.
    let sidecar_lock = sidecar::write_lock();
    // Load existing sidecar or start fresh (lazy creation on first edit).
    let mut sf = sidecar::load(&folder_dir)
        .map_err(|e| format!("sidecar load error: {e}"))?
        .unwrap_or_else(sidecar::SidecarFile::new);

    // RFC 3339 UTC timestamp via the `time` crate (already a dep for this).
    let now_rfc3339 = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();

    // Upsert the entry for this filename.
    let entry = sf.files.entry(meta.name.clone()).or_default();
    entry.hash = hash.clone();
    entry.updated = Some(now_rfc3339);
    // The user is editing a file that exists; any orphan stamp is stale.
    entry.missing_since = None;
    match &field {
        SidecarField::Rating(r) => entry.rating = *r,
        SidecarField::Caption(c) => entry.caption = c.clone(),
        SidecarField::Hidden(h) => entry.hidden = *h,
        SidecarField::Taken(t) => entry.taken = t.clone(),
        SidecarField::Rotate(delta) => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_rotate(&mut ops, *delta);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Crop { l, t, r, b } => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_crop(&mut ops, *l, *t, *r, *b);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Tilt { angle } => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_tilt(&mut ops, *angle);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Redeye(rects) => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_redeye(&mut ops, rects.clone());
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::AutoLight => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_autolight(&mut ops);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::AutoColor => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_autocolor(&mut ops);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Enhance => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_enhance(&mut ops);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Tune { fill, highlights, shadows, temperature } => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_tune(&mut ops, *fill, *highlights, *shadows, *temperature);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Effect { name, amount, color, center, radius } => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_effect(&mut ops, name, *amount, *color, *center, *radius);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Retouch(strokes) => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_retouch(&mut ops, strokes);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Text(items) => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_text(&mut ops, items);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::Undo => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::pop_last(&mut ops);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
        SidecarField::ClearEdits => {
            entry.edits = None;
        }
        SidecarField::ReplaceEdits(ops) => {
            entry.edits = if ops.is_empty() { None } else { Some(ops.clone()) };
        }
        SidecarField::Trim(trim) => {
            let mut ops = entry.edits.take().unwrap_or_default();
            edits::push_trim(&mut ops, *trim);
            entry.edits = if ops.is_empty() { None } else { Some(ops) };
        }
    }

    // Atomic write (tmp + rename).  If this fails, we must NOT update the DB.
    sidecar::save(&folder_dir, &sf)
        .map_err(|e| format!("sidecar write error: {e}"))?;
    drop(sidecar_lock);

    // ── Step 4: stat the sidecar to get its new mtime ────────────────────────
    let sidecar_path = folder_dir.join(".qicasa.json");
    let new_mtime = sidecar_path
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    // Derive updated values for the DB cache row.
    let (new_rating, new_caption, has_edits, new_edit_digest, new_hidden, new_date_override, new_updated_at, new_tags, new_location) = {
        // Re-read the entry we just wrote (it may have been dropped by save if
        // it became all-default, but we know what we wrote).
        let kept_entry = sf.files.get(&meta.name);
        let r = kept_entry.map(|e| e.rating as i64).unwrap_or(0);
        let c = kept_entry.and_then(|e| e.caption.clone());
        // has_edits mirrors the reconcile path (scanner.rs): it means "has an
        // edit log", i.e. non-empty `edits`, NOT "has any sidecar entry".
        // Using entry existence here would diverge from a rescan and flip the
        // flag off after a DB rebuild.
        let he = kept_entry.map(|e| e.has_edits()).unwrap_or(false);
        let ed = kept_entry.and_then(|e| e.edit_digest());
        let hidden = kept_entry.map(|e| e.hidden).unwrap_or(false);
        let date_override = kept_entry.and_then(|e| e.taken.as_deref().and_then(sidecar::datetime_to_ms));
        let updated_at = kept_entry.and_then(|e| e.updated.as_deref().map(rfc3339_to_ms));
        let tags = kept_entry.map(|e| e.tag_list()).unwrap_or_default();
        let location = kept_entry.and_then(|e| e.location.as_ref().map(|l| (l.lat, l.lon, l.source.clone())));
        (r, c, he, ed, hidden, date_override, updated_at, tags, location)
    };

    // ── Update DB cache: rating/caption/has_edits/edit_digest + sidecar_mtime ─
    // The sidecar RMW above is already done and its lock released; this just
    // writes the cache row to match what landed on disk.
    db.update_file_meta(
        file_id,
        meta.folder_id,
        new_rating,
        new_caption.clone(),
        has_edits,
        new_edit_digest,
        new_hidden,
        new_date_override,
        new_updated_at,
        new_tags,
        new_location,
        new_mtime,
    )
    .map_err(|e| format!("DB update error: {e}"))?;

    // Tell the grid its rows are stale, same as `delete_file` does. Before this,
    // the only thing announcing an edit was the watcher noticing our own sidecar
    // write, which meant the refresh depended on a filesystem event we are now
    // deliberately ignoring. Announcing it here makes the path explicit instead
    // of incidental: the library grid owns its section rows and re-fetches them
    // on this event, so without it a rotate re-rendered the thumbnail on disk
    // while the grid kept showing the old one.
    emitter.emit_folder_changed(meta.folder_id);

    // Return the updated row so the UI can reconcile in-place. We read from the
    // DB to confirm the write landed, then return the result.
    let files = db.list_files(meta.folder_id)
        .map_err(|e| format!("DB read error: {e}"))?;
    files.into_iter()
        .find(|f| f.id == file_id)
        .ok_or_else(|| format!("file {file_id} missing after update"))
}

/// Place a selection on the map: a sidecar location with source "user", one
/// sidecar write per folder. The original file is never written; exports bake
/// the location into their GPS IFD.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn set_location<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    lat: f64,
    lon: f64,
) -> Result<Vec<FileRow>, String> {
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(format!("coordinates out of range: {lat}, {lon}"));
    }
    write_sidecar_field_many(state, emitter, file_ids, BatchField::Location(Some((lat, lon))))
}

/// Remove a sidecar-set location. A location read from the file's EXIF is the
/// camera's record and has no remove action: when the sidecar one goes, the EXIF
/// value shows again.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn remove_location<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
) -> Result<Vec<FileRow>, String> {
    write_sidecar_field_many(state, emitter, file_ids, BatchField::Location(None))
}
