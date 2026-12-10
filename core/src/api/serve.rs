//! The `thumb://` image source, in a form any UI can use: `thumb` answers with a
//! [`Reply`] rather than an HTTP response. A shell can map that onto its own custom
//! protocol.

use std::path::{Path, PathBuf};

use crate::api::edits::load_current_edits;
use crate::db::Db;
use crate::reply::{Cache, Reply};
use crate::{edits, immich, thumbnails, AppState};

/// Parsed form of a thumb:// request.
#[derive(Debug, PartialEq)]
pub enum ThumbRequest {
    /// `thumb://localhost/<hash>?s=<size>[&e=<edit_digest>]`: serve from the
    /// on-disk cache. `edit_digest`, when present, selects the edited render
    /// (`<hash>-<edit_digest>.jpg`) instead of the plain hash-addressed original.
    ByHash { hash: String, size: u32, edit_digest: Option<String> },
    /// `thumb://localhost/id/<file_id>?s=<size>` -- serve embedded EXIF thumb
    /// looked up by file id (used before ingest sets the hash).
    ById { id: i64, size: u32 },
    /// `thumb://localhost/immich/<asset_id>` -- serve a remote Immich asset's
    /// thumbnail from the on-disk cache the `immich_thumbnail` command fills. No
    /// `size` handling: the cache holds exactly one size class per asset (the
    /// "thumbnail" class fetched from the server), so nothing here needs to pick
    /// between classes the way the hash route does.
    Immich { asset_id: String },
    /// `thumb://localhost/face/<face_id>` -- serve a cached 96px face thumbnail
    /// written by the face pass.
    Face { face_id: i64 },
    /// Malformed URL.
    Invalid,
}

/// Parse a thumb:// request path + query string into a [`ThumbRequest`].
///
/// `path` is the URI path component (e.g. `"/id/42"` or `"/3c8ec487..."`).
/// `query` is the raw query string (e.g. `"s=256"` or `"s=256&e=abc123def456"`),
/// or `None`.
///
/// This is a pure function extracted for testability.
pub fn parse_thumb_request(path: &str, query: Option<&str>) -> ThumbRequest {
    let mut size: u32 = 256;
    let mut edit_digest: Option<String> = None;
    for kv in query.into_iter().flat_map(|q| q.split('&')) {
        if let Some(v) = kv.strip_prefix("s=") {
            if let Ok(s) = v.parse() {
                size = s;
            }
        } else if let Some(v) = kv.strip_prefix("e=") {
            if !v.is_empty() {
                edit_digest = Some(v.to_string());
            }
        }
    }

    // Strip leading/trailing slashes and split segments.
    let trimmed = path.trim_matches('/');
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();

    match segments.as_slice() {
        // /id/<decimal_file_id>
        ["id", id_str] => {
            match id_str.parse::<i64>() {
                Ok(id) => ThumbRequest::ById { id, size },
                Err(_) => ThumbRequest::Invalid,
            }
        }
        // /immich/<asset_id>  (Immich ids are UUIDs; the char class here is
        // deliberately loose -- hex digits and hyphens -- rather than a full
        // UUID parse, matching the hash route's own char-class check below.
        // Same guard against path traversal either way: no '/', no '.'.)
        ["immich", asset_id]
            if !asset_id.is_empty()
                && asset_id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') =>
        {
            ThumbRequest::Immich { asset_id: asset_id.to_string() }
        }
        // /face/<decimal_face_id>
        ["face", id_str] => match id_str.parse::<i64>() {
            Ok(face_id) => ThumbRequest::Face { face_id },
            Err(_) => ThumbRequest::Invalid,
        },
        // /<hash>  (40-char lowercase hex)
        [hash] if hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit()) => {
            ThumbRequest::ByHash { hash: hash.to_string(), size, edit_digest }
        }
        _ => ThumbRequest::Invalid,
    }
}

