//! Umeyama similarity-transform estimator. Same estimator skimage's
//! `SimilarityTransform.estimate` uses and what InsightFace / OpenCV
//! face-alignment code relies on for 5-point face crops: scale + rotation +
//! translation, no reflection.

use nalgebra::{Matrix2, Vector2};

/// Reference 5-point layout used by OpenCV's `FaceRecognizerSF::alignCrop`
/// for a 112x112 crop: right eye, left eye, nose tip, right mouth corner,
/// left mouth corner.
pub const ARCFACE_112: [[f64; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

/// Returns a row-major 3x3 matrix mapping `src` points onto `dst` points
/// (forward transform: input-image coords -> output-crop coords).
pub fn similarity_matrix(src: &[[f64; 2]; 5], dst: &[[f64; 2]; 5]) -> [f32; 9] {
    let n = src.len() as f64;

    let mean = |pts: &[[f64; 2]; 5]| -> Vector2<f64> {
        let mut m = Vector2::zeros();
        for p in pts {
            m += Vector2::new(p[0], p[1]);
        }
        m / n
    };
    let mu_src = mean(src);
    let mu_dst = mean(dst);

    let src_d: Vec<Vector2<f64>> = src.iter().map(|p| Vector2::new(p[0], p[1]) - mu_src).collect();
    let dst_d: Vec<Vector2<f64>> = dst.iter().map(|p| Vector2::new(p[0], p[1]) - mu_dst).collect();

    let sigma2_src: f64 = src_d.iter().map(|v| v.norm_squared()).sum::<f64>() / n;

    let mut cov = Matrix2::zeros();
    for (d, s) in dst_d.iter().zip(src_d.iter()) {
        cov += d * s.transpose();
    }
    cov /= n;

    let svd = cov.svd(true, true);
    let u = svd.u.unwrap();
    let v_t = svd.v_t.unwrap();
    let sv = svd.singular_values;

    let mut s = Matrix2::identity();
    if cov.determinant() < 0.0 {
        s[(1, 1)] = -1.0;
    }

    let r = u * s * v_t;
    let c = (sv[0] * s[(0, 0)] + sv[1] * s[(1, 1)]) / sigma2_src;
    let t = mu_dst - c * r * mu_src;

    let m = c * r;
    [
        m[(0, 0)] as f32,
        m[(0, 1)] as f32,
        t[0] as f32,
        m[(1, 0)] as f32,
        m[(1, 1)] as f32,
        t[1] as f32,
        0.0,
        0.0,
        1.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Identical point sets must produce the identity transform.
    #[test]
    fn identity_for_matching_points() {
        let m = similarity_matrix(&ARCFACE_112, &ARCFACE_112);
        let expected = [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        for (got, want) in m.iter().zip(expected.iter()) {
            assert!((got - want).abs() < 1e-4, "{m:?} != identity");
        }
    }
}
