//! Immich operations: connection settings, remote album browsing, thumbnail
//! caching and import. Distinct from the `crate::immich` client these call
//! into. Functions that make network calls are `async`.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Serialize;

use crate::scanner::{self, ScanEmitter};
use crate::state::AppState;

/// What the settings modal needs to render: the URL, whether a key is
/// stored (never the key itself), and the version recorded at the last
/// successful test.
#[derive(Debug, Clone, Serialize)]
pub struct ImmichConfigView {
    pub server_url: String,
    pub has_key: bool,
    pub server_version: Option<String>,
}

/// Current Immich config for the settings modal.
pub fn immich_get_config(state: &AppState) -> Result<ImmichConfigView, String> {
    let config = crate::immich::load(&state.immich_config_path)
        .map_err(|e| format!("reading immich config: {e}"))?;
    let has_key = crate::immich::get_key()
        .map_err(|e| format!("reading stored key: {e}"))?
        .is_some();

    Ok(match config {
        Some(c) => ImmichConfigView { server_url: c.server_url, has_key, server_version: c.server_version },
        None => ImmichConfigView { server_url: String::new(), has_key, server_version: None },
    })
}

/// Save the server URL and, optionally, a new API key.
///
/// `key` is write-only and three-valued: `None` (the field was left
/// untouched) keeps whatever key is already stored; `Some("")` (the user
/// cleared the field) deletes it; `Some(k)` with `k` non-empty replaces it.
/// The URL always overwrites; `server_version` carries over only when the
/// URL is unchanged, since a version recorded against the old host is not
/// meaningful for a new one.
pub fn immich_set_config(state: &AppState, url: String, key: Option<String>) -> Result<(), String> {
    let existing = crate::immich::load(&state.immich_config_path)
        .map_err(|e| format!("reading immich config: {e}"))?;
    let server_version = match &existing {
        Some(c) if c.server_url == url => c.server_version.clone(),
        _ => None,
    };
    let config = crate::immich::ImmichConfig { server_url: url, server_version };
    crate::immich::save(&state.immich_config_path, &config)
        .map_err(|e| format!("writing immich config: {e}"))?;

    match key {
        None => {}
        Some(k) if k.is_empty() => {
            crate::immich::delete_key().map_err(|e| format!("clearing stored key: {e}"))?;
        }
        Some(k) => {
            crate::immich::set_key(&k).map_err(|e| format!("storing key: {e}"))?;
        }
    }
    Ok(())
}

/// Validate the stored key against the configured server and fetch its
/// version. On success, persists the version into `immich.json`; on failure,
/// nothing local changes.
pub async fn immich_test_connection(state: &AppState) -> Result<crate::immich::TestResult, String> {
    let config = crate::immich::load(&state.immich_config_path)
        .map_err(|e| format!("reading immich config: {e}"))?
        .filter(|c| !c.server_url.is_empty())
        .ok_or_else(|| "No server URL set. Enter one and save first.".to_owned())?;
    let key = crate::immich::get_key()
        .map_err(|e| format!("reading stored key: {e}"))?
        .ok_or_else(|| "No API key stored. Enter one and save first.".to_owned())?;

    let client = crate::immich::ImmichClient::new(config.server_url.clone(), key);
    let album_count = client.validate().await?;
    let version = client.server_version().await?;

    let updated = crate::immich::ImmichConfig {
        server_url: config.server_url,
        server_version: Some(version.clone()),
    };
    crate::immich::save(&state.immich_config_path, &updated)
        .map_err(|e| format!("writing immich config: {e}"))?;

    Ok(crate::immich::TestResult { album_count, version })
}

/// Build an `ImmichClient` from the stored config + keyring key, for the
/// browsing commands below. `immich_test_connection` keeps its own inline
/// version since it also needs the loaded config to persist afterward; these
/// three only ever read.
///
/// Unconfigured (no URL saved) or keyless (no key stored) both return a plain
/// error string, never a panic -- matching every other command in this file,
/// and the rule that a failure degrades to an error string.
fn immich_client(state: &AppState) -> Result<crate::immich::ImmichClient, String> {
    let config = crate::immich::load(&state.immich_config_path)
        .map_err(|e| format!("reading immich config: {e}"))?
        .filter(|c| !c.server_url.is_empty())
        .ok_or_else(|| "Immich is not configured. Set a server URL in Settings.".to_owned())?;
    let key = crate::immich::get_key()
        .map_err(|e| format!("reading stored key: {e}"))?
        .ok_or_else(|| "No Immich API key stored. Set one in Settings.".to_owned())?;
    Ok(crate::immich::ImmichClient::new(config.server_url, key))
}

/// List remote albums for the sidebar's Immich section.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub async fn immich_list_albums(state: &AppState) -> Result<Vec<crate::immich::Album>, String> {
    immich_client(state)?.list_albums().await
}

