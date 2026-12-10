//! Incremental centroid clustering.
//!
//! Each new face embedding joins the nearest existing person's centroid if
//! their cosine similarity clears [`JOIN_THRESHOLD`]; otherwise it starts a
//! new unnamed person. Centroids live in memory for the life of one face-pass
//! run (`faces::pass`), seeded from every non-ignored face already in
//! `faces.db` so the pass is reproducible from stored data alone.

/// Cosine-similarity join threshold. Stricter than OpenCV's SFace
/// verification threshold (0.363) so one bad merge can't swallow two people;
/// both numbers live here so they're easy to compare and to retune once this
/// runs against a large library. Kept as the default the runtime value starts
/// from -- see [`current_join_threshold`].
pub const JOIN_THRESHOLD: f32 = 0.55;

/// OpenCV's own `FaceRecognizerSF` match threshold, kept only as a
/// documented reference point for [`JOIN_THRESHOLD`].
#[allow(dead_code)]
const OPENCV_VERIFICATION_THRESHOLD: f32 = 0.363;

/// The live join threshold `assign` actually uses: starts at
/// [`JOIN_THRESHOLD`] and is overwritten by `faces_set_config`. `f32` has no
/// atomic type, so this stores the bit pattern behind an `AtomicU32`;
/// [`current_join_threshold`]/[`set_join_threshold`] are the only places that
/// matter.
static RUNTIME_JOIN_THRESHOLD: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(JOIN_THRESHOLD.to_bits());

/// The join threshold `assign` reads right now -- [`JOIN_THRESHOLD`] until
/// `set_join_threshold` has been called (the options toggle, or a test).
pub fn current_join_threshold() -> f32 {
    f32::from_bits(RUNTIME_JOIN_THRESHOLD.load(std::sync::atomic::Ordering::Relaxed))
}

/// Sets the live join threshold every subsequent `assign` call reads, until
/// the next call. `faces_set_config` calls this immediately on save so the
/// slider takes effect on the pass without a restart.
pub fn set_join_threshold(v: f32) {
    RUNTIME_JOIN_THRESHOLD.store(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// One in-memory cluster centroid, keyed by its `people.id`.
///
/// Stores the raw sum of assigned embeddings rather than a running
/// normalised mean: re-normalising an already-normalised mean on every
/// update would compound rounding error over a large cluster, where
/// re-deriving the unit vector from the sum on each read does not.
pub struct Centroid {
    pub person_id: i64,
    sum: [f32; 128],
    pub count: u32,
}

impl Centroid {
    pub fn new(person_id: i64, embedding: [f32; 128]) -> Self {
        Self { person_id, sum: embedding, count: 1 }
    }

    /// The unit-normalised mean embedding, for cosine comparison.
    pub fn mean(&self) -> [f32; 128] {
        let norm: f32 = self.sum.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm <= 0.0 {
            return self.sum;
        }
        let mut out = [0f32; 128];
        for (o, s) in out.iter_mut().zip(self.sum.iter()) {
            *o = s / norm;
        }
        out
    }

    /// Folds a newly-assigned embedding into the running sum.
    pub fn add(&mut self, embedding: &[f32; 128]) {
        for (s, e) in self.sum.iter_mut().zip(embedding.iter()) {
            *s += e;
        }
        self.count += 1;
    }
}

/// Dot product of two unit-normalised 128-d embeddings == cosine similarity.
pub fn cosine(a: &[f32; 128], b: &[f32; 128]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// Outcome of matching one new embedding against the in-memory centroid set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Assignment {
    /// Joined an existing person.
    Joined { person_id: i64 },
    /// No centroid cleared [`JOIN_THRESHOLD`]; the caller should create a
    /// new unnamed person.
    NewPerson,
}

/// Finds the best-matching centroid for `embedding`. Does not mutate
/// `centroids` or create anything -- the caller creates the person (on
/// [`Assignment::NewPerson`]) or folds the embedding into the matched
/// centroid (`Centroid::add`) afterwards, since a brand-new cluster needs a
/// `person_id` this function doesn't have yet.
pub fn assign(centroids: &[Centroid], embedding: &[f32; 128]) -> Assignment {
    let threshold = current_join_threshold();
    let best = centroids
        .iter()
        .map(|c| (c.person_id, cosine(&c.mean(), embedding)))
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    match best {
        Some((person_id, sim)) if sim >= threshold => Assignment::Joined { person_id },
        _ => Assignment::NewPerson,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(mut v: [f32; 128]) -> [f32; 128] {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in v.iter_mut() {
            *x /= norm;
        }
        v
    }

    fn embedding_at(dim: usize) -> [f32; 128] {
        let mut v = [0.01f32; 128];
        v[dim] = 1.0;
        unit(v)
    }

    #[test]
    fn cosine_of_identical_unit_vectors_is_one() {
        let a = embedding_at(0);
        assert!((cosine(&a, &a) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn assign_joins_a_close_centroid() {
        let e = embedding_at(0);
        let centroids = vec![Centroid::new(1, e)];
        // A near-duplicate embedding (tiny perturbation) should still clear
        // JOIN_THRESHOLD against its own cluster.
        let mut near = e;
        near[1] += 0.05;
        let near = unit(near);
        assert_eq!(assign(&centroids, &near), Assignment::Joined { person_id: 1 });
    }

    #[test]
    fn assign_starts_a_new_person_when_nothing_is_close() {
        let centroids = vec![Centroid::new(1, embedding_at(0))];
        let far = embedding_at(64); // near-orthogonal to dim 0
        assert_eq!(assign(&centroids, &far), Assignment::NewPerson);
    }

    #[test]
    fn assign_with_no_centroids_is_always_new() {
        let far = embedding_at(0);
        assert_eq!(assign(&[], &far), Assignment::NewPerson);
    }

    /// `set_join_threshold` changes what `assign` accepts, and resetting it
    /// restores the default -- exercised and reset within the same test
    /// since `RUNTIME_JOIN_THRESHOLD` is process-global and every other
    /// test here assumes the default.
    #[test]
    fn set_join_threshold_changes_assign_then_resets() {
        assert_eq!(current_join_threshold(), JOIN_THRESHOLD);

        // A 60/40 blend of two near-orthogonal unit vectors lands its
        // cosine to the first comfortably between the default threshold
        // (0.55) and a deliberately raised one (0.95), regardless of the
        // exact basis chosen.
        let e = embedding_at(0);
        let other = embedding_at(2);
        let mut blended = [0f32; 128];
        for i in 0..128 {
            blended[i] = 0.6 * e[i] + 0.4 * other[i];
        }
        let mid = unit(blended);
        let sim = cosine(&e, &mid);
        assert!(sim > JOIN_THRESHOLD && sim < 0.95, "test fixture sim={sim} out of range");

        let centroids = vec![Centroid::new(1, e)];

        set_join_threshold(0.95);
        assert_eq!(assign(&centroids, &mid), Assignment::NewPerson);

        set_join_threshold(JOIN_THRESHOLD);
        assert_eq!(assign(&centroids, &mid), Assignment::Joined { person_id: 1 });
    }

    #[test]
    fn centroid_add_then_mean_stays_unit_norm() {
        let mut c = Centroid::new(1, embedding_at(0));
        c.add(&embedding_at(0));
        c.add(&embedding_at(1));
        let mean = c.mean();
        let norm: f32 = mean.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4);
    }
}
