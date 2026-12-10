//! Web Mercator maths for the slippy map: degrees to world pixels at a (possibly
//! fractional) zoom, and back. A tile is `TILE` world pixels wide at the zoom of its level, so
//! the whole world is `TILE * 2^zoom` pixels square, with (0, 0) at the north-west corner.

/// Latitude the projection is cut off at, where the world becomes a square.
pub const MAX_LAT: f64 = 85.051_128_779_806_59;
pub const TILE: f64 = 256.0;

pub fn world_size(zoom: f64) -> f64 {
    TILE * 2f64.powf(zoom)
}

/// World pixel of a position at `zoom`. Latitude is clamped to the projection's limit.
pub fn project(lat: f64, lon: f64, zoom: f64) -> (f64, f64) {
    let size = world_size(zoom);
    let lat = lat.clamp(-MAX_LAT, MAX_LAT).to_radians();
    let x = (lon + 180.0) / 360.0 * size;
    let y = (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0 * size;
    (x, y)
}

/// The position under a world pixel at `zoom`, with the longitude wrapped into [-180, 180).
pub fn unproject(x: f64, y: f64, zoom: f64) -> (f64, f64) {
    let size = world_size(zoom);
    let lon = wrap_lon(x / size * 360.0 - 180.0);
    let n = std::f64::consts::PI * (1.0 - 2.0 * y / size);
    let lat = n.sinh().atan().to_degrees().clamp(-MAX_LAT, MAX_LAT);
    (lat, lon)
}

/// A longitude brought into [-180, 180).
pub fn wrap_lon(lon: f64) -> f64 {
    (lon + 180.0).rem_euclid(360.0) - 180.0
}

/// The tile column or row holding world pixel `v`, wrapped for columns by the caller.
pub fn tile_index(v: f64) -> i64 {
    (v / TILE).floor() as i64
}

/// The largest zoom (at most `max`, at least `min`) at which a box of world pixels at zoom 0
/// still fits in a view of `view` pixels: `fitBounds` without Leaflet's integer snap.
pub fn fit_zoom(south_west: (f64, f64), north_east: (f64, f64), view: (f64, f64), min: f64, max: f64) -> f64 {
    let (x0, y1) = project(south_west.0, south_west.1, 0.0);
    let (x1, y0) = project(north_east.0, north_east.1, 0.0);
    let (w, h) = ((x1 - x0).abs().max(1e-9), (y1 - y0).abs().max(1e-9));
    let z = (view.0 / w).min(view.1 / h).log2();
    z.clamp(min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() < eps
    }

    #[test]
    fn origin_is_the_middle_of_the_world() {
        let (x, y) = project(0.0, 0.0, 0.0);
        assert!(close(x, 128.0, 1e-9) && close(y, 128.0, 1e-9));
    }

    #[test]
    fn corners_of_the_world() {
        let (x, y) = project(MAX_LAT, -180.0, 3.0);
        assert!(close(x, 0.0, 1e-9) && close(y, 0.0, 1e-6));
        let (x, y) = project(-MAX_LAT, 180.0, 3.0);
        let size = world_size(3.0);
        assert!(close(x, size, 1e-9) && close(y, size, 1e-6));
    }

    #[test]
    fn project_then_unproject_round_trips() {
        for &(lat, lon, z) in &[(51.5, -0.12, 10.0), (-33.9, 151.2, 7.5), (0.0, 0.0, 1.0), (64.1, -21.9, 19.0), (-80.0, 179.9, 4.25)] {
            let (x, y) = project(lat, lon, z);
            let (la, lo) = unproject(x, y, z);
            assert!(close(la, lat, 1e-7) && close(lo, lon, 1e-7), "{lat},{lon} -> {la},{lo}");
        }
    }

    #[test]
    fn a_zoom_step_doubles_the_pixels() {
        let (x1, y1) = project(48.0, 11.0, 5.0);
        let (x2, y2) = project(48.0, 11.0, 6.0);
        assert!(close(x2, x1 * 2.0, 1e-6) && close(y2, y1 * 2.0, 1e-6));
    }

    #[test]
    fn latitude_is_clamped_to_the_projection() {
        assert_eq!(project(90.0, 0.0, 2.0), project(MAX_LAT, 0.0, 2.0));
    }

    #[test]
    fn longitude_wraps() {
        assert!(close(wrap_lon(190.0), -170.0, 1e-9));
        assert!(close(wrap_lon(-190.0), 170.0, 1e-9));
        assert!(close(wrap_lon(180.0), -180.0, 1e-9));
        assert!(close(wrap_lon(0.0), 0.0, 1e-9));
        // A pixel one world to the right is the same place.
        let (_, lon) = unproject(world_size(2.0) * 1.25, 100.0, 2.0);
        assert!(close(lon, -90.0, 1e-9));
    }

    #[test]
    fn tile_indices_floor_negative_pixels() {
        assert_eq!(tile_index(0.0), 0);
        assert_eq!(tile_index(255.9), 0);
        assert_eq!(tile_index(256.0), 1);
        assert_eq!(tile_index(-0.1), -1);
    }

    #[test]
    fn known_tile() {
        // Zoom 10 tile column and row of a well known point (51.5, -0.12): x 511, y 340.
        let (x, y) = project(51.5, -0.12, 10.0);
        assert_eq!((tile_index(x), tile_index(y)), (511, 340));
    }

    #[test]
    fn fit_zoom_is_limited_and_fits() {
        let z = fit_zoom((10.0, 10.0), (11.0, 11.0), (400.0, 400.0), 1.0, 14.0);
        let (x0, y1) = project(10.0, 10.0, z);
        let (x1, y0) = project(11.0, 11.0, z);
        assert!((x1 - x0) <= 400.0 + 1e-6 && (y1 - y0) <= 400.0 + 1e-6);
        // One point: the cap applies.
        assert_eq!(fit_zoom((10.0, 10.0), (10.0, 10.0), (400.0, 400.0), 1.0, 14.0), 14.0);
        // The whole world in a small view: the floor applies.
        assert_eq!(fit_zoom((-80.0, -179.0), (80.0, 179.0), (100.0, 100.0), 1.0, 14.0), 1.0);
    }
}
