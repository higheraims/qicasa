//! Immich connection: non-secret config (`<app_data_dir>/immich.json`), the
//! API key in the OS keyring, and a thin client over the Immich HTTP API.
//!
//! The API key never appears in `immich.json`, the DB, or a log line --
//! every error path below formats around the response body, not the
//! request, so a key echoed back by a bad server still would not leak
//! (nothing in this module logs a request).
//!
//! Every endpoint used here must work under the minimal key scope the app
//! asks the user to grant (asset.read, album.read). Learned live against
//! Immich 2.7.5: `/api/users/me` needs user.read and `/api/server/about`
//! needs server.about, both 403 on a minimal key; `/api/server/version` and
//! `/api/server/ping` are public; the docs' legacy `/api/server-info/version`
//! 404s. Hence: validate via `/api/albums`, version via
//! `/api/server/version`.
//!
//! Album browsing finding, also live (server was Immich 2.7.5 at the time --
//! see the 3.2.2 migration note below for what changed since): `GET
//! /api/albums` and `GET /api/albums/{id}` both needed only `album.read`
//! (confirmed against the server's own OpenAPI doc at `/api/spec.json`,
//! `x-immich-permission` on each path) so the configured key covers them.
//! `GET /api/assets/{id}/thumbnail` needs a DIFFERENT permission,
//! `asset.view` -- not `asset.read` -- and 403s on this key:
//! `{"message":"Missing required permission: asset.view", ...}`. The test
//! instance also had zero albums visible to this key at the time of writing,
//! so the thumbnail success response body was never actually observed; its
//! shape here is taken from the server's own OpenAPI spec
//! (`application/octet-stream`, no fixed format guaranteed) rather than a
//! live sample. `fetch_thumbnail` and the disk cache sniff the returned
//! bytes' magic number rather than trusting a Content-Type, so a mismatch
//! there can't mislabel what gets served to the UI. The user needs to grant
//! `asset.view` on the stored key before thumbnails will load.
//!
//! Import findings, live against Immich 2.7.5 with a populated album (19
//! assets): `GET /api/albums/{id}`'s asset entries carried a `checksum` field
//! the server's OpenAPI schema calls "Base64 encoded SHA1 hash" -- but on
//! that server it did NOT hash the bytes `/original` serves, so the import
//! path ignores it entirely (details in the import section's module note
//! below; still true on 3.2.2, re-checked during the migration below). `GET
//! /api/assets/{id}/original` needs `asset.download` and 403s on this key
//! exactly like `asset.view` did for thumbnails: `{"message":"Missing
//! required permission: asset.download", ...}`. Its 200 response has no
//! documented `Content-Disposition` (verified: none present on a
//! successful-shape check of the spec), so the download filename comes from
//! the asset's own `originalFileName` (`AssetSummary`), already carried from
//! `album_detail`, not from a response header.
//!
//! **3.2.2 migration, live (server upgraded from 2.7.5).** `GET
//! /api/server/version` gained a `prerelease` field (`{"major":3,
//! "minor":2,"patch":2,"prerelease":null}`); serde already ignores unknown
//! fields, so `VersionResponse` needed no change. `GET /api/albums` is
//! unchanged. `GET /api/albums/{id}` no longer returns an `assets` array at
//! all -- confirmed live, its top-level keys are now `albumName`,
//! `albumThumbnailAssetId`, `albumUsers`, `assetCount`, `createdAt`,
//! `description`, `endDate`, `hasSharedLink`, `id`, `isActivityEnabled`,
//! `lastModifiedAssetTimestamp`, `order`, `shared`, `startDate`, `updatedAt`;
//! `/albums/{id}/assets` is PUT/DELETE-only now (membership editing, not
//! reading). `album_detail` reads assets via `POST /api/search/metadata`
//! instead (`albumIds` filter, needs `asset.read`, already granted), paged
//! with `size`/`page` until the response's `nextPage` comes back `null`.
//! Verified live: `size=500` returns all 19 assets in one page (`nextPage:
//! null`); `size=10` pages as `page=1` (10 items, `nextPage: "2"`) then
//! `page=2` (9 items, `nextPage: null`) -- `nextPage` is a JSON *string*
//! holding the next page number, not a number or a boolean. The server's own
//! spec marks `page`/`size`/ `albumIds` on the request and `nextPage`/`total`
//! on the response Deprecated as of v3.2.0 (superseded by a
//! `nextCursor`-based scheme this app doesn't use) -- they still work live,
//! but a future major version could drop them; worth re-checking before the
//! next server upgrade. `GET /api/assets/{id}/thumbnail` now serves
//! `image/webp` rather than JPEG (200, verified live); `sniff_content_type`'s
//! magic-byte sniffing already covers WEBP, so nothing changed there. `GET
//! /api/assets/{id}/original` is byte-identical to the 2.7.5 behavior
//! (verified live: same SHA-1 as before), and its `checksum` field still does
//! not match those bytes, so the import path's decision to ignore it stands
//! unchanged.

use std::path::{Path, PathBuf};

use keyring::Entry;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

// ── Non-secret config (immich.json) ─────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ImmichConfig {
    pub server_url: String,
    /// Recorded on the last successful `immich_test_connection`; cleared
    /// when `server_url` changes since it is unverified for the new host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
}