/// Fetch one remote album's assets for the read-only grid view.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub async fn immich_album_detail(
    state: &AppState,
    album_id: String,
) -> Result<crate::immich::AlbumDetail, String> {
    immich_client(state)?.album_detail(&album_id).await
}

/// Ensure a remote asset's thumbnail is cached on disk, downloading it on a
/// cache miss, and return the cached file's path.
///
/// The UI doesn't consume the returned path directly -- it builds the
/// `thumb://localhost/immich/<asset_id>` URL itself, same as the local
/// hash/id routes -- but returning it keeps this command's contract
/// self-describing and gives a hook for a future caller that does want the
/// raw path.
///
/// The API key never crosses into the UI: this command runs entirely on the
/// Rust side, and the `thumb://` protocol handler that serves the cached
/// bytes back needs no key at all (it only reads the local file).
///
/// `async` so this runs on the async pool; the download is a blocking network
/// call.
pub async fn immich_thumbnail(state: &AppState, asset_id: String) -> Result<String, String> {
    let cache_path = crate::immich::thumb_cache_path(&state.cache_dir, &asset_id);
    if cache_path.exists() {
        return Ok(cache_path.to_string_lossy().into_owned());
    }

    let bytes = immich_client(state)?.fetch_thumbnail(&asset_id).await?;

    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating immich thumbnail cache dir: {e}"))?;
    }
    // Temp file + rename, same discipline as every other write in this
    // codebase: the exists() fast path above must never observe a
    // half-written file when two cells request the same asset at once.
    let tmp_path = cache_path.with_extension("tmp");
    std::fs::write(&tmp_path, &bytes)
        .map_err(|e| format!("writing immich thumbnail cache: {e}"))?;
    std::fs::rename(&tmp_path, &cache_path)
        .map_err(|e| format!("renaming immich thumbnail cache: {e}"))?;

    Ok(cache_path.to_string_lossy().into_owned())
}

/// Import `asset_ids` from remote album `album_id` into `dest_folder`.
/// Downloads originals one at a time -- no parallel requests, simple and kind
/// to the Immich server -- deduping by SHA-1 against the local library before
/// writing anything, then runs the same per-folder ingest the file watcher
/// uses so the imported photos show up without an app restart.
///
/// `dest_folder` must resolve inside one of the app's existing watched
/// roots; anything else is rejected before any network call, since an
/// import outside a root would never be picked up by the library and there
/// would be no root for the post-import `scan_folder` to reconcile against.
///
/// Re-fetches the album detail rather than trusting whatever asset metadata
/// the UI already has cached -- the filename and checksum used for dedup and
/// naming come straight off the server for the assets actually being imported
/// right now.
pub async fn immich_import<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    album_id: String,
    asset_ids: Vec<String>,
    dest_folder: String,
) -> Result<crate::immich::ImmichImportReport, String> {
    let roots = state.db.list_roots().map_err(|e| format!("DB error: {e}"))?;
    let root_paths: Vec<(i64, PathBuf)> =
        roots.into_iter().map(|r| (r.id, PathBuf::from(r.path))).collect();
    let dest_dir = PathBuf::from(&dest_folder);
    let (root_id, root_canon, dest_canon) = crate::immich::resolve_dest_root(&dest_dir, &root_paths)?;

    let client = immich_client(state)?;
    let detail = client.album_detail(&album_id).await?;
    let by_id: HashMap<&str, &crate::immich::AssetSummary> =
        detail.assets.iter().map(|a| (a.id.as_str(), a)).collect();

    let import_videos = state.videos.lock().unwrap().immich_import_videos;
    let mut report = crate::immich::ImmichImportReport::default();
    let mut items = Vec::with_capacity(asset_ids.len());
    for asset_id in &asset_ids {
        match by_id.get(asset_id.as_str()) {
            Some(asset) if !import_videos && asset.kind == "VIDEO" => report.videos_left_out += 1,
            Some(asset) => items.push(crate::immich::ImportItem {
                asset_id: asset.id.clone(),
                original_file_name: asset.original_file_name.clone(),
            }),
            None => report.failed.push(crate::immich::ImmichImportFailure {
                file_name: asset_id.clone(),
                error: "no longer in the remote album".to_owned(),
            }),
        }
    }

    let inner = crate::immich::import_assets(&client, &state.db, &items, &dest_canon, |done, total| {
        emitter.emit_immich_import_progress(done, total);
    })
    .await;

    report.imported += inner.imported;
    report.skipped += inner.skipped;
    report.failed.extend(inner.failed);

    // Same per-folder ingest path the watcher uses for one changed folder
    // (watcher.rs) -- stats, reconciles, and quick-passes dest_canon so the
    // imported files appear in the library without a restart.
    let ignored_snapshot = state.ignored.read().unwrap().clone();
    scanner::scan_folder(
        &state.db, emitter, root_id, &root_canon, &dest_canon, &state.cache_dir,
        &ignored_snapshot,
    );

    Ok(report)
}
