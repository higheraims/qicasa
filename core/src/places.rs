//! Places: map tile settings and the caching `tiles://` server behind the map
//! pane.
//!
//! Tiles are fetched by this process, never by the UI layer, so the app can
//! do what the OpenStreetMap tile policy asks of it: identify itself with a
//! real User-Agent, cache for at least seven days, and fetch only what a user
//! is looking at (there is no prefetch anywhere). Online tiles are off by
//! default -- a tile request tells the tile server roughly where the user's
//! photos are -- and until they are enabled every tile is a transparent
//! square, so the pane shows pins over a blank grid.
//!
//! The User-Agent is assembled at build time from Cargo's package metadata
//! (`qicasa/<version> (<authors>)`), the same in a development run and in a
//! release build, so nothing about it lives in the source as a literal.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use crate::reply::{Cache, Reply};

/// Sent with every tile request, e.g.
/// `qicasa/0.1.0 (Higher Aims <qicasa@higheraims.net>)`.
pub const TILE_USER_AGENT: &str =
    concat!("qicasa/", env!("CARGO_PKG_VERSION"), " (", env!("CARGO_PKG_AUTHORS"), ")");

/// How long a cached tile is served without asking the server again. The
/// OSM policy's floor is seven days; a basemap changes slowly.
const TILE_MAX_AGE_SECS: u64 = 7 * 24 * 3600;

static BLANK_TILE: &[u8] = include_bytes!("../assets/blank-tile.png");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlacesConfig {
    /// Fetch tiles from `tile_url` at all. Off until the user says so.
    #[serde(default)]
    pub online_tiles: bool,
    /// `{z}`, `{x}`, `{y}` (and an optional `{s}` subdomain, filled with
    /// `a`) template. The OSM default can be swapped for a self-hosted or
    /// keyed provider without an update, as the OSM and Nominatim policies
    /// ask of desktop apps.
    #[serde(default = "default_tile_url")]
    pub tile_url: String,
    /// Always visible on the map, bottom-right.
    #[serde(default = "default_attribution")]
    pub attribution: String,
    /// Forward geocoding endpoint; configurable for the same reason. Used
    /// only by `search`, and only while `online_tiles` is on.
    #[serde(default = "default_nominatim_url")]
    pub nominatim_url: String,
}

fn default_tile_url() -> String {
    "https://tile.openstreetmap.org/{z}/{x}/{y}.png".to_string()
}
fn default_attribution() -> String {
    "© OpenStreetMap contributors".to_string()
}
fn default_nominatim_url() -> String {
    "https://nominatim.openstreetmap.org".to_string()
}

impl Default for PlacesConfig {
    fn default() -> Self {
        Self {
            online_tiles: false,
            tile_url: default_tile_url(),
            attribution: default_attribution(),
            nominatim_url: default_nominatim_url(),
        }
    }
}

pub fn load_config(path: &Path) -> std::io::Result<Option<PlacesConfig>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let config: PlacesConfig = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(config))
}

/// Atomic write, same discipline as `faces::save_config`.
pub fn save_config(path: &Path, config: &PlacesConfig) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(config).map_err(std::io::Error::other)?;
    let mut tmp = path.to_path_buf();
    tmp.set_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// `/{z}/{x}/{y}` or `/{z}/{x}/{y}.png` -> (z, x, y), bounds-checked.
pub fn parse_tile_path(path: &str) -> Option<(u8, u32, u32)> {
    let trimmed = path.trim_start_matches('/').trim_end_matches(".png");
    let mut it = trimmed.split('/');
    let z: u8 = it.next()?.parse().ok()?;
    let x: u32 = it.next()?.parse().ok()?;
    let y: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || z > 20 {
        return None;
    }
    let n = 1u32 << z;
    (x < n && y < n).then_some((z, x, y))
}

pub fn tile_cache_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("tiles")
}

fn tile_path(cache_dir: &Path, z: u8, x: u32, y: u32) -> PathBuf {
    tile_cache_dir(cache_dir).join(z.to_string()).join(x.to_string()).join(format!("{y}.png"))
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(TILE_USER_AGENT)
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_default()
    })
}