/// Answer a `thumb://` request.
///
/// Supported URL forms (UI):
///   `thumb://localhost/<hash>?s=256`          -- serve from on-disk cache (immutable)
///   `thumb://localhost/id/<file_id>?s=256`    -- serve embedded EXIF thumb by file id
///
/// Hosts that cannot register a custom scheme use the http form:
///   `http://thumb.localhost/<hash>?s=256`
///   `http://thumb.localhost/id/<file_id>?s=256`
///
/// Replies:
///   - Hash route, cache hit  -> image, `Cache::Immutable`
///   - Hash route, cache miss -> 404 (ingest not done yet; UI should use id route)
///   - Id route, embedded thumb found -> image, `Cache::NoCache`
///   - Id route, no embedded thumb   -> 404
pub fn thumb(state: &AppState, path: &str, query: Option<&str>) -> Reply {
    match parse_thumb_request(path, query) {
        ThumbRequest::Invalid => Reply::missing(400, "invalid thumb URL"),

        ThumbRequest::ByHash { hash, size, edit_digest } => {
            let cache_dir = &state.cache_dir;

            // An edit_digest selects the edited render instead of the plain
            // original.
            let cache_path = match &edit_digest {
                Some(d) => thumbnails::edited_cache_path(cache_dir, &hash, size, d),
                None => thumbnails::cache_path(cache_dir, &hash, size),
            };

            // Cache hit: serve directly with immutable caching (content-addressed).
            if let Ok(bytes) = std::fs::read(&cache_path) {
                return Reply::jpeg(bytes, Cache::Immutable);
            }

            // Cache miss with no edit_digest -- 404. The ingest pass hasn't run
            // yet; the UI should use the /id/<file_id> route instead.
            // Byte-identical to the pre-import-fallback behaviour.
            //
            // Cache miss WITH an edit_digest splits into two real cases, both of
            // which need the DB to tell apart: `rotate_file` and friends already
            // render synchronously before returning, so ordinarily a miss here just
            // means the UI asked before that finished (a stale digest -- 404, let
            // the caller retry rather than show the wrong pixels). But the Picasa
            // importer writes edit logs for thousands of files in one pass with no
            // render at all -- rendering during import would take hours -- so
            // nothing else would ever produce a cache entry for the grid to show.
            // When the requested digest matches the file's CURRENT edit_digest in
            // the DB, that miss is exactly that case: render and cache the
            // requested size class only (rendering the other class too would double
            // the cost of a grid scroll across imported photos) and serve it. A
            // mismatched digest or an unrecognised hash falls through to the same
            // 404 as the stale-request case above.
            if let Some(digest) = &edit_digest {
                if let Some(bytes) = render_edited_on_demand(&state.db, cache_dir, &hash, size, digest) {
                    return Reply::jpeg(bytes, Cache::Immutable);
                }
            }

            Reply::missing(404, "thumbnail not in cache")
        }

        ThumbRequest::ById { id, size } => {
            // Serve directly from the quick cache: <cache_dir>/thumbs/q/<file_id>.jpg
            // The quick pass wrote this file during the scan; a hit is the fast path.
            let cache_dir = &state.cache_dir;
            let quick_path = thumbnails::quick_cache_path(cache_dir, id);

            // Fast path: quick-cache hit. NoCache: the quick thumbnail is
            // temporary; the browser should revalidate after a folder-changed
            // event so it can switch to the immutable hash-addressed URL.
            if let Ok(bytes) = std::fs::read(&quick_path) {
                return Reply::jpeg(bytes, Cache::NoCache);
            }

            // Quick-cache miss -- look up the row and try the content-addressed
            // cache if the quality pass has already run. This prevents a 404 (->
            // hourglass) when the browser revalidates a no-cache id-route URL after
            // alt-tab, during the brief window between quality-pass completion and
            // the UI switching to the hash URL.
            if let Ok(Some((Some(hash), _thumb_state))) = state.db.get_file_thumb_info(id) {
                let content_path = thumbnails::cache_path(cache_dir, &hash, size);
                if let Ok(bytes) = std::fs::read(&content_path) {
                    // NoCache on the id route even for the hash-addressed content
                    // so the browser keeps revalidating until the UI switches the
                    // cell to the immutable hash URL.
                    return Reply::jpeg(bytes, Cache::NoCache);
                }
            }

            // Neither quick cache nor content-addressed cache: genuine 404.
            Reply::missing(404, "quick thumbnail not available")
        }

        ThumbRequest::Immich { asset_id } => {
            // Cache-only, same discipline as the hash route's cache-miss case: no
            // network call from inside a URI scheme handler. The `immich_thumbnail`
            // command is what actually downloads and fills this cache; the UI calls
            // it before ever building this URL, so a miss here means that call
            // hasn't finished (or failed) yet, not that this handler should go
            // fetch it.
            let cache_path = immich::thumb_cache_path(&state.cache_dir, &asset_id);
            match std::fs::read(&cache_path) {
                Ok(bytes) => {
                    let content_type = immich::sniff_content_type(&bytes);
                    Reply::Image { bytes, content_type, cache: Cache::Immutable }
                }
                Err(_) => Reply::missing(404, "immich thumbnail not cached"),
            }
        }

        ThumbRequest::Face { face_id } => {
            // Cache-only, same discipline as every other route here: the
            // face pass (faces::pass::write_face_thumb) is what actually
            // writes this file; a miss just means that face hasn't been
            // through it yet.
            let cache_path = thumbnails::face_thumb_path(&state.cache_dir, face_id);
            match std::fs::read(&cache_path) {
                Ok(bytes) => Reply::jpeg(bytes, Cache::Immutable),
                Err(_) => Reply::missing(404, "face thumbnail not cached"),
            }
        }
    }
}