/// Read `immich.json` at `path`. `Ok(None)` means the file does not exist
/// yet -- unconfigured, not an error.
pub fn load(path: &Path) -> std::io::Result<Option<ImmichConfig>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let config: ImmichConfig = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(config))
}

/// Write `config` atomically: tmp file in the same directory, then rename
/// (same discipline as `albums::save`).
pub fn save(path: &Path, config: &ImmichConfig) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(config)
        .map_err(std::io::Error::other)?;
    let mut tmp = path.to_path_buf();
    tmp.set_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ── API key (OS keyring, never in immich.json/DB/logs) ──────────────────────

const KEYRING_SERVICE: &str = "net.higheraims.qicasa";
const KEYRING_USER: &str = "immich";

/// Store the API key, overwriting any previously stored key.
pub fn set_key(key: &str) -> keyring::Result<()> {
    Entry::new(KEYRING_SERVICE, KEYRING_USER)?.set_password(key)
}

/// Read the stored API key. `Ok(None)` means no key is stored.
///
/// With `QICASA_NO_KEYRING` set (the test and smoke runs of a UI) the OS
/// keyring is never touched: the key is whatever `QICASA_IMMICH_KEY` holds,
/// or absent. That lets a run against a local stand-in server supply a key
/// without a keyring service.
pub fn get_key() -> keyring::Result<Option<String>> {
    if std::env::var_os("QICASA_NO_KEYRING").is_some_and(|v| v != "0" && !v.is_empty()) {
        return Ok(std::env::var("QICASA_IMMICH_KEY").ok().filter(|k| !k.is_empty()));
    }
    match Entry::new(KEYRING_SERVICE, KEYRING_USER)?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Delete the stored API key. Not-found is not an error (already gone),
/// matching `albums::delete`'s convention.
pub fn delete_key() -> keyring::Result<()> {
    match Entry::new(KEYRING_SERVICE, KEYRING_USER)?.delete_credential() {
        Ok(()) => Ok(()),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e),
    }
}

// ── URL joining ──────────────────────────────────────────────────────────────

/// Join a configured base URL and an API path, tolerating a trailing slash
/// on the base (a user pasting either `http://host:2283` or
/// `http://host:2283/` must reach the same endpoint).
pub fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

// ── Response shapes ──────────────────────────────────────────────────────────

/// Result of a successful `immich_test_connection`.
#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub album_count: usize,
    pub version: String,
}

/// `GET /api/server/version`'s response. Verified against a live instance
/// (Immich 2.7.5): `{"major":2,"minor":7,"patch":5}`.
#[derive(Debug, Deserialize)]
struct VersionResponse {
    major: u32,
    minor: u32,
    patch: u32,
}

fn parse_version(body: &str) -> Result<String, String> {
    let v: VersionResponse = serde_json::from_str(body)
        .map_err(|e| format!("parsing server/version response: {e}"))?;
    Ok(format!("{}.{}.{}", v.major, v.minor, v.patch))
}

/// Count the albums in a `GET /api/albums` response. Parsed as a bare JSON
/// array; `list_albums`/`parse_albums` below give the elements a real shape
/// for album browsing -- this one stays as-is since `validate()` only ever
/// needs a count and a looser parse is less likely to break if a field it
/// doesn't use ever changes shape.
fn parse_album_count(body: &str) -> Result<usize, String> {
    let albums: Vec<serde_json::Value> =
        serde_json::from_str(body).map_err(|e| format!("parsing albums response: {e}"))?;
    Ok(albums.len())
}

// ── Albums + assets (remote browsing) ──────────────────────────────

/// One album as shown in the sidebar's Immich section.
///
/// Field names are this app's own convention (snake_case, matching every
/// other row type sent to the UI), not Immich's wire format -- `AlbumWire`
/// below carries the camelCase JSON and `parse_albums` maps one to the other,
/// same split `ImmichConfigView` keeps against `ImmichConfig`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Album {
    pub id: String,
    pub album_name: String,
    pub asset_count: u64,
    /// Asset id for the album's cover thumbnail, when the server has one on
    /// record (`albumThumbnailAssetId` in the live response; `null` for an
    /// album with no assets yet). The sidebar list doesn't render a cover
    /// image, but this is cheap to carry now.
    pub thumbnail_asset_id: Option<String>,
}

/// One asset in an album's `assets` array (`AssetResponseDto` in Immich's
/// OpenAPI spec). Unknown fields (there are dozens -- EXIF, people, stack,
/// etc.) are ignored; this app only needs enough to list and open a remote
/// photo, not edit or organize it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AssetSummary {
    pub id: String,
    /// Raw Immich asset type: `"IMAGE"`, `"VIDEO"`, `"AUDIO"`, or `"OTHER"`
    /// (verified live: search/metadata results were all `"IMAGE"`; the enum
    /// values here are from the server's own OpenAPI spec). Kept as the raw
    /// string -- the read-only grid only needs to tell IMAGE apart from
    /// everything else, and passing the server's own vocabulary through
    /// avoids a second enum to keep in sync with it.
    pub kind: String,
    pub original_file_name: String,
    /// RFC 3339 timestamp string, e.g. `"2026-09-14T09:33:58.000Z"`
    /// (verified live). Passed through as-is; nothing here parses it.
    pub file_created_at: String,
    /// Base64 checksum straight off the wire, carried for reference only. It
    /// decodes to a SHA-1-shaped value but does NOT match the SHA-1 of the
    /// bytes `/original` serves on the test server (verified live; see the
    /// import section's module note), so nothing in this app makes decisions
    /// from it.
    pub checksum: Option<String>,
}