/// Serve one tile: from the disk cache when present; otherwise a blank
/// (200, `no-store`) while online tiles are off, or a fetch from
/// `tile_url` with the build-time User-Agent that is cached on success
/// and answers 503 on failure (so the pane can show its offline banner).
pub async fn serve_tile(cache_dir: &Path, config: &PlacesConfig, path: &str) -> Reply {
    let Some((z, x, y)) = parse_tile_path(path) else {
        return Reply::missing(404, "not a tile path");
    };
    let cached = tile_path(cache_dir, z, x, y);
    if let Ok(bytes) = std::fs::read(&cached) {
        return Reply::png(bytes, Cache::MaxAge(TILE_MAX_AGE_SECS));
    }
    if !config.online_tiles {
        return Reply::png(BLANK_TILE.to_vec(), Cache::NoStore);
    }
    let url = config
        .tile_url
        .replace("{z}", &z.to_string())
        .replace("{x}", &x.to_string())
        .replace("{y}", &y.to_string())
        .replace("{s}", "a");
    let bytes = match http_client().get(&url).send().await {
        Ok(resp) if resp.status().is_success() => match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                eprintln!("[tiles] {url}: body error: {e}");
                return Reply::missing(503, "tile fetch failed");
            }
        },
        Ok(resp) => {
            eprintln!("[tiles] {url}: HTTP {}", resp.status());
            return Reply::missing(503, "tile fetch failed");
        }
        Err(e) => {
            eprintln!("[tiles] {url}: {e}");
            return Reply::missing(503, "tile fetch failed");
        }
    };
    if let Some(parent) = cached.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = cached.with_extension("png.tmp");
    if std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &cached)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Reply::png(bytes, Cache::MaxAge(TILE_MAX_AGE_SECS))
}

/// One Nominatim hit for the pane's search box.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SearchHit {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

/// Nominatim's usage policy allows one request a second; the pane sends one
/// per Enter, and this refuses a second inside the window rather than queue.
const SEARCH_MIN_GAP_MS: u64 = 1000;
static LAST_SEARCH_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `<endpoint>/search?q=..&format=jsonv2&limit=5`.
fn search_url(endpoint: &str, q: &str) -> Result<String, String> {
    let base = format!("{}/search", endpoint.trim_end_matches('/'));
    reqwest::Url::parse_with_params(&base, [("q", q), ("format", "jsonv2"), ("limit", "5")])
        .map(String::from)
        .map_err(|e| format!("bad Nominatim endpoint: {e}"))
}

/// Parse a jsonv2 reply: lat/lon arrive as strings, entries without usable
/// coordinates are dropped.
fn parse_search(body: &[u8]) -> Result<Vec<SearchHit>, String> {
    #[derive(Deserialize)]
    struct Raw {
        display_name: String,
        lat: String,
        lon: String,
    }
    let raw: Vec<Raw> = serde_json::from_slice(body).map_err(|e| format!("unreadable reply: {e}"))?;
    Ok(raw
        .into_iter()
        .filter_map(|r| {
            let (lat, lon) = (r.lat.parse::<f64>().ok()?, r.lon.parse::<f64>().ok()?);
            ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon))
                .then_some(SearchHit { name: r.display_name, lat, lon })
        })
        .collect())
}

/// Look a typed place name up on Nominatim with the build-time User-Agent.
/// Refused unless online tiles are enabled (the same opt-in as the tile
/// proxy: a query tells the server where the user is looking).
pub async fn search(config: &PlacesConfig, q: &str) -> Result<Vec<SearchHit>, String> {
    if !config.online_tiles {
        return Err("Place search needs online map tiles: turn on Places > online first.".to_string());
    }
    let q = q.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let url = search_url(&config.nominatim_url, q)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_SEARCH_MS.swap(now, std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < SEARCH_MIN_GAP_MS {
        return Err("One search per second, please wait a moment.".to_string());
    }
    let resp = http_client().get(&url).send().await.map_err(|e| {
        eprintln!("[nominatim] {url}: {e}");
        format!("Place search unavailable: {e}")
    })?;
    if !resp.status().is_success() {
        eprintln!("[nominatim] {url}: HTTP {}", resp.status());
        return Err(format!("Place search unavailable: HTTP {}", resp.status()));
    }
    let body = resp.bytes().await.map_err(|e| format!("Place search unavailable: {e}"))?;
    parse_search(&body)
}

/// `(bytes, files)` under the tile cache.
pub fn cache_info(cache_dir: &Path) -> (u64, u64) {
    fn walk(dir: &Path, acc: &mut (u64, u64)) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, acc);
            } else if let Ok(m) = p.metadata() {
                acc.0 += m.len();
                acc.1 += 1;
            }
        }
    }
    let mut acc = (0, 0);
    walk(&tile_cache_dir(cache_dir), &mut acc);
    acc
}

