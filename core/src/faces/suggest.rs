//! Suggestion queue: what a threshold sweep showed was better to build than
//! to retune `JOIN_THRESHOLD`.
//!
//! An unnamed cluster whose centroid sits within `suggest_threshold` of a
//! named person's centroid is offered as "Is this <name>?", to accept or
//! reject one at a time. Accepting merges the cluster into the person with
//! its faces confirmed (a ruling, like naming a cluster). Rejecting records
//! the pair in `suggestion_rejections`, so the cluster is next offered for
//! its second-closest person, if any clears the threshold, and never for
//! that one again.
//!
//! A sweep found 411 attachable clusters at 0.55, 1,409 at 0.45 and 2,664 at
//! 0.40 on a large library. The default sits at 0.45: below the join
//! threshold on purpose, since a person decides each one, which is exactly
//! what makes the lower number safe here and unsafe for the pass.
//!
//! Named anchors are built from confirmed faces only, the way
//! `recluster_unnamed` builds its anchors: the pass's own unconfirmed
//! guesses about a person are not evidence of who that person is. A named
//! person with no confirmed face at all falls back to every non-ignored
//! face, so an imported-then-renamed person still anchors something.
//!
//! The index is 12,681 centroids on a large library, rebuilt from `faces.db`
//! on demand and cached on `FacesState` until any mutation invalidates it;
//! ranking is one dot product per (unnamed, named) pair, under a million on
//! that library, so it runs on every page fetch.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::Serialize;

use super::cluster::cosine;
use super::db::FacesDb;

/// Default suggestion threshold.
pub const SUGGEST_THRESHOLD: f32 = 0.45;

/// Live threshold, same `AtomicU32` bit-pattern idiom as
/// `cluster::RUNTIME_JOIN_THRESHOLD`; set from `faces.json` at startup and
/// by `faces_set_config`.
static RUNTIME_SUGGEST_THRESHOLD: AtomicU32 = AtomicU32::new(SUGGEST_THRESHOLD.to_bits());

pub fn current_suggest_threshold() -> f32 {
    f32::from_bits(RUNTIME_SUGGEST_THRESHOLD.load(Ordering::Relaxed))
}

pub fn set_suggest_threshold(v: f32) {
    RUNTIME_SUGGEST_THRESHOLD.store(v.to_bits(), Ordering::Relaxed);
}

/// What the sidebar row needs: how many suggestions are on offer.
#[derive(Debug, Clone, Serialize)]
pub struct SuggestionSummary {
    pub total: i64,
}

/// One ranked suggestion: offer `cluster_id` as `person_id`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Suggestion {
    pub cluster_id: i64,
    pub person_id: i64,
    pub similarity: f32,
    pub face_count: i64,
}

/// Running sum of unit embeddings; `mean` re-normalises, like
/// `cluster::Centroid` (which keeps its sum private, hence this twin).
struct Sum {
    sum: [f32; 128],
    count: i64,
}

impl Sum {
    fn new() -> Self {
        Self { sum: [0f32; 128], count: 0 }
    }

    fn add(&mut self, e: &[f32; 128]) {
        for (s, x) in self.sum.iter_mut().zip(e.iter()) {
            *s += x;
        }
        self.count += 1;
    }

    fn mean(&self) -> Option<[f32; 128]> {
        if self.count == 0 {
            return None;
        }
        Some(normalise(self.sum))
    }
}

pub(crate) fn normalise(mut v: [f32; 128]) -> [f32; 128] {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
    v
}

/// Centroids of every named person and every unnamed cluster, as of the
/// last build. Rejections are not part of the index: they are read from
/// `faces.db` at each `rank`, which keeps a reject from needing a rebuild.
pub struct SuggestionIndex {
    /// `(person_id, centroid)` for named people with at least one face.
    named: Vec<(i64, [f32; 128])>,
    /// `(cluster_id, centroid, face_count)` for unnamed clusters.
    unnamed: Vec<(i64, [f32; 128], i64)>,
}

impl SuggestionIndex {
    /// One pass over every assigned, non-ignored embedding.
    pub fn build(db: &FacesDb) -> rusqlite::Result<Self> {
        let mut named_confirmed: HashMap<i64, Sum> = HashMap::new();
        let mut named_all: HashMap<i64, Sum> = HashMap::new();
        let mut unnamed: HashMap<i64, Sum> = HashMap::new();
        db.for_each_assigned_embedding(|person_id, named, confirmed, e| {
            if named {
                named_all.entry(person_id).or_insert_with(Sum::new).add(e);
                if confirmed {
                    named_confirmed.entry(person_id).or_insert_with(Sum::new).add(e);
                }
            } else {
                unnamed.entry(person_id).or_insert_with(Sum::new).add(e);
            }
        })?;

        let named = named_all
            .iter()
            .filter_map(|(&pid, all)| {
                named_confirmed.get(&pid).and_then(Sum::mean).or_else(|| all.mean()).map(|c| (pid, c))
            })
            .collect();
        let unnamed = unnamed
            .iter()
            .filter_map(|(&pid, s)| s.mean().map(|c| (pid, c, s.count)))
            .collect();
        Ok(Self { named, unnamed })
    }

