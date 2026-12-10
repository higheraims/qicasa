//! Spiderfy, as Leaflet.markercluster's `spiderfyOnMaxZoom` does it: a cluster that zooming
//! cannot split fans its pins out round the spot, each on a leader line, when it is clicked.
//! Fewer than nine pins sit on a circle, more on a spiral. The numbers are markercluster's
//! (`_circleFootSeparation` 25, `_spiralFootSeparation` 28, `_spiralLengthStart` 11,
//! `_spiralLengthFactor` 5, `_circleSpiralSwitchover` 9, `spiderfyDistanceMultiplier` 1).

use std::f32::consts::TAU;

const CIRCLE_FOOT_SEPARATION: f32 = 25.0;
const SPIRAL_FOOT_SEPARATION: f32 = 28.0;
const SPIRAL_LENGTH_START: f32 = 11.0;
const SPIRAL_LENGTH_FACTOR: f32 = 5.0;
const CIRCLE_SPIRAL_SWITCHOVER: usize = 9;
/// The pins stay at least this far from the cluster bubble.
const MIN_LEG: f32 = 35.0;

/// Where each of `count` pins goes, in pixels from the cluster's centre (x right, y down).
/// Positions are whole pixels (`_round`) and depend on `count` alone, so a cluster fans out
/// the same way every time.
pub fn offsets(count: usize) -> Vec<(f32, f32)> {
    if count >= CIRCLE_SPIRAL_SWITCHOVER { spiral(count) } else { circle(count) }
}

/// A circle round the centre, which sits 10 px lower so a pin does not cover the bubble's top.
fn circle(count: usize) -> Vec<(f32, f32)> {
    let circumference = CIRCLE_FOOT_SEPARATION * (2 + count) as f32;
    let leg = (circumference / TAU).max(MIN_LEG);
    let step = TAU / count.max(1) as f32;
    (0..count)
        .map(|i| {
            let angle = i as f32 * step;
            ((leg * angle.cos()).round(), (10.0 + leg * angle.sin()).round())
        })
        .collect()
}

/// A spiral that starts away from the centre and winds outward; the later pins are the inner ones.
fn spiral(count: usize) -> Vec<(f32, f32)> {
    let mut leg = SPIRAL_LENGTH_START;
    let length_factor = SPIRAL_LENGTH_FACTOR * TAU;
    let mut angle = 0.0f32;
    let mut out = vec![(0.0, 0.0); count];
    for i in (0..=count).rev() {
        if i < count {
            out[i] = ((leg * angle.cos()).round(), (leg * angle.sin()).round());
        }
        angle += SPIRAL_FOOT_SEPARATION / leg + i as f32 * 0.0005;
        leg += length_factor / angle;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
        ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
    }

    #[test]
    fn every_size_gets_one_position_per_pin_and_no_two_alike() {
        for n in 1..=60 {
            let o = offsets(n);
            assert_eq!(o.len(), n);
            for i in 0..n {
                for j in i + 1..n {
                    // 16 px is a pin's width: no two overlap enough to hide one another.
                    assert!(dist(o[i], o[j]) >= 16.0, "n={n}: pins {i} and {j} are {} px apart", dist(o[i], o[j]));
                }
            }
        }
    }

    #[test]
    fn the_layout_depends_on_the_count_only() {
        for n in [2, 3, 8, 9, 30] {
            assert_eq!(offsets(n), offsets(n));
        }
    }

    #[test]
    fn a_small_cluster_is_a_circle_and_a_large_one_a_spiral() {
        let centre = (0.0, 10.0);
        let three = offsets(3);
        let r: Vec<f32> = three.iter().map(|p| dist(*p, centre)).collect();
        assert!(r.iter().all(|x| (x - r[0]).abs() <= 1.0), "{r:?}");
        let many = offsets(12);
        let radii: Vec<f32> = many.iter().map(|p| dist(*p, (0.0, 0.0))).collect();
        // Index 0 is the outermost turn of the spiral, the last pin the innermost.
        assert!(radii[0] > radii[11]);
        assert!(radii.iter().all(|r| *r >= 10.0));
    }

    #[test]
    fn no_pin_sits_on_the_bubble() {
        for n in 2..=40 {
            assert!(offsets(n).iter().all(|p| dist(*p, (0.0, 0.0)) >= 10.0), "n={n}");
        }
    }
}