pub fn clear_cache(cache_dir: &Path) -> std::io::Result<()> {
    let dir = tile_cache_dir(cache_dir);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_comes_from_cargo_metadata() {
        assert!(TILE_USER_AGENT.starts_with("qicasa/"), "{TILE_USER_AGENT}");
        assert!(TILE_USER_AGENT.contains('@'), "authors must carry a contact: {TILE_USER_AGENT}");
    }

    #[test]
    fn tile_paths_parse_and_bounds_check() {
        assert_eq!(parse_tile_path("/3/4/5"), Some((3, 4, 5)));
        assert_eq!(parse_tile_path("/3/4/5.png"), Some((3, 4, 5)));
        assert_eq!(parse_tile_path("/3/8/5"), None, "x out of range for z=3");
        assert_eq!(parse_tile_path("/21/0/0"), None);
        assert_eq!(parse_tile_path("/a/b/c"), None);
        assert_eq!(parse_tile_path("/1/0/0/0"), None);
    }

    #[tokio::test]
    async fn offline_serves_blank_and_cache_is_served_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let cfg = PlacesConfig::default();
        let r = serve_tile(dir.path(), &cfg, "/2/1/1").await;
        assert_eq!(r, Reply::png(BLANK_TILE.to_vec(), Cache::NoStore));
        let p = tile_path(dir.path(), 2, 1, 1);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"PNGDATA").unwrap();
        let r = serve_tile(dir.path(), &cfg, "/2/1/1").await;
        assert_eq!(r, Reply::png(b"PNGDATA".to_vec(), Cache::MaxAge(604800)));
        assert_eq!(cache_info(dir.path()), (7, 1));
        clear_cache(dir.path()).unwrap();
        assert_eq!(cache_info(dir.path()), (0, 0));
        assert!(matches!(serve_tile(dir.path(), &cfg, "/nope").await, Reply::Missing { status: 404, .. }));
    }

    #[test]
    fn search_url_encodes_query_and_parses_hits() {
        let u = search_url("https://example.test/", "São Paulo & co").unwrap();
        assert!(u.starts_with("https://example.test/search?q=S%C3%A3o+Paulo+%26+co&format=jsonv2&limit=5"), "{u}");
        let hits = parse_search(
            br#"[{"display_name":"Sydney, NSW","lat":"-33.8698","lon":"151.2083"},
                {"display_name":"Bad","lat":"x","lon":"1"},{"display_name":"Far","lat":"95","lon":"1"}]"#,
        )
        .unwrap();
        assert_eq!(hits, vec![SearchHit { name: "Sydney, NSW".into(), lat: -33.8698, lon: 151.2083 }]);
        assert!(parse_search(b"nope").is_err());
    }

    #[tokio::test]
    async fn search_refused_while_tiles_are_off() {
        let r = search(&PlacesConfig::default(), "sydney").await;
        assert!(r.unwrap_err().contains("online"));
    }

    #[test]
    fn config_round_trips_with_defaults() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("places.json");
        assert!(load_config(&p).unwrap().is_none());
        let c = PlacesConfig { online_tiles: true, ..PlacesConfig::default() };
        save_config(&p, &c).unwrap();
        assert_eq!(load_config(&p).unwrap().unwrap(), c);
        let old: PlacesConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old, PlacesConfig::default());
    }
}
