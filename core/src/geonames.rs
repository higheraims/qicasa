//! Offline place names: the nearest town to a coordinate, from GeoNames'
//! `cities1000` table (every place with 1,000+ people, CC BY 4.0) compiled by
//! `build.rs` into a compact binary and embedded here. No network, no key, no
//! consent dialog: "Near Sydney, New South Wales (AU)" is on screen as soon
//! as a photo has coordinates.
//!
//! The data files are fetched by `scripts/fetch-geonames.sh` into
//! `core/data/` (gitignored, like the face models). Unlike the models,
//! a missing table is not a build error: `build.rs` embeds an empty table
//! and `nearest` answers `None`, so a contributor without the download still
//! gets a working app, minus the names.
//!
//! Binary layout (little-endian), written by `build.rs::build_geonames`:
//! `u32 count`, then per record `f32 lat, f32 lon, [u8; 2] country,
//! u16 name_len, name, u16 admin1_len, admin1`, records sorted by `lat`.
//! A lookup binary-searches the latitude band around the query and widens it
//! until something is within range, then takes the closest by haversine.

use std::sync::OnceLock;

use serde::Serialize;

static TABLE_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cities.bin"));

/// Nothing further than this counts as "near"; a photo at sea or in the
/// outback gets coordinates only.
pub const MAX_KM: f64 = 200.0;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlaceName {
    pub name: String,
    pub admin1: Option<String>,
    /// ISO 3166-1 alpha-2.
    pub country: String,
    pub distance_km: f64,
}

struct Record {
    lat: f32,
    lon: f32,
    country: [u8; 2],
    name: String,
    admin1: String,
}

struct Table {
    /// Sorted by `lat` ascending (build.rs guarantees it; `load` re-sorts
    /// anyway so a hand-made table in a test can be in any order).
    records: Vec<Record>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| parse(TABLE_BYTES).unwrap_or(Table { records: Vec::new() }))
}

fn parse(bytes: &[u8]) -> Option<Table> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> Option<&[u8]> {
        let s = bytes.get(*pos..*pos + n)?;
        *pos += n;
        Some(s)
    };
    let count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().ok()?) as usize;
    let mut records = Vec::with_capacity(count);
    for _ in 0..count {
        let lat = f32::from_le_bytes(take(&mut pos, 4)?.try_into().ok()?);
        let lon = f32::from_le_bytes(take(&mut pos, 4)?.try_into().ok()?);
        let country: [u8; 2] = take(&mut pos, 2)?.try_into().ok()?;
        let name_len = u16::from_le_bytes(take(&mut pos, 2)?.try_into().ok()?) as usize;
        let name = String::from_utf8_lossy(take(&mut pos, name_len)?).into_owned();
        let admin1_len = u16::from_le_bytes(take(&mut pos, 2)?.try_into().ok()?) as usize;
        let admin1 = String::from_utf8_lossy(take(&mut pos, admin1_len)?).into_owned();
        records.push(Record { lat, lon, country, name, admin1 });
    }
    records.sort_by(|a, b| a.lat.total_cmp(&b.lat));
    Some(Table { records })
}

/// Great-circle distance in km.
fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6371.0 * a.sqrt().asin()
}

/// The nearest table entry within [`MAX_KM`] of `(lat, lon)`, or `None`.
pub fn nearest(lat: f64, lon: f64) -> Option<PlaceName> {
    nearest_in(table(), lat, lon)
}

