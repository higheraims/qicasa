//! Export operations: copy or render photos (or an album) to a folder, and
//! composite contact sheets. These are the blocking part; the shell runs them
//! on a blocking thread and passes an emitter for `export:progress`.

use std::path::PathBuf;

use crate::scanner::ScanEmitter;
use crate::state::AppState;
use crate::{contact_sheet, db, edits, export, sidecar};

/// Read a file's current edit-op list AND caption straight from the sidecar
/// in one pass, for `export_photos` -- export needs both, and the caption
/// lives only in the sidecar (canonical), not `FileMeta` (which carries just
/// enough for the write path's own hash/path resolution).
fn load_current_edits_and_caption(
    folder_path: &str,
    name: &str,
) -> Result<(Vec<edits::EditOp>, Option<String>), String> {
    let folder_dir = PathBuf::from(folder_path);
    let entry = sidecar::load(&folder_dir)
        .map_err(|e| format!("sidecar load error: {e}"))?
        .and_then(|sf| sf.files.get(name).cloned());
    Ok(match entry {
        Some(e) => (e.edits.unwrap_or_default(), e.caption),
        None => (Vec::new(), None),
    })
}

/// Resolve an album (hash -> id, in album order) or explicit `file_ids` into
/// `ExportSource`s, counting entries that no longer resolve to an indexed
/// file. Shared by `export_photos` and `export_contact_sheet`.
fn collect_export_sources(
    db: &db::Db,
    file_ids: Vec<i64>,
    album_id: Option<String>,
) -> Result<(Vec<export::ExportSource>, usize), String> {
    let mut skipped_missing = 0usize;
    let target_ids: Vec<i64> = if let Some(id) = album_id {
        let hashes = db.get_album_hashes(&id).map_err(|e| format!("DB error: {e}"))?;
        let mut ids = Vec::with_capacity(hashes.len());
        for hash in hashes {
            match db.find_file_by_hash(hash).map_err(|e| format!("DB error: {e}"))? {
                Some(row) => ids.push(row.id),
                None => skipped_missing += 1,
            }
        }
        ids
    } else {
        file_ids
    };

    let mut sources = Vec::with_capacity(target_ids.len());
    for file_id in target_ids {
        let meta = match db.get_file_meta_for_write(file_id).map_err(|e| format!("DB error: {e}"))? {
            Some(m) => m,
            None => {
                skipped_missing += 1;
                continue;
            }
        };
        let path = PathBuf::from(&meta.folder_path).join(&meta.name);
        let (edits, caption) = load_current_edits_and_caption(&meta.folder_path, &meta.name)?;
        // A sidecar location is baked into the export's GPS; an EXIF one is
        // already in the bytes the copy/render path starts from.
        let gps = match db.get_file_location(file_id) {
            Ok(Some((lat, lon, source))) if source != "exif" => Some((lat, lon)),
            _ => None,
        };
        sources.push(export::ExportSource { path, edits, caption, gps });
    }

    Ok((sources, skipped_missing))
}

/// Export photos to `dest`: either `album_id`'s resolved members in album
/// order (a hash with no resolving file counts `skipped_missing`, same rule
/// `album_files` uses for the album view's "missing" placeholders), or the
/// given `file_ids` when `album_id` is `None`.
///
/// The per-file work (`export::export_files`) is CPU/IO-heavy across a
/// whole batch, so it runs on a dedicated blocking thread via
/// `spawn_blocking` rather than inline in this `async fn` -- that keeps the
/// async pool free for other commands while a large export is in flight.
/// `export:progress` fires once before the batch (`done: 0`) and once per
/// file after, mirroring the `scan:progress` idiom (scanner.rs's
/// `ScanEmitter::emit_progress`) without that trait's throttling: an export
/// batch is orders of magnitude smaller than a library scan, so every file
/// gets its own event.
pub fn export_photos<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    album_id: Option<String>,
    dest: String,
) -> Result<export::ExportReport, String> {
    let (sources, skipped_missing) = collect_export_sources(&state.db, file_ids, album_id)?;

    let dest_dir = PathBuf::from(dest);
    let inner = export::export_files(&sources, &dest_dir, |done, total| {
        emitter.emit_export_progress(done, total);
    });

    Ok(export::ExportReport { skipped_missing: inner.skipped_missing + skipped_missing, ..inner })
}

/// Composite the selection (or an album) into contact sheets in `dest`. Same
/// sources, progress event and folder flow as `export_photos`.
pub fn export_contact_sheet<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_ids: Vec<i64>,
    album_id: Option<String>,
    dest: String,
    options: contact_sheet::SheetOptions,
) -> Result<contact_sheet::SheetReport, String> {
    contact_sheet::layout(&options)?;
    let (sources, skipped_missing) = collect_export_sources(&state.db, file_ids, album_id)?;
    let dest_dir = PathBuf::from(dest);
    let inner = contact_sheet::render_sheets(&sources, &options, &dest_dir, |done, total| {
        emitter.emit_export_progress(done, total);
    });
    Ok(contact_sheet::SheetReport { skipped_missing, ..inner })
}
