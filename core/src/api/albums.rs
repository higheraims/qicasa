//! Album operations: list, create, rename, delete and membership. The JSON
//! store is written first and the DB mirror second; `albums:changed` goes out
//! through the emitter. Distinct from the `crate::albums` store these call into.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::db::AlbumRow;
use crate::scanner::ScanEmitter;
use crate::state::AppState;
use crate::types::FileRow;
use crate::{ensure_file_hash, rfc3339_to_ms};

/// One row of `album_files`: a resolved `FileRow` when the hash still maps to
/// an indexed file, or `missing: true` with a display name otherwise (offline
/// volume, renamed outside the app, root not yet added -- a missing photo is
/// never silently dropped).
#[derive(Debug, Clone, Serialize)]
pub struct AlbumFileRow {
    pub hash: String,
    pub missing: bool,
    pub row: Option<FileRow>,
    /// The file's name: `row`'s own name when resolved, otherwise the
    /// basename of the album's last-known path for this hash.
    pub name: String,
}

/// List every album (id, name, photo count, updated) for the sidebar's
/// Albums section. DB call goes to the read pool.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn list_albums(state: &AppState) -> Result<Vec<AlbumRow>, String> {
    state.db.list_albums().map_err(|e| e.to_string())
}

/// Create a new, empty album and write it (JSON first, then the DB mirror),
/// emitting `albums:changed` so the sidebar refetches.
pub fn create_album<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    name: String,
) -> Result<AlbumRow, String> {
    let album = crate::albums::create(&state.albums_dir, &name)
        .map_err(|e| format!("cannot create album: {e}"))?;
    let updated_ms = rfc3339_to_ms(&album.updated);
    state
        .db
        .upsert_album_mirror(&album.id, &album.name, updated_ms, &[])
        .map_err(|e| format!("DB error: {e}"))?;
    emitter.emit_albums_changed();
    Ok(AlbumRow { id: album.id, name: album.name, photo_count: 0, updated: updated_ms })
}

/// Rename an album in place, writing through the JSON store first.
pub fn rename_album<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    id: String,
    name: String,
) -> Result<(), String> {
    let mut album = crate::albums::load_one(&crate::albums::album_path(&state.albums_dir, &id))
        .map_err(|e| format!("album read error: {e}"))?
        .ok_or_else(|| format!("album {id} not found"))?;
    crate::albums::rename(&mut album, &name);
    crate::albums::save(&state.albums_dir, &album).map_err(|e| format!("album write error: {e}"))?;

    let updated_ms = rfc3339_to_ms(&album.updated);
    let hashes: Vec<String> = album.photos.iter().map(|p| p.hash.clone()).collect();
    state
        .db
        .upsert_album_mirror(&album.id, &album.name, updated_ms, &hashes)
        .map_err(|e| format!("DB error: {e}"))?;
    emitter.emit_albums_changed();
    Ok(())
}

/// Delete an album's JSON and mirror rows. Photos themselves are untouched --
/// an album is a named list, not a container the photos live in.
pub fn delete_album<E: ScanEmitter>(state: &AppState, emitter: &E, id: String) -> Result<(), String> {
    crate::albums::delete(&state.albums_dir, &id).map_err(|e| format!("cannot delete album: {e}"))?;
    state.db.delete_album_mirror(&id).map_err(|e| format!("DB error: {e}"))?;
    emitter.emit_albums_changed();
    Ok(())
}

/// Resolve one album's photos to `FileRow`s in album order, flagging any hash
/// that no indexed file currently resolves to as `missing` instead of dropping
/// it.
///
/// Read-only: unlike `add_to_album`, this never writes an opportunistically
/// resolved path back to the album JSON (that refresh is deferred -- see
/// `crate::albums::add_photos`'s doc comment); it only reads the JSON to get a
/// display name for entries the DB mirror can't resolve, since the mirror
/// stores hashes only, not paths.
pub fn album_files(state: &AppState, id: String) -> Result<Vec<AlbumFileRow>, String> {
    let hashes = state.db.get_album_hashes(&id).map_err(|e| format!("DB error: {e}"))?;

    let album = crate::albums::load_one(&crate::albums::album_path(&state.albums_dir, &id))
        .map_err(|e| format!("album read error: {e}"))?;
    let path_by_hash: HashMap<String, String> = album
        .map(|a| a.photos.into_iter().map(|p| (p.hash, p.path)).collect())
        .unwrap_or_default();

    let mut rows = Vec::with_capacity(hashes.len());
    for hash in hashes {
        let resolved = state
            .db
            .find_file_by_hash(hash.clone())
            .map_err(|e| format!("DB error: {e}"))?;
        let name = match &resolved {
            Some(row) => row.name.clone(),
            None => path_by_hash
                .get(&hash)
                .map(|p| {
                    Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.clone())
                })
                .unwrap_or_else(|| hash.clone()),
        };
        rows.push(AlbumFileRow { missing: resolved.is_none(), row: resolved, hash, name });
    }
    Ok(rows)
}

/// Add files to an album by id, resolving each file's hash first (the same
/// `ensure_file_hash` the sidecar write path uses). Membership add is
/// append-with-no-duplicate (`crate::albums::add_photos`); adding an
/// already-member file is a no-op for that file.
pub fn add_to_album<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    id: String,
    file_ids: Vec<i64>,
) -> Result<(), String> {
    let db = state.db.clone();

    let mut entries = Vec::with_capacity(file_ids.len());
    for file_id in file_ids {
        let meta = db
            .get_file_meta_for_write(file_id)
            .map_err(|e| format!("DB error: {e}"))?
            .ok_or_else(|| format!("file {file_id} not found"))?;
        let file_path = PathBuf::from(&meta.folder_path).join(&meta.name);
        let hash = ensure_file_hash(&db, file_id, &file_path, meta.hash)?;
        entries.push((hash, crate::pathkey::to_key(&file_path)));
    }

    let mut album = crate::albums::load_one(&crate::albums::album_path(&state.albums_dir, &id))
        .map_err(|e| format!("album read error: {e}"))?
        .ok_or_else(|| format!("album {id} not found"))?;
    crate::albums::add_photos(&mut album, entries);
    crate::albums::save(&state.albums_dir, &album).map_err(|e| format!("album write error: {e}"))?;

    let updated_ms = rfc3339_to_ms(&album.updated);
    let hashes: Vec<String> = album.photos.iter().map(|p| p.hash.clone()).collect();
    db.upsert_album_mirror(&album.id, &album.name, updated_ms, &hashes)
        .map_err(|e| format!("DB error: {e}"))?;
    emitter.emit_albums_changed();
    Ok(())
}

/// Remove photos from an album by hash (not file id -- a removal targets
/// album membership, which is keyed on hash, same as the rest of the album
/// format).
pub fn remove_from_album<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    id: String,
    hashes: Vec<String>,
) -> Result<(), String> {
    let mut album = crate::albums::load_one(&crate::albums::album_path(&state.albums_dir, &id))
        .map_err(|e| format!("album read error: {e}"))?
        .ok_or_else(|| format!("album {id} not found"))?;
    crate::albums::remove_photos(&mut album, &hashes);
    crate::albums::save(&state.albums_dir, &album).map_err(|e| format!("album write error: {e}"))?;

    let updated_ms = rfc3339_to_ms(&album.updated);
    let remaining: Vec<String> = album.photos.iter().map(|p| p.hash.clone()).collect();
    state
        .db
        .upsert_album_mirror(&album.id, &album.name, updated_ms, &remaining)
        .map_err(|e| format!("DB error: {e}"))?;
    emitter.emit_albums_changed();
    Ok(())
}