/// An album with its resolved assets, built from `POST
/// /api/search/metadata` (3.2.2 migration, module doc) rather than the old
/// `GET /api/albums/{id}` -- that endpoint stopped returning assets at all
/// as of 3.2.2. `album_name` is intentionally blank: nothing downstream
/// reads it off this struct (`list_albums` already carries the real name
/// for the sidebar), and `album_detail` no longer makes a call that would
/// give it a value. `asset_count` is the number of assets this call
/// actually fetched, not a server-reported total.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AlbumDetail {
    pub id: String,
    pub album_name: String,
    pub asset_count: u64,
    pub assets: Vec<AssetSummary>,
}

/// Wire shape of one element of `GET /api/albums`'s JSON array -- Immich's
/// own camelCase field names. Verified live: the test instance returned `[]`
/// (a key with `album.read` but no albums shared to it), so these field names
/// come from the server's own OpenAPI spec (`AlbumResponseDto` in
/// `/api/spec.json`), not a live sample.
#[derive(Debug, Deserialize)]
struct AlbumWire {
    id: String,
    #[serde(rename = "albumName")]
    album_name: String,
    #[serde(rename = "assetCount")]
    asset_count: u64,
    #[serde(rename = "albumThumbnailAssetId")]
    album_thumbnail_asset_id: Option<String>,
}

/// Wire shape of one asset item, whether from `POST /api/search/metadata`'s
/// `assets.items` array or (pre-3.2.2) `GET /api/albums/{id}`'s `assets`
/// array -- both serve the same `AssetResponseDto`. Field names and value
/// shapes verified live (2.7.5) and re-checked against 3.2.2's
/// `search/metadata` response; unchanged.
#[derive(Debug, Deserialize)]
struct AssetWire {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "originalFileName")]
    original_file_name: String,
    #[serde(rename = "fileCreatedAt")]
    file_created_at: String,
    #[serde(default)]
    checksum: Option<String>,
}

/// Wire shape of `POST /api/search/metadata`'s response envelope (3.2.2
/// migration, module doc): `{"assets": {"items": [...], "nextPage": ...}}`.
/// `albums` (a second top-level key the live response also carries, for a
/// name/description search this app never sends) is ignored -- serde skips
/// unknown fields by default.
#[derive(Debug, Deserialize)]
struct SearchMetadataResponse {
    assets: SearchMetadataAssetsWire,
}

/// The `assets` object inside a `search/metadata` response. `nextPage` is a
/// JSON *string* holding the next page number, or `null` on the last page
/// (verified live, module doc) -- not a number, not a bool. `total` and
/// `count` (this page's item count) are both ignored: neither is needed
/// once the loop in `album_detail` is driven by `nextPage` alone.
#[derive(Debug, Deserialize)]
struct SearchMetadataAssetsWire {
    items: Vec<AssetWire>,
    #[serde(rename = "nextPage", default)]
    next_page: Option<String>,
}

fn parse_albums(body: &str) -> Result<Vec<Album>, String> {
    let wire: Vec<AlbumWire> =
        serde_json::from_str(body).map_err(|e| format!("parsing albums response: {e}"))?;
    Ok(wire
        .into_iter()
        .map(|w| Album {
            id: w.id,
            album_name: w.album_name,
            asset_count: w.asset_count,
            thumbnail_asset_id: w.album_thumbnail_asset_id,
        })
        .collect())
}

/// Parse one page of `POST /api/search/metadata`'s response into this app's
/// `AssetSummary` shape plus the `nextPage` token that tells the caller
/// whether to keep looping (`album_detail` does the looping; this stays a
/// pure per-page parse so it's unit-testable without a mock server).
fn parse_search_metadata_page(body: &str) -> Result<(Vec<AssetSummary>, Option<String>), String> {
    let wire: SearchMetadataResponse =
        serde_json::from_str(body).map_err(|e| format!("parsing search/metadata response: {e}"))?;
    let items = wire
        .assets
        .items
        .into_iter()
        .map(|a| AssetSummary {
            id: a.id,
            kind: a.kind,
            original_file_name: a.original_file_name,
            file_created_at: a.file_created_at,
            checksum: a.checksum,
        })
        .collect();
    Ok((items, wire.assets.next_page))
}

// ── Thumbnail disk cache ─────────────────────────────────────────────────────

/// Disk cache path for a downloaded Immich thumbnail:
/// `<cache_dir>/immich-thumbs/<asset_id>.jpg`.
///
/// The `.jpg` extension is nominal, not a guarantee: the live server 403s
/// this key's permission to fetch a real thumbnail (see the module doc), so
/// the actual encoded format was never observed, and the spec declares the
/// endpoint `application/octet-stream` regardless of format. `sniff_content_type`
/// reads the cached bytes' own magic number to pick the `Content-Type` the
/// thumb:// protocol serves, so a mislabeled extension here never reaches
/// the browser as the wrong type.
pub fn thumb_cache_path(cache_dir: &Path, asset_id: &str) -> PathBuf {
    cache_dir.join("immich-thumbs").join(format!("{asset_id}.jpg"))
}