/// On-demand render for the thumb protocol's edited-render cache-miss
/// fallback (see the `ThumbRequest::ByHash` arm's comment). Renders and
/// caches ONLY `size`, the class actually requested.
///
/// Returns the rendered JPEG bytes on a genuine match: `hash` is a known
/// file and its DB row's current `edit_digest` equals `requested_digest`.
/// Any other outcome -- unknown hash, a stale/mismatched digest, an empty
/// edit log, or a read/render failure -- returns `None` so the caller 404s
/// exactly as it did before this fallback existed.
///
/// Split out from `thumb` so it can be unit tested directly, same split as
/// `ensure_edited_view_cache` and `ensure_mode_view_render`.
fn render_edited_on_demand(
    db: &Db,
    cache_dir: &Path,
    hash: &str,
    size: u32,
    requested_digest: &str,
) -> Option<Vec<u8>> {
    let row = db.find_file_by_hash(hash.to_string()).ok().flatten()?;
    if row.edit_digest.as_deref() != Some(requested_digest) {
        return None;
    }

    let meta = db.get_file_meta_for_write(row.id).ok().flatten()?;
    let ops = load_current_edits(&meta.folder_path, &meta.name).ok()?;
    if ops.is_empty() {
        return None; // digest mismatch above would already have caught this
    }

    let file_path = PathBuf::from(&meta.folder_path).join(&meta.name);
    let bytes = std::fs::read(&file_path).ok()?;

    edits::render_and_cache_one(&bytes, thumbnails::ext_of(&meta.name), hash, &ops, size, requested_digest, cache_dir).ok()
}

#[cfg(test)]
mod tests {    use super::*;
    use crate::api::make_test_jpeg;
    use crate::db::Db;
    use crate::{edits, scanner, sidecar};

    #[test]
    fn parse_thumb_request_hash_route_default_size() {
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let req = parse_thumb_request(&format!("/{hash}"), None);
        assert_eq!(
            req,
            ThumbRequest::ByHash { hash: hash.to_string(), size: 256, edit_digest: None }
        );
    }

    #[test]
    fn parse_thumb_request_hash_route_with_size() {
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let req = parse_thumb_request(&format!("/{hash}"), Some("s=1280"));
        assert_eq!(
            req,
            ThumbRequest::ByHash { hash: hash.to_string(), size: 1280, edit_digest: None }
        );
    }

    #[test]
    fn parse_thumb_request_hash_route_with_edit_digest() {
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let req = parse_thumb_request(&format!("/{hash}"), Some("s=1280&e=abc123def456"));
        assert_eq!(
            req,
            ThumbRequest::ByHash {
                hash: hash.to_string(),
                size: 1280,
                edit_digest: Some("abc123def456".to_string()),
            }
        );
    }

    #[test]
    fn parse_thumb_request_id_route() {
        let req = parse_thumb_request("/id/42", Some("s=256"));
        assert_eq!(req, ThumbRequest::ById { id: 42, size: 256 });
    }

    #[test]
    fn parse_thumb_request_id_route_default_size() {
        let req = parse_thumb_request("/id/99", None);
        assert_eq!(req, ThumbRequest::ById { id: 99, size: 256 });
    }