    /// `(named people, unnamed clusters)` in the index. What the ranking
    /// cost is a product of, so `suggest_bench` reports it alongside the
    /// timings.
    pub fn shape(&self) -> (usize, usize) {
        (self.named.len(), self.unnamed.len())
    }

    #[cfg(test)]
    pub fn from_parts(named: Vec<(i64, [f32; 128])>, unnamed: Vec<(i64, [f32; 128], i64)>) -> Self {
        Self { named, unnamed }
    }

    /// An accepted (or otherwise vanished) cluster leaves the index.
    pub fn remove_cluster(&mut self, cluster_id: i64) {
        self.unnamed.retain(|(id, _, _)| *id != cluster_id);
    }

    /// Replaces (or, with `None`, drops) one named person's centroid --
    /// after an accept folds a cluster into them.
    pub fn set_person_centroid(&mut self, person_id: i64, centroid: Option<[f32; 128]>) {
        self.named.retain(|(id, _)| *id != person_id);
        if let Some(c) = centroid {
            self.named.push((person_id, c));
        }
    }

    /// Every unnamed cluster whose closest not-rejected named person is at
    /// least `threshold` away, most similar first; ties go to the bigger
    /// cluster, then the older one. `rejected` holds `(cluster_id,
    /// person_id)` pairs.
    pub fn rank(&self, threshold: f32, rejected: &HashSet<(i64, i64)>) -> Vec<Suggestion> {
        let mut out: Vec<Suggestion> = self
            .unnamed
            .iter()
            .filter_map(|&(cluster_id, ref centroid, face_count)| {
                let mut best: Option<(i64, f32)> = None;
                for &(person_id, ref anchor) in &self.named {
                    if rejected.contains(&(cluster_id, person_id)) {
                        continue;
                    }
                    let s = cosine(centroid, anchor);
                    if best.is_none_or(|(_, b)| s > b) {
                        best = Some((person_id, s));
                    }
                }
                let (person_id, similarity) = best?;
                (similarity >= threshold).then_some(Suggestion { cluster_id, person_id, similarity, face_count })
            })
            .collect();
        out.sort_by(|a, b| {
            b.similarity
                .total_cmp(&a.similarity)
                .then(b.face_count.cmp(&a.face_count))
                .then(a.cluster_id.cmp(&b.cluster_id))
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(a: f32, b: f32) -> [f32; 128] {
        let mut v = [0f32; 128];
        v[0] = a;
        v[1] = b;
        normalise(v)
    }

    fn index() -> SuggestionIndex {
        SuggestionIndex::from_parts(
            vec![(1, unit(1.0, 0.0)), (2, unit(0.0, 1.0))],
            vec![
                (10, unit(1.0, 0.1), 5),  // close to person 1
                (11, unit(0.2, 1.0), 2),  // close to person 2
                (12, unit(1.0, 1.0), 1),  // 0.707 from both: tie broken by person order? no, by id of best
                (13, unit(-1.0, -1.0), 3), // nowhere near anyone
            ],
        )
    }

    #[test]
    fn rank_offers_the_closest_named_person_above_the_threshold() {
        let ranked = index().rank(0.6, &HashSet::new());
        let pairs: Vec<(i64, i64)> = ranked.iter().map(|s| (s.cluster_id, s.person_id)).collect();
        assert_eq!(pairs, vec![(10, 1), (11, 2), (12, 1)]);
        assert!(ranked.windows(2).all(|w| w[0].similarity >= w[1].similarity), "most similar first");
        assert!(!ranked.iter().any(|s| s.cluster_id == 13));
    }

    #[test]
    fn a_rejected_pair_falls_through_to_the_next_person_or_drops_out() {
        let rejected: HashSet<(i64, i64)> = [(12, 1), (10, 1)].into_iter().collect();
        let ranked = index().rank(0.6, &rejected);
        let pairs: Vec<(i64, i64)> = ranked.iter().map(|s| (s.cluster_id, s.person_id)).collect();
        // 12 is equally close to person 2, so it is re-offered as 2; 10 is
        // only close to person 1 and so disappears.
        assert_eq!(pairs, vec![(11, 2), (12, 2)]);
    }

    #[test]
    fn remove_and_set_keep_the_index_in_step_with_an_accept() {
        let mut idx = index();
        idx.remove_cluster(10);
        idx.set_person_centroid(1, Some(unit(0.0, -1.0)));
        let ranked = idx.rank(0.6, &HashSet::new());
        let pairs: Vec<(i64, i64)> = ranked.iter().map(|s| (s.cluster_id, s.person_id)).collect();
        // Person 1 moved: 13 is now 0.707 from them, and so is 12 from
        // person 2; the tie goes to the bigger cluster.
        assert_eq!(pairs, vec![(11, 2), (13, 1), (12, 2)]);
        idx.set_person_centroid(2, None);
        assert!(idx.rank(0.0, &HashSet::new()).iter().all(|s| s.person_id == 1));
    }

    #[test]
    fn runtime_threshold_round_trips() {
        assert_eq!(current_suggest_threshold(), SUGGEST_THRESHOLD);
        set_suggest_threshold(0.4);
        assert_eq!(current_suggest_threshold(), 0.4);
        set_suggest_threshold(SUGGEST_THRESHOLD);
    }
}