/// Guess an image `Content-Type` from magic bytes rather than trusting a
/// file extension or a server-supplied header. JPEG and PNG are the
/// unambiguous common cases; WEBP is checked since Immich can be configured
/// to encode thumbnails that way. Anything else defaults to JPEG, Immich's
/// documented default thumbnail format.
pub fn sniff_content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

/// First line of a response body, truncated, for error messages -- avoids
/// dumping an HTML error page from a misconfigured reverse proxy wholesale.
/// Truncates by char count, not byte count, so a multi-byte UTF-8 character
/// straddling the cut point is never split.
fn truncate_body(body: &str) -> String {
    let first_line = body.lines().next().unwrap_or("");
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

// ── HTTP client ──────────────────────────────────────────────────────────────

/// Page size `album_detail` requests from `POST /api/search/metadata`.
/// Server max is 1000 (spec); 500 keeps a typical album (dozens to low
/// hundreds of assets) to one request without pushing the request count up
/// for no reason on a large one.
const SEARCH_METADATA_PAGE_SIZE: u32 = 500;

pub struct ImmichClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl ImmichClient {
    pub fn new(base_url: String, api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self { http, base_url, api_key }
    }

    /// GET `path` and return (status, body text). Never fails on a non-2xx
    /// status -- callers decide what a given status means for their call
    /// (e.g. a 404 on the version endpoint is a fallback trigger, not an
    /// error).
    async fn get(&self, path: &str) -> Result<(reqwest::StatusCode, String), String> {
        let url = join_url(&self.base_url, path);
        let resp = self
            .http
            .get(&url)
            .header("x-api-key", &self.api_key)
            .send()
            .await
            .map_err(|e| format!("connecting to {url}: {e}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("reading response from {url}: {e}"))?;
        Ok((status, body))
    }

    /// POST `path` with a JSON body and return (status, body text). Same
    /// non-fail-on-non-2xx contract as `get`.
    async fn post(&self, path: &str, json: &serde_json::Value) -> Result<(reqwest::StatusCode, String), String> {
        let url = join_url(&self.base_url, path);
        let resp = self
            .http
            .post(&url)
            .header("x-api-key", &self.api_key)
            .json(json)
            .send()
            .await
            .map_err(|e| format!("connecting to {url}: {e}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("reading response from {url}: {e}"))?;
        Ok((status, body))
    }

    /// `GET /api/albums`: confirms the key is valid using a permission the
    /// app's minimal scope (album.read) already has. `GET /api/users/me`
    /// would be the obvious validator but needs `user.read`, which we tell
    /// the user NOT to grant (verified live: 403 "Missing required
    /// permission: user.read" on a minimally scoped key).
    pub async fn validate(&self) -> Result<usize, String> {
        let (status, body) = self.get("/api/albums").await?;
        if !status.is_success() {
            return Err(format!("server returned {status}: {}", truncate_body(&body)));
        }
        parse_album_count(&body)
    }

    /// `GET /api/server/version`. Public on the live test instance (2.7.5),
    /// so it works regardless of key scope. The richer `/api/server/about`
    /// needs the `server.about` permission (verified live: 403 on a minimally
    /// scoped key) and the version number is all we record.
    pub async fn server_version(&self) -> Result<String, String> {
        let (status, body) = self.get("/api/server/version").await?;
        if !status.is_success() {
            return Err(format!("server returned {status}: {}", truncate_body(&body)));
        }
        parse_version(&body)
    }

    /// `GET /api/albums`: the full album list for the sidebar's Immich
    /// section. Needs only `album.read`, verified live against the
    /// server's own OpenAPI spec (module doc).
    pub async fn list_albums(&self) -> Result<Vec<Album>, String> {
        let (status, body) = self.get("/api/albums").await?;
        if !status.is_success() {
            return Err(format!("server returned {status}: {}", truncate_body(&body)));
        }
        parse_albums(&body)
    }

    /// `POST /api/search/metadata` filtered to `album_id`: one album's
    /// resolved assets (3.2.2 migration, module doc -- `GET
    /// /api/albums/{id}` no longer returns them). Needs `asset.read`,
    /// already granted. Pages at `SEARCH_METADATA_PAGE_SIZE` until the
    /// response's `nextPage` comes back `null`; a single-page album (the
    /// common case) costs one request.
    pub async fn album_detail(&self, album_id: &str) -> Result<AlbumDetail, String> {
        let mut assets = Vec::new();
        let mut page: u32 = 1;
        loop {
            let body = serde_json::json!({
                "albumIds": [album_id],
                "size": SEARCH_METADATA_PAGE_SIZE,
                "page": page,
            });
            let (status, text) = self.post("/api/search/metadata", &body).await?;
            if !status.is_success() {
                return Err(format!(
                    "server returned {status} fetching album assets: {}",
                    truncate_body(&text)
                ));
            }
            let (page_assets, next_page) = parse_search_metadata_page(&text)?;
            assets.extend(page_assets);
            match next_page {
                Some(_) => page += 1,
                None => break,
            }
        }
        Ok(AlbumDetail {
            id: album_id.to_owned(),
            album_name: String::new(),
            asset_count: assets.len() as u64,
            assets,
        })
    }

    /// `GET /api/assets/{asset_id}/thumbnail?size=thumbnail`: the asset's
    /// small preview image as raw bytes. Needs `asset.view` -- NOT
    /// `asset.read` -- which the configured key does not currently have
    /// (module doc); this call 403s until the user grants it. Requests the
    /// `thumbnail` size class explicitly rather than relying on an
    /// undocumented default.
    pub async fn fetch_thumbnail(&self, asset_id: &str) -> Result<Vec<u8>, String> {
        let path = format!("/api/assets/{asset_id}/thumbnail?size=thumbnail");
        let url = join_url(&self.base_url, &path);
        let resp = self
            .http
            .get(&url)
            .header("x-api-key", &self.api_key)
            .send()
            .await
            .map_err(|e| format!("connecting to {url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "server returned {status} fetching thumbnail: {}",
                truncate_body(&body)
            ));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| format!("reading thumbnail bytes from {url}: {e}"))
    }

    /// `GET /api/assets/{asset_id}/original`: stream the asset's original
    /// bytes to `dest_path` chunk by chunk (`Response::chunk`, no reqwest
    /// "stream" feature needed) so a multi-ten-MB original never sits fully
    /// in memory, and return the SHA-1 hex digest computed over the same
    /// chunks -- one pass, since `immich_import` needs that hash anyway for
    /// dedup and naming. Needs `asset.download` (module doc); a 403 here
    /// surfaces as a readable error string, same as every other call.
    ///
    /// Leaves whatever was written at `dest_path` in place on error (a
    /// connection drop mid-stream, a write failure) -- the caller owns
    /// cleanup, since it also owns the temp-file-then-rename discipline for
    /// where `dest_path` actually lives.
    pub async fn fetch_original(&self, asset_id: &str, dest_path: &Path) -> Result<String, String> {
        let path = format!("/api/assets/{asset_id}/original");
        let url = join_url(&self.base_url, &path);
        let mut resp = self
            .http
            .get(&url)
            .header("x-api-key", &self.api_key)
            .send()
            .await
            .map_err(|e| format!("connecting to {url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "server returned {status} fetching original: {}",
                truncate_body(&body)
            ));
        }

        let mut file = std::fs::File::create(dest_path)
            .map_err(|e| format!("creating {}: {e}", dest_path.display()))?;
        let mut hasher = Sha1::new();
        use std::io::Write;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("reading original bytes from {url}: {e}"))?
        {
            file.write_all(&chunk).map_err(|e| format!("writing {}: {e}", dest_path.display()))?;
            hasher.update(&chunk);
        }
        Ok(format!("{:x}", hasher.finalize()))
    }
}

// ── Import (importing remote assets into the local library) ───────

// The server's `checksum` field is deliberately NOT used anywhere in this
// import path. Solved by reading Immich v3.2.2 source (its asset service):
// for external-library assets the checksum is sha1("path:" + server-side
// path) -- no file bytes involved -- while uploaded assets get sha1(bytes).
// Discovered the hard way live on 2.7.5: a download-integrity comparison
// against it failed every healthy transfer (19/19 imports "failed" into an
// empty folder), and checksum-based pre-download dedup could never match.
// Dedup therefore always hashes the downloaded bytes, and transport integrity
// rests on reqwest surfacing stream errors. A later version can use the path
// recipe to recognize external-library assets, given a local-root to
// server-root mapping.

/// Content hash of a file already on disk (`crate::file_hash`) -- used only
/// for the rare destination-folder name collision (an unrelated file already
/// sits at the asset's natural name), not for the DB dedup path.
fn hash_file(path: &Path) -> std::io::Result<String> {
    crate::file_hash(path)
}

/// Resolve `dest` to a canonical path and find which of `roots` contains
/// it. An import target must land inside an existing watched root --
/// otherwise the downloaded files would never show up in the library, and
/// there would be no root for `scan_folder` to reconcile against
/// afterwards. Returns the containing root's id and canonical path, plus
/// `dest`'s own canonical form.
pub fn resolve_dest_root(dest: &Path, roots: &[(i64, PathBuf)]) -> Result<(i64, PathBuf, PathBuf), String> {
    if !dest.is_dir() {
        return Err(format!("{} is not a folder", dest.display()));
    }
    let dest_canon =
        dest.canonicalize().map_err(|e| format!("resolving {}: {e}", dest.display()))?;
    for (root_id, root_path) in roots {
        if let Ok(root_canon) = root_path.canonicalize() {
            if dest_canon == root_canon || dest_canon.starts_with(&root_canon) {
                return Ok((*root_id, root_canon, dest_canon));
            }
        }
    }
    Err(format!(
        "{} is not inside a watched folder -- pick a folder under one of your roots",
        dest.display()
    ))
}

/// Where to write a downloaded asset named `filename` inside `dest_dir`,
/// given its already-known SHA-1 hex `incoming_hash`.
///
/// `Ok(None)` means a file with the exact same bytes already sits at the
/// natural name -- nothing to write. `Ok(Some(path))` is the natural name
/// (no collision) or a `(2)`, `(3)`, ... suffix, same collision-naming shape
/// `export::unique_dest_path` uses, but conditioned on the existing file's
/// hash actually differing rather than applied unconditionally.
fn unique_import_dest(
    dest_dir: &Path,
    filename: &str,
    incoming_hash: &str,
) -> std::io::Result<Option<PathBuf>> {
    let candidate = dest_dir.join(filename);
    if !candidate.exists() {
        return Ok(Some(candidate));
    }
    if hash_file(&candidate)? == incoming_hash {
        return Ok(None);
    }

    let path = Path::new(filename);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| filename.to_owned());
    let ext = path.extension().and_then(|e| e.to_str());

    let mut n = 2;
    loop {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        let candidate = dest_dir.join(&candidate_name);
        if !candidate.exists() {
            return Ok(Some(candidate));
        }
        if hash_file(&candidate)? == incoming_hash {
            return Ok(None);
        }
        n += 1;
    }
}

/// One asset queued for import: the fields `import_one` needs, already
/// resolved from a fresh `album_detail` call (`immich_import` builds these
/// rather than trusting UI-supplied metadata).
pub struct ImportItem {
    pub asset_id: String,
    pub original_file_name: String,
}

/// One asset that failed to import, for the report the UI shows.
#[derive(Debug, Clone, Serialize)]
pub struct ImmichImportFailure {
    pub file_name: String,
    pub error: String,
}

/// Tally of one `immich_import` run.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ImmichImportReport {
    pub imported: usize,
    pub skipped: usize,
    /// Video assets not downloaded because the Immich video import
    /// preference is off.
    #[serde(default)]
    pub videos_left_out: usize,
    pub failed: Vec<ImmichImportFailure>,
}