    #[test]
    fn parse_thumb_request_invalid_hash_too_short() {
        let req = parse_thumb_request("/abc123", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }

    #[test]
    fn parse_thumb_request_invalid_hash_non_hex() {
        // 40 chars but contains 'z'
        let req = parse_thumb_request("/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }

    #[test]
    fn parse_thumb_request_id_non_numeric() {
        let req = parse_thumb_request("/id/abc", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }

    #[test]
    fn parse_thumb_request_empty_path() {
        let req = parse_thumb_request("/", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }

    #[test]
    fn parse_thumb_request_unknown_segments() {
        let req = parse_thumb_request("/foo/bar/baz", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }

    #[test]
    fn parse_thumb_request_immich_route() {
        let req = parse_thumb_request("/immich/3d490bd1-13fe-4b06-bdba-70ce344405f0", None);
        assert_eq!(
            req,
            ThumbRequest::Immich { asset_id: "3d490bd1-13fe-4b06-bdba-70ce344405f0".to_string() }
        );
    }

    #[test]
    fn parse_thumb_request_immich_route_ignores_size_query() {
        // The Immich route caches one size class only; a stray ?s= should
        // still parse fine, just have no effect.
        let req = parse_thumb_request("/immich/abc123", Some("s=512"));
        assert_eq!(req, ThumbRequest::Immich { asset_id: "abc123".to_string() });
    }

    #[test]
    fn parse_thumb_request_immich_route_rejects_path_traversal() {
        let req = parse_thumb_request("/immich/../../etc/passwd", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }

    #[test]
    fn parse_thumb_request_immich_route_empty_id() {
        let req = parse_thumb_request("/immich/", None);
        assert_eq!(req, ThumbRequest::Invalid);
    }


    // ── render_edited_on_demand (thumb protocol's import cache-miss fallback) ─
    //
    // A bulk Picasa import can write thousands of edit logs with no render ever
    // produced for them -- rendering during import would take hours over a large
    // library. These cover the fallback that lets the grid render one on first
    // request instead of 404ing forever.

    /// DB + sidecar + on-disk file for one photo with an edit log already applied
    /// and its DB row's edit_digest set to match, the state a Picasa import leaves
    /// behind. Returns (db, hash, digest, cache_dir).
    fn fixture_edited_file(
        work: &tempfile::TempDir,
        ops: Vec<edits::EditOp>,
    ) -> (Db, String, String, tempfile::TempDir) {
        let pics = work.path().join("pics");
        std::fs::create_dir(&pics).unwrap();
        let bytes = make_test_jpeg(4, 2);
        std::fs::write(pics.join("photo.jpg"), &bytes).unwrap();

        use sha1::{Digest, Sha1};
        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let hash = format!("{:x}", hasher.finalize());
        let digest = edits::edit_digest(&ops);

        let db = Db::open(&work.path().join("test.db")).unwrap();
        let root_id = db.add_root(&pics, None).unwrap();
        let folder_id = db.upsert_folder(root_id, &pics).unwrap();
        db.upsert_files_stat(vec![crate::types::FileStat {
            folder_id,
            name: "photo.jpg".to_owned(),
            size: bytes.len() as i64,
            mtime: 1,
            kind: crate::types::FileKind::SupportedImage,
        }])
        .unwrap();
        let file_id = db.list_files(folder_id).unwrap()[0].id;
        db.set_file_hash(file_id, hash.clone()).unwrap();

        let mut sf = sidecar::SidecarFile::new();
        sf.files.insert(
            "photo.jpg".to_owned(),
            sidecar::SidecarEntry { hash: hash.clone(), edits: Some(ops), ..Default::default() },
        );
        sidecar::save(&pics, &sf).unwrap();

        // Mirrors what import_root (picasa.rs) leaves in the DB cache after a
        // successful edits write: has_edits + a matching edit_digest.
        db.update_file_meta(file_id, folder_id, 0, None, true, Some(digest.clone()), false, None, None, Vec::new(), None, 1).unwrap();

        (db, hash, digest, tempfile::TempDir::new().unwrap())
    }

    #[test]
    fn render_edited_on_demand_matching_digest_renders_requested_size_only() {
        let work = tempfile::TempDir::new().unwrap();
        let (db, hash, digest, cache_dir) =
            fixture_edited_file(&work, vec![edits::EditOp::Rotate { turns: 1 }]);

        let bytes =
            render_edited_on_demand(&db, cache_dir.path(), &hash, scanner::THUMB_SIZE, &digest)
                .expect("matching digest must render");

        // Clockwise quarter turn swaps the 4x2 source to 2x4.
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (2, 4));

        let thumb_path =
            thumbnails::edited_cache_path(cache_dir.path(), &hash, scanner::THUMB_SIZE, &digest);
        assert!(thumb_path.exists(), "the requested class must be cached");
        assert_eq!(std::fs::read(&thumb_path).unwrap(), bytes);

        let view_path = thumbnails::edited_cache_path(
            cache_dir.path(),
            &hash,
            scanner::VIEW_THUMB_SIZE,
            &digest,
        );
        assert!(!view_path.exists(), "only the requested size class is rendered");
    }

    #[test]
    fn render_edited_on_demand_stale_digest_returns_none() {
        let work = tempfile::TempDir::new().unwrap();
        let (db, hash, _digest, cache_dir) =
            fixture_edited_file(&work, vec![edits::EditOp::Rotate { turns: 1 }]);

        let result =
            render_edited_on_demand(&db, cache_dir.path(), &hash, scanner::THUMB_SIZE, "stale00000");
        assert!(result.is_none());

        // Nothing must land in the cache for a request the row doesn't back.
        let thumb_path =
            thumbnails::edited_cache_path(cache_dir.path(), &hash, scanner::THUMB_SIZE, "stale00000");
        assert!(!thumb_path.exists());
    }

    #[test]
    fn render_edited_on_demand_unknown_hash_returns_none() {
        let work = tempfile::TempDir::new().unwrap();
        let (db, _hash, _digest, cache_dir) =
            fixture_edited_file(&work, vec![edits::EditOp::Rotate { turns: 1 }]);

        let unknown_hash = "0000000000000000000000000000000000dead";
        let result =
            render_edited_on_demand(&db, cache_dir.path(), unknown_hash, scanner::THUMB_SIZE, "abc123def456");
        assert!(result.is_none());
    }
}
