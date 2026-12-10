//! Marker clustering as Leaflet.markercluster does it for this pane (`maxClusterRadius` 50):
//! at an integer zoom, photos whose world pixels share a 50 px cell become one cluster
//! showing a count. Results depend on the zoom level only, never on the pan, so they are
//! computed once per level and kept.

use std::collections::HashMap;

use super::mercator::project;

pub const RADIUS_PX: f64 = 50.0;

/// A located photo.
#[derive(Clone, Debug, PartialEq)]
pub struct Pin {
    pub id: i64,
    pub lat: f64,
    pub lon: f64,
    /// A user-set location: it can be dragged and removed. EXIF locations are the camera's record.
    pub movable: bool,
}

/// What one cell of the grid draws.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// Index into the pin list.
    Pin(usize),
    Cluster(Group),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub lat: f64,
    pub lon: f64,
    pub count: usize,
    pub south_west: (f64, f64),
    pub north_east: (f64, f64),
    /// Indexes into the pin list, in pin order.
    pub members: Vec<usize>,
}

pub fn cluster(pins: &[Pin], zoom: u8) -> Vec<Item> {
    let mut cells: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (i, p) in pins.iter().enumerate() {
        let (x, y) = project(p.lat, p.lon, zoom as f64);
        cells.entry(((x / RADIUS_PX).floor() as i64, (y / RADIUS_PX).floor() as i64)).or_default().push(i);
    }
    let mut keys: Vec<(i64, i64)> = cells.keys().copied().collect();
    keys.sort_unstable();
    keys.into_iter()
        .map(|k| {
            let members = &cells[&k];
            if let [only] = members.as_slice() {
                return Item::Pin(*only);
            }
            let n = members.len() as f64;
            let (mut lat, mut lon) = (0.0, 0.0);
            let (mut sw, mut ne) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
            for &i in members {
                let p = &pins[i];
                lat += p.lat / n;
                lon += p.lon / n;
                sw = (sw.0.min(p.lat), sw.1.min(p.lon));
                ne = (ne.0.max(p.lat), ne.1.max(p.lon));
            }
            Item::Cluster(Group { lat, lon, count: members.len(), south_west: sw, north_east: ne, members: members.clone() })
        })
        .collect()
}

/// The cluster zooming cannot take apart: its pins are still one cluster at the deepest zoom
/// (`bottomCluster._zoom === maxZoom` with every child in it). Clicking such a cluster fans its
/// pins out instead of zooming.
pub fn unsplittable(pins: &[Pin], members: &[usize], max_zoom: u8) -> bool {
    let subset: Vec<Pin> = members.iter().map(|&i| pins[i].clone()).collect();
    matches!(cluster(&subset, max_zoom).as_slice(), [Item::Cluster(g)] if g.count == members.len())
}

/// The small, medium and large tiers of markercluster's default styling: the outer
/// and inner circle colours (RGBA) by size.
pub fn tier(count: usize) -> ([u8; 4], [u8; 4]) {
    if count < 10 {
        ([181, 226, 140, 153], [110, 204, 57, 153])
    } else if count < 100 {
        ([241, 211, 87, 153], [240, 194, 12, 153])
    } else {
        ([253, 156, 115, 153], [241, 128, 23, 153])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(id: i64, lat: f64, lon: f64) -> Pin {
        Pin { id, lat, lon, movable: false }
    }

    #[test]
    fn near_photos_merge_at_a_low_zoom_and_split_at_a_high_one() {
        let pins = [pin(1, 51.5000, -0.1200), pin(2, 51.5010, -0.1190), pin(3, -33.9, 151.2)];
        let low = cluster(&pins, 5);
        assert_eq!(low.len(), 2);
        assert!(low.iter().any(|i| matches!(i, Item::Cluster(g) if g.count == 2)));
        let high = cluster(&pins, 18);
        assert_eq!(high.len(), 3);
        assert!(high.iter().all(|i| matches!(i, Item::Pin(_))));
    }

    #[test]
    fn a_cluster_knows_its_bounds_and_centre() {
        let pins = [pin(1, 10.0, 20.0), pin(2, 10.2, 20.2)];
        let Item::Cluster(g) = &cluster(&pins, 2)[0] else { panic!("one cluster expected") };
        assert_eq!(g.count, 2);
        assert_eq!(g.south_west, (10.0, 20.0));
        assert_eq!(g.north_east, (10.2, 20.2));
        assert!((g.lat - 10.1).abs() < 1e-9 && (g.lon - 20.1).abs() < 1e-9);
    }

    #[test]
    fn colour_tiers_follow_the_count() {
        assert_eq!(tier(2).1, [110, 204, 57, 153]);
        assert_eq!(tier(10).1, [240, 194, 12, 153]);
        assert_eq!(tier(100).1, [241, 128, 23, 153]);
    }

    #[test]
    fn photos_on_one_spot_stay_one_cluster_at_every_zoom_and_cannot_be_split() {
        let pins = [pin(1, 51.5, -0.12), pin(2, 51.5, -0.12), pin(3, 51.5, -0.12)];
        for z in 1..=19 {
            assert!(matches!(cluster(&pins, z).as_slice(), [Item::Cluster(g)] if g.count == 3 && g.members == [0, 1, 2]), "zoom {z}");
        }
        assert!(unsplittable(&pins, &[0, 1, 2], 19));
    }

    #[test]
    fn a_cluster_that_deeper_zoom_separates_is_zoomed_not_fanned() {
        let pins = [pin(1, 51.5000, -0.1200), pin(2, 51.5010, -0.1190)];
        let Item::Cluster(g) = &cluster(&pins, 5)[0] else { panic!("one cluster expected") };
        assert!(!unsplittable(&pins, &g.members, 19));
    }

    #[test]
    fn no_pins_no_items() {
        assert!(cluster(&[], 3).is_empty());
    }
}