/// Import every item in `items` into `dest_dir`, one at a time (no parallel
/// downloads -- simple, and kind to the server), calling
/// `on_progress(done, total)` once before the batch and once after each
/// item. A per-item failure never aborts the run.
pub async fn import_assets<F: FnMut(usize, usize)>(
    client: &ImmichClient,
    db: &crate::db::Db,
    items: &[ImportItem],
    dest_dir: &Path,
    mut on_progress: F,
) -> ImmichImportReport {
    let total = items.len();
    let mut report = ImmichImportReport::default();
    on_progress(0, total);

    for (i, item) in items.iter().enumerate() {
        import_one(client, db, item, dest_dir, &mut report).await;
        on_progress(i + 1, total);
    }

    report
}

async fn import_one(
    client: &ImmichClient,
    db: &crate::db::Db,
    item: &ImportItem,
    dest_dir: &Path,
    report: &mut ImmichImportReport,
) {
    // Named after the asset id (already unique) so two imports running back
    // to back can never collide on the temp name; a leading dot keeps it
    // out of both classify_extension's media filter and scan_folder's
    // hidden-file skip, so a folder scan racing this download never sees a
    // partial file as a real photo.
    let tmp_path = dest_dir.join(format!(".immich-import-{}.tmp", item.asset_id));
    let downloaded_hash = match client.fetch_original(&item.asset_id, &tmp_path).await {
        // A video is keyed by its partial hash (`video::partial_hash`), the
        // one the scanner will give it once it is renamed into place.
        Ok(_) if crate::video::is_video_name(&item.original_file_name) => match crate::video::partial_hash(&tmp_path) {
            Ok(hash) => hash,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                report.failed.push(ImmichImportFailure { file_name: item.original_file_name.clone(), error: format!("hashing the download: {e}") });
                return;
            }
        },
        Ok(hash) => hash,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.failed.push(ImmichImportFailure { file_name: item.original_file_name.clone(), error: e });
            return;
        }
    };

    // Dedup on the hash of the bytes actually received -- the server's
    // advertised checksum is unusable here (see the module note above), so
    // every asset is downloaded and compared the same way. This is the same
    // SHA-1 this app was always going to compute for the file it indexes.
    match db.find_file_by_hash(downloaded_hash.clone()) {
        Ok(Some(_)) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.skipped += 1;
            return;
        }
        Ok(None) => {}
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.failed.push(ImmichImportFailure {
                file_name: item.original_file_name.clone(),
                error: format!("checking for a duplicate: {e}"),
            });
            return;
        }
    }

    let final_path = match unique_import_dest(dest_dir, &item.original_file_name, &downloaded_hash) {
        Ok(Some(p)) => p,
        Ok(None) => {
            // An identical file is already sitting at the natural name in
            // this destination folder.
            let _ = std::fs::remove_file(&tmp_path);
            report.skipped += 1;
            return;
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.failed.push(ImmichImportFailure {
                file_name: item.original_file_name.clone(),
                error: format!("checking destination folder: {e}"),
            });
            return;
        }
    };

    match std::fs::rename(&tmp_path, &final_path) {
        Ok(()) => report.imported += 1,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.failed.push(ImmichImportFailure {
                file_name: item.original_file_name.clone(),
                error: format!("writing {}: {e}", final_path.display()),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // ── config round-trip ────────────────────────────────────────────────

    #[test]
    fn missing_file_is_unconfigured_not_an_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("immich.json");
        assert_eq!(load(&path).unwrap(), None);
    }

    #[test]
    fn config_round_trips() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("immich.json");

        let config = ImmichConfig {
            server_url: "http://photos.example:2283".to_owned(),
            server_version: Some("1.118.2".to_owned()),
        };
        save(&path, &config).unwrap();

        let loaded = load(&path).unwrap().unwrap();
        assert_eq!(loaded.server_url, config.server_url);
        assert_eq!(loaded.server_version, config.server_version);
    }

    #[test]
    fn atomic_write_leaves_no_tmp_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("immich.json");
        save(&path, &ImmichConfig::default()).unwrap();

        assert!(path.exists());
        assert!(!dir.path().join("immich.json.tmp").exists());
    }

    // ── URL joining ──────────────────────────────────────────────────────

    #[test]
    fn join_url_without_trailing_slash() {
        assert_eq!(
            join_url("http://host:2283", "/api/users/me"),
            "http://host:2283/api/users/me"
        );
    }

    #[test]
    fn join_url_with_trailing_slash() {
        assert_eq!(
            join_url("http://host:2283/", "/api/users/me"),
            "http://host:2283/api/users/me"
        );
    }

    #[test]
    fn join_url_path_without_leading_slash() {
        assert_eq!(join_url("http://host:2283", "api/users/me"), "http://host:2283/api/users/me");
    }

    // ── Response parsing from canned fixtures ──────────────────────────────

    #[test]
    fn parses_albums_fixture() {
        let body = r#"[
            { "id": "a1", "albumName": "Wedding", "assetCount": 24 },
            { "id": "a2", "albumName": "Camping", "assetCount": 7 }
        ]"#;
        assert_eq!(parse_album_count(body).unwrap(), 2);
    }

    #[test]
    fn parses_empty_albums_fixture() {
        assert_eq!(parse_album_count("[]").unwrap(), 0);
    }

    #[test]
    fn parses_version_fixture() {
        // Verbatim from the live instance.
        let body = r#"{"major":2,"minor":7,"patch":5}"#;
        assert_eq!(parse_version(body).unwrap(), "2.7.5");
    }

    #[test]
    fn truncates_long_error_bodies() {
        let long = "x".repeat(400);
        let truncated = truncate_body(&long);
        assert!(truncated.ends_with("..."));
        assert!(truncated.len() < long.len());
    }

    // ── Albums + assets ───────────────────────────────────────────
    // Album shapes are spec-derived (the live instance had no albums visible
    // to the configured key, per the module doc); asset field names and
    // value shapes are copied from a live `search/metadata` result with ids
    // redacted to short placeholders.

    #[test]
    fn parses_albums_list() {
        let body = r#"[
            { "id": "alb-1", "albumName": "Family reunion", "assetCount": 42, "albumThumbnailAssetId": "ast-1" },
            { "id": "alb-2", "albumName": "No cover yet", "assetCount": 0, "albumThumbnailAssetId": null }
        ]"#;
        let albums = parse_albums(body).unwrap();
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].id, "alb-1");
        assert_eq!(albums[0].album_name, "Family reunion");
        assert_eq!(albums[0].asset_count, 42);
        assert_eq!(albums[0].thumbnail_asset_id.as_deref(), Some("ast-1"));
        assert_eq!(albums[1].thumbnail_asset_id, None);
    }

    #[test]
    fn parses_empty_albums_list() {
        assert_eq!(parse_albums("[]").unwrap().len(), 0);
    }

    // ── search/metadata paging (3.2.2 migration) ─────────────────────────
    // Fixtures match the live shape verified against 3.2.2's
    // test album (`POST /api/search/metadata`, ids redacted):
    // {"assets":{"items":[AssetResponseDto...],"total":N,"nextPage":...}}.

    #[test]
    fn parses_search_metadata_last_page() {
        // size=500 covers the whole 19-asset album in one page live;
        // nextPage comes back JSON null.
        let body = r#"{
            "assets": {
                "items": [
                    {
                        "id": "ast-1",
                        "type": "IMAGE",
                        "originalFileName": "photo-0001.jpg",
                        "fileCreatedAt": "2026-09-14T09:33:58.000Z",
                        "checksum": "aOllkWn6WR+htmffsQ2rDUjRAIM="
                    },
                    {
                        "id": "ast-2",
                        "type": "VIDEO",
                        "originalFileName": "clip.mp4",
                        "fileCreatedAt": "2026-09-10T12:00:00.000Z"
                    }
                ],
                "total": 2,
                "count": 2,
                "nextPage": null
            }
        }"#;
        let (assets, next_page) = parse_search_metadata_page(body).unwrap();
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].id, "ast-1");
        assert_eq!(assets[0].kind, "IMAGE");
        assert_eq!(assets[0].original_file_name, "photo-0001.jpg");
        assert_eq!(assets[0].file_created_at, "2026-09-14T09:33:58.000Z");
        assert_eq!(assets[0].checksum.as_deref(), Some("aOllkWn6WR+htmffsQ2rDUjRAIM="));
        assert_eq!(assets[1].kind, "VIDEO");
        assert_eq!(assets[1].checksum, None);
        assert_eq!(next_page, None);
    }

    #[test]
    fn parses_search_metadata_page_with_continuation() {
        // size=10,page=1 against the live 19-asset album returned
        // nextPage: "2" (a string holding the next page number, not a
        // number or bool) -- the exact live shape, item list shortened.
        let body = r#"{
            "assets": {
                "items": [
                    { "id": "ast-1", "type": "IMAGE", "originalFileName": "a.jpg", "fileCreatedAt": "2026-09-14T09:33:58.000Z" }
                ],
                "total": 10,
                "count": 10,
                "nextPage": "2"
            }
        }"#;
        let (assets, next_page) = parse_search_metadata_page(body).unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(next_page, Some("2".to_owned()));
    }

    #[test]
    fn parses_search_metadata_empty_page() {
        let body = r#"{ "assets": { "items": [], "total": 0, "count": 0, "nextPage": null } }"#;
        let (assets, next_page) = parse_search_metadata_page(body).unwrap();
        assert_eq!(assets.len(), 0);
        assert_eq!(next_page, None);
    }

    // ── Dest-inside-root validation ──────────────────────────────

    #[test]
    fn resolve_dest_root_accepts_folder_inside_a_root() {
        let root_dir = TempDir::new().unwrap();
        let sub = root_dir.path().join("2026").join("import");
        std::fs::create_dir_all(&sub).unwrap();

        let root_canon = root_dir.path().canonicalize().unwrap();
        let roots = vec![(1i64, root_dir.path().to_path_buf())];
        let (root_id, resolved_root, resolved_dest) = resolve_dest_root(&sub, &roots).unwrap();
        assert_eq!(root_id, 1);
        assert_eq!(resolved_root, root_canon);
        assert_eq!(resolved_dest, sub.canonicalize().unwrap());
    }

    #[test]
    fn resolve_dest_root_accepts_the_root_itself() {
        let root_dir = TempDir::new().unwrap();
        let roots = vec![(1i64, root_dir.path().to_path_buf())];
        let (root_id, _, _) = resolve_dest_root(root_dir.path(), &roots).unwrap();
        assert_eq!(root_id, 1);
    }

    #[test]
    fn resolve_dest_root_rejects_folder_outside_every_root() {
        let root_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let roots = vec![(1i64, root_dir.path().to_path_buf())];
        let err = resolve_dest_root(outside_dir.path(), &roots).unwrap_err();
        assert!(err.contains("not inside a watched folder"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_dest_root_rejects_a_sibling_folder_that_merely_shares_a_prefix() {
        // "/roots/photos-old" must not match root "/roots/photos" just
        // because one path string is a textual prefix of the other --
        // resolve_dest_root compares canonicalized *path components*
        // (Path::starts_with), not strings.
        let parent = TempDir::new().unwrap();
        let root = parent.path().join("photos");
        let sibling = parent.path().join("photos-old");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        let roots = vec![(1i64, root.clone())];
        let err = resolve_dest_root(&sibling, &roots).unwrap_err();
        assert!(err.contains("not inside a watched folder"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_dest_root_rejects_a_nonexistent_folder() {
        let root_dir = TempDir::new().unwrap();
        let missing = root_dir.path().join("does-not-exist");
        let roots = vec![(1i64, root_dir.path().to_path_buf())];
        assert!(resolve_dest_root(&missing, &roots).is_err());
    }

    // ── Name-collision suffixing ──────────────────────────────────

    #[test]
    fn unique_import_dest_no_collision_uses_natural_name() {
        let dir = TempDir::new().unwrap();
        let path = unique_import_dest(dir.path(), "photo.jpg", "deadbeef").unwrap();
        assert_eq!(path, Some(dir.path().join("photo.jpg")));
    }

    #[test]
    fn unique_import_dest_same_hash_as_existing_file_is_a_noop() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("photo.jpg"), b"same bytes").unwrap();
        let hash = {
            let mut h = Sha1::new();
            h.update(b"same bytes");
            format!("{:x}", h.finalize())
        };
        let path = unique_import_dest(dir.path(), "photo.jpg", &hash).unwrap();
        assert_eq!(path, None);
    }

    #[test]
    fn unique_import_dest_different_hash_gets_a_numeric_suffix() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("photo.jpg"), b"existing file's bytes").unwrap();
        let path = unique_import_dest(dir.path(), "photo.jpg", "not-the-existing-hash").unwrap();
        assert_eq!(path, Some(dir.path().join("photo (2).jpg")));
    }

    #[test]
    fn unique_import_dest_increments_past_multiple_different_collisions() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("photo.jpg"), b"one").unwrap();
        std::fs::write(dir.path().join("photo (2).jpg"), b"two").unwrap();
        let path = unique_import_dest(dir.path(), "photo.jpg", "not-either-hash").unwrap();
        assert_eq!(path, Some(dir.path().join("photo (3).jpg")));
    }

    #[test]
    fn thumb_cache_path_layout() {
        let base = PathBuf::from("/cache");
        let p = thumb_cache_path(&base, "ast-1");
        assert_eq!(p, PathBuf::from("/cache/immich-thumbs/ast-1.jpg"));
    }

    #[test]
    fn sniffs_jpeg_magic_bytes() {
        assert_eq!(sniff_content_type(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
    }

    #[test]
    fn sniffs_png_magic_bytes() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        assert_eq!(sniff_content_type(&png), "image/png");
    }

    #[test]
    fn sniffs_webp_magic_bytes() {
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&[0, 0, 0, 0]); // chunk size, irrelevant here
        webp.extend_from_slice(b"WEBP");
        assert_eq!(sniff_content_type(&webp), "image/webp");
    }

    #[test]
    fn sniffs_unknown_bytes_as_jpeg_default() {
        assert_eq!(sniff_content_type(b"not an image"), "image/jpeg");
    }
}