fn nearest_in(t: &Table, lat: f64, lon: f64) -> Option<PlaceName> {
    if t.records.is_empty() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    // One degree of latitude is ~111 km, so MAX_KM is under 2 degrees;
    // the band is widened in steps so a dense area is answered from a thin
    // slice and a sparse one still finds its one town.
    let mut best: Option<(f64, &Record)> = None;
    for band_deg in [0.25f64, 1.0, 2.0] {
        let lo = t.records.partition_point(|r| (r.lat as f64) < lat - band_deg);
        let hi = t.records.partition_point(|r| (r.lat as f64) <= lat + band_deg);
        // Longitude degrees shrink with latitude; be generous rather than exact.
        let lon_band = band_deg / lat.to_radians().cos().abs().max(0.05);
        for r in &t.records[lo..hi] {
            let dlon = ((r.lon as f64 - lon + 540.0) % 360.0 - 180.0).abs();
            if dlon > lon_band {
                continue;
            }
            let d = haversine_km(lat, lon, r.lat as f64, r.lon as f64);
            if best.is_none_or(|(b, _)| d < b) {
                best = Some((d, r));
            }
        }
        if best.is_some() {
            break;
        }
    }
    let (d, r) = best?;
    if d > MAX_KM {
        return None;
    }
    Some(PlaceName {
        name: r.name.clone(),
        admin1: if r.admin1.is_empty() { None } else { Some(r.admin1.clone()) },
        country: String::from_utf8_lossy(&r.country).into_owned(),
        distance_km: (d * 10.0).round() / 10.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(lat: f32, lon: f32, cc: &str, name: &str, admin1: &str) -> Record {
        Record { lat, lon, country: cc.as_bytes().try_into().unwrap(), name: name.into(), admin1: admin1.into() }
    }

    fn table() -> Table {
        let mut t = Table {
            records: vec![
                rec(-33.8688, 151.2093, "AU", "Sydney", "New South Wales"),
                rec(-37.8136, 144.9631, "AU", "Melbourne", "Victoria"),
                rec(51.5074, -0.1278, "GB", "London", "England"),
                rec(64.1466, -21.9426, "IS", "Reykjavik", ""),
                rec(-0.0, 179.9, "XX", "Dateline East", ""),
            ],
        };
        t.records.sort_by(|a, b| a.lat.total_cmp(&b.lat));
        t
    }

    #[test]
    fn picks_the_closest_town_and_reports_distance() {
        let p = nearest_in(&table(), -33.9, 151.1).unwrap();
        assert_eq!(p.name, "Sydney");
        assert_eq!(p.admin1.as_deref(), Some("New South Wales"));
        assert_eq!(p.country, "AU");
        assert!(p.distance_km > 5.0 && p.distance_km < 15.0, "{}", p.distance_km);
    }

    #[test]
    fn empty_admin1_becomes_none_and_far_away_is_none() {
        let p = nearest_in(&table(), 64.0, -22.0).unwrap();
        assert_eq!(p.name, "Reykjavik");
        assert_eq!(p.admin1, None);
        // Mid-Pacific: nothing within MAX_KM.
        assert_eq!(nearest_in(&table(), -20.0, -140.0), None);
        // Garbage coordinates.
        assert_eq!(nearest_in(&table(), 91.0, 0.0), None);
    }

    #[test]
    fn longitude_wraps_at_the_dateline() {
        let p = nearest_in(&table(), 0.1, -179.95).unwrap();
        assert_eq!(p.name, "Dateline East");
    }

    /// Meaningful only on a build with `data/cities1000.txt` present; a
    /// contributor without the download gets an empty table and a pass.
    #[test]
    fn bundled_table_answers_sydney_when_present() {
        let t = super::table();
        if t.records.is_empty() {
            eprintln!("geonames: empty table, skipping (run scripts/fetch-geonames.sh)");
            return;
        }
        assert!(t.records.len() > 100_000, "cities1000 has >100k places, got {}", t.records.len());
        let p = nearest(-33.8688, 151.2093).expect("Sydney");
        assert_eq!(p.name, "Sydney");
        assert_eq!(p.country, "AU");
        assert_eq!(p.admin1.as_deref(), Some("New South Wales"));
        assert!(p.distance_km < 2.0, "{}", p.distance_km);
        assert!(nearest(-20.0, -140.0).is_none(), "mid-Pacific has no town within MAX_KM");
    }

    #[test]
    fn round_trips_the_binary_layout() {
        let t = table();
        let mut bytes = (t.records.len() as u32).to_le_bytes().to_vec();
        for r in &t.records {
            bytes.extend(r.lat.to_le_bytes());
            bytes.extend(r.lon.to_le_bytes());
            bytes.extend(r.country);
            bytes.extend((r.name.len() as u16).to_le_bytes());
            bytes.extend(r.name.as_bytes());
            bytes.extend((r.admin1.len() as u16).to_le_bytes());
            bytes.extend(r.admin1.as_bytes());
        }
        let parsed = parse(&bytes).unwrap();
        assert_eq!(parsed.records.len(), 5);
        assert_eq!(nearest_in(&parsed, 51.5, -0.1).unwrap().name, "London");
        assert!(parse(&bytes[..bytes.len() - 3]).is_none(), "a truncated table is rejected, not misread");
    }
}
