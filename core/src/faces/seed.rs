//! Sidecar tags -> `faces.db`: the seeding sweep that turns a sidecar entry's
//! `faces: Vec<FaceTag>` (the durable record) into named, confirmed rows in
//! the derived `faces.db`.
//!
//! Runs in three places: `faces::pass::process_one`, right after
//! `record_scan`, whenever the file's own sidecar entry has tags (so a
//! fresh machine with sidecars already on disk rebuilds names as it
//! detects); the sweep after a Picasa import (`picasa::import_root`'s
//! caller); and [`seed_root`] as a standalone recovery command.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use image::RgbImage;

use crate::db::Db;
use crate::sidecar::{self, FaceTag};

use crate::thumbnails;

use super::align::ARCFACE_112;
use super::db::{FacesDb, RawFaceRow};
use super::engine::Engine;
use super::pass::write_face_thumb;
use super::rect_iou;

/// IoU acceptance threshold for matching a sidecar tag to a detected face.
const MATCH_IOU: f32 = 0.3;

/// Embeds the face whose five points (normalised, like a detection's kps)
/// are `kps`. `None` means "no embedding available", and the face is stored
/// with a zero one (see `db::is_zero_embedding`).
pub type EmbedFn<'a> = &'a mut dyn FnMut(&[[f32; 2]; 5]) -> Option<[f32; 128]>;

/// A manual face [`apply_tags`] created, so the caller can cut its thumbnail.
#[derive(Debug, Clone, PartialEq)]
pub struct ManualFace {
    pub face_id: i64,
    pub rect: [f32; 4],
}

/// What one [`apply_tags`] call did. `pending` means the pass has not
/// scanned the hash yet, so nothing was judged or written.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplyOutcome {
    pub matched: usize,
    pub manual: Vec<ManualFace>,
    pub pending: bool,
}

/// Totals from a [`seed_root`] sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SeedReport {
    pub named: usize,
    pub manual: usize,
    pub pending: usize,
}

/// The five alignment points a frontal face would have inside `rect`: the
/// reference template the embedder aligns to (`align::ARCFACE_112`) scaled
/// into the rectangle. Normalised, like a detection's kps. A manual face has
/// no detector to say where the eyes are, so this assumes a frontal face.
pub fn manual_kps(rect: [f32; 4]) -> [[f32; 2]; 5] {
    let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
    ARCFACE_112.map(|p| [rect[0] + (p[0] as f32 / 112.0) * w, rect[1] + (p[1] as f32 / 112.0) * h])
}

/// Embeds the face at normalised `kps` in `img`, an oriented RGB image.
/// `None` if the engine refuses (e.g. a degenerate rectangle).
pub fn embed_in(engine: &mut Engine, img: &RgbImage, kps: &[[f32; 2]; 5]) -> Option<[f32; 128]> {
    let mut px = *kps;
    for p in px.iter_mut() {
        p[0] *= img.width() as f32;
        p[1] *= img.height() as f32;
    }
    engine.embed(img, &px).ok()
}

/// Decodes `path` the way the face pass does (640px, then EXIF-oriented).
pub fn decode_oriented(path: &Path, orientation: Option<i64>) -> Result<RgbImage, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read: {e}"))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let decoded = thumbnails::decode_source(&bytes, thumbnails::ext_of(name), Some(640))
        .map_err(|e| format!("decode failed: {e}"))?;
    Ok(thumbnails::apply_orientation(decoded, orientation).to_rgb8())
}

/// Applies `tags` (one hash's tags, straight from its sidecar entry) to that
/// hash's detected faces in `faces_db`: for each tag, picks the detected
/// face with the best IoU (>= [`MATCH_IOU`]), or failing that the detection
/// whose box contains the tag's centre; finds or creates the named person
/// (`find_or_create_person`) and sets `person_id`/`confirmed = 1` on the
/// match. A detection already claimed by an earlier tag in this same call
/// is not offered to a later one, so two tags can't both land on one face.
///
/// A tag that lands on no detection becomes a manual face: its rect, a
/// frontal-face kps guess, and `embed`'s embedding or zeros. Because a manual
/// face is an ordinary row afterwards, calling this again matches the tag to
/// it instead of adding a second. A hash with no scan yet is `pending` and
/// writes nothing.
pub fn apply_tags(
    hash: &str,
    tags: &[FaceTag],
    faces_db: &FacesDb,
    mut embed: Option<EmbedFn>,
) -> rusqlite::Result<ApplyOutcome> {
    let mut outcome = ApplyOutcome { matched: 0, manual: Vec::new(), pending: false };
    if tags.is_empty() {
        return Ok(outcome);
    }
    if !faces_db.has_any_scan(hash)? {
        outcome.pending = true;
        return Ok(outcome);
    }
    let faces = faces_db.faces_for_hash(hash)?;

    let mut claimed: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for tag in tags {
        let person_id = faces_db.find_or_create_person(&tag.name)?;
        if let Some(face) = best_match(&faces, tag.rect, &claimed) {
            claimed.insert(face.id);
            faces_db.set_face_person_confirmed(face.id, person_id)?;
            outcome.matched += 1;
            continue;
        }
        let kps = manual_kps(tag.rect);
        let embedding = embed.as_mut().and_then(|f| f(&kps)).unwrap_or([0f32; 128]);
        let face_id = faces_db.insert_manual_face(hash, tag.rect, &kps, &embedding, person_id)?;
        outcome.manual.push(ManualFace { face_id, rect: tag.rect });
    }
    Ok(outcome)
}

/// Best-IoU match for `tag_rect` among `faces` not already in `claimed`,
/// falling back to the first unclaimed detection whose box contains the tag's
/// centre.
fn best_match(faces: &[RawFaceRow], tag_rect: [f32; 4], claimed: &std::collections::HashSet<i64>) -> Option<RawFaceRow> {
    let by_iou = faces
        .iter()
        .filter(|f| !claimed.contains(&f.id))
        .map(|f| (f, rect_iou(f.rect, tag_rect)))
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    if let Some((face, score)) = by_iou {
        if score >= MATCH_IOU {
            return Some(face.clone());
        }
    }

    let cx = (tag_rect[0] + tag_rect[2]) / 2.0;
    let cy = (tag_rect[1] + tag_rect[3]) / 2.0;
    faces
        .iter()
        .filter(|f| !claimed.contains(&f.id))
        .find(|f| f.rect[0] <= cx && cx <= f.rect[2] && f.rect[1] <= cy && cy <= f.rect[3])
        .cloned()
}

/// Decodes one photo and loads the engine only if a tag turns out to need a
/// manual face, so a sweep over tags that all land on detections does
/// neither. The engine is shared across the whole sweep.
struct LazyEmbedder<'a> {
    engine: &'a mut Option<Option<Engine>>,
    path: PathBuf,
    orientation: Option<i64>,
    image: Option<Option<RgbImage>>,
}

impl LazyEmbedder<'_> {
    fn embed(&mut self, kps: &[[f32; 2]; 5]) -> Option<[f32; 128]> {
        if self.image.is_none() {
            self.image = Some(match decode_oriented(&self.path, self.orientation) {
                Ok(img) => Some(img),
                Err(e) => {
                    eprintln!("[faces] manual face decode error for {}: {e}", self.path.display());
                    None
                }
            });
        }
        if self.engine.is_none() {
            *self.engine = Some(match Engine::load() {
                Ok(e) => Some(e),
                Err(e) => {
                    eprintln!("[faces] manual face engine error: {e}");
                    None
                }
            });
        }
        let img = self.image.as_ref()?.as_ref()?;
        let engine = self.engine.as_mut()?.as_mut()?;
        embed_in(engine, img, kps)
    }
}

/// Sweeps every already-indexed folder under `root_id`, loading each folder's
/// sidecar once and applying every file entry's `faces` tags via
/// [`apply_tags`]. Used right after a Picasa import and as the `seed_root`
/// recovery command (rebuilding names from sidecars alone, e.g. after
/// `faces.db` was deleted). Tags that land on no detection become manual
/// faces; the photo is decoded and embedded for them where it can be, and a
/// decode or engine failure leaves the face with a zero embedding. Returns
/// how many tags were placed on detections, made manual faces, and left
/// pending. Folders under `no_faces` are skipped.
pub fn seed_root(
    db: &Db,
    faces_db: &FacesDb,
    cache_dir: &Path,
    root_id: i64,
    no_faces: &HashSet<PathBuf>,
) -> Result<SeedReport, String> {
    let folders = db.list_folders().map_err(|e| e.to_string())?;
    let mut report = SeedReport::default();
    let mut engine: Option<Option<Engine>> = None;
    for folder in folders.into_iter().filter(|f| f.root_id == root_id) {
        let folder_path = PathBuf::from(&folder.path);
        // A folder with face detection off gets no faces, from its sidecar or
        // anywhere else.
        if crate::scan_rules::is_ignored(&folder_path, no_faces) {
            continue;
        }
        let Some(sf) = sidecar::load(&folder_path)
            .map_err(|e| format!("sidecar load error in {}: {e}", folder_path.display()))?
        else {
            continue;
        };
        for (name, entry) in sf.files.iter() {
            if entry.hash.is_empty() {
                continue;
            }
            let Some(tags) = entry.faces.as_ref().filter(|t| !t.is_empty()) else { continue };
            let orientation = db.find_file_by_hash(entry.hash.clone()).ok().flatten().and_then(|f| f.orientation);
            let mut lazy = LazyEmbedder { engine: &mut engine, path: folder_path.join(name), orientation, image: None };
            let outcome = apply_tags(&entry.hash, tags, faces_db, Some(&mut |kps| lazy.embed(kps)))
                .map_err(|e| e.to_string())?;
            report.named += outcome.matched;
            report.manual += outcome.manual.len();
            if outcome.pending {
                report.pending += tags.len();
            }
            if let Some(Some(img)) = lazy.image.as_ref() {
                for m in &outcome.manual {
                    write_face_thumb(img, m.rect, m.face_id, cache_dir);
                }
            }
        }
    }
    eprintln!("[faces] seed root {root_id}: {} placed, {} manual, {} pending", report.named, report.manual, report.pending);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faces::db::{NewFace, MODEL_VER};

    fn embedding(seed: f32) -> [f32; 128] {
        let mut v = [0f32; 128];
        v[0] = seed;
        v[1] = 1.0;
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in v.iter_mut() {
            *x /= norm;
        }
        v
    }

    fn detected_face(rect: [f32; 4], person_id: i64) -> NewFace {
        NewFace { rect, score: 0.9, kps: [[0.2, 0.2]; 5], embedding: embedding(0.5), person_id }
    }

    #[test]
    fn apply_tags_matches_by_iou_and_names_the_person() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[detected_face([0.1, 0.1, 0.5, 0.5], unnamed)]).unwrap();

        let tags = vec![FaceTag { rect: [0.11, 0.11, 0.51, 0.51], name: "Alice".to_string() }];
        let matched = apply_tags("h1", &tags, &db, None).unwrap().matched;
        assert_eq!(matched, 1);

        let faces = db.faces_for_hash("h1").unwrap();
        assert_eq!(faces[0].person_name.as_deref(), Some("Alice"));
        assert!(faces[0].confirmed);
    }

    /// A tag rect that barely overlaps (IoU below MATCH_IOU) but whose
    /// centre still falls inside the detection's box matches via the
    /// centre fallback.
    #[test]
    fn apply_tags_falls_back_to_centre_containment() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        // A detection box much bigger than the tag: low IoU, but the tag's
        // centre still lands inside it.
        db.record_scan("h1", MODEL_VER, 100, 100, &[detected_face([0.0, 0.0, 1.0, 1.0], unnamed)]).unwrap();

        let tags = vec![FaceTag { rect: [0.45, 0.45, 0.55, 0.55], name: "Bob".to_string() }];
        let matched = apply_tags("h1", &tags, &db, None).unwrap().matched;
        assert_eq!(matched, 1);
        assert_eq!(db.faces_for_hash("h1").unwrap()[0].person_name.as_deref(), Some("Bob"));
    }

    #[test]
    fn apply_tags_leaves_an_unmatched_tag_alone() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[detected_face([0.0, 0.0, 0.1, 0.1], unnamed)]).unwrap();

        // Nowhere near the one detection, and no containment either.
        let tags = vec![FaceTag { rect: [0.8, 0.8, 0.9, 0.9], name: "Nobody".to_string() }];
        let matched = apply_tags("h1", &tags, &db, None).unwrap().matched;
        assert_eq!(matched, 0);
        assert!(db.faces_for_hash("h1").unwrap()[0].person_name.is_none());
    }

    #[test]
    fn apply_tags_finds_existing_person_case_insensitively() {
        let db = FacesDb::open_in_memory().unwrap();
        let alice = db.find_or_create_person("Alice").unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[detected_face([0.1, 0.1, 0.5, 0.5], unnamed)]).unwrap();

        let tags = vec![FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "alice".to_string() }];
        apply_tags("h1", &tags, &db, None).unwrap();

        let faces = db.person_faces(alice).unwrap();
        assert_eq!(faces.len(), 1, "should join the existing Alice, not create a second one");
    }

    #[test]
    fn apply_tags_two_tags_do_not_double_claim_one_detection() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[detected_face([0.1, 0.1, 0.5, 0.5], unnamed)]).unwrap();

        let tags = vec![
            FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "Alice".to_string() },
            FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "Bob".to_string() },
        ];
        let matched = apply_tags("h1", &tags, &db, None).unwrap().matched;
        assert_eq!(matched, 1, "only one detection exists, so only the first tag can claim it");
    }

    #[test]
    fn apply_tags_empty_list_is_a_no_op() {
        let db = FacesDb::open_in_memory().unwrap();
        let out = apply_tags("nope", &[], &db, None).unwrap();
        assert_eq!((out.matched, out.pending), (0, false));
        assert!(out.manual.is_empty());
    }

    fn tag(name: &str, rect: [f32; 4]) -> FaceTag {
        FaceTag { rect, name: name.to_string() }
    }

    #[test]
    fn apply_tags_on_an_unscanned_hash_is_pending_and_writes_nothing() {
        let db = FacesDb::open_in_memory().unwrap();
        let out = apply_tags("h1", &[tag("Alice", [0.1, 0.1, 0.5, 0.5])], &db, None).unwrap();
        assert!(out.pending);
        assert!(out.manual.is_empty());
        assert!(db.faces_for_hash("h1").unwrap().is_empty());
    }

    #[test]
    fn manual_kps_scale_the_template_into_the_rect() {
        let kps = manual_kps([0.0, 0.0, 1.0, 1.0]);
        assert!((kps[0][0] - 38.2946 / 112.0).abs() < 1e-5);
        let kps = manual_kps([0.5, 0.5, 0.7, 0.9]);
        assert!(kps.iter().all(|p| (0.5..=0.7).contains(&p[0]) && (0.5..=0.9).contains(&p[1])));
    }

    #[test]
    fn apply_tags_makes_a_manual_face_when_nothing_was_detected() {
        let db = FacesDb::open_in_memory().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[]).unwrap();
        let tags = [tag("Alice", [0.1, 0.1, 0.5, 0.5]), tag("Bob", [0.6, 0.6, 0.9, 0.9])];
        let out = apply_tags("h1", &tags, &db, None).unwrap();
        assert_eq!((out.matched, out.manual.len(), out.pending), (0, 2, false));

        let faces = db.faces_for_hash("h1").unwrap();
        assert_eq!(faces.len(), 2);
        assert!(faces.iter().all(|f| f.confirmed));
        assert_eq!(faces[0].person_name.as_deref(), Some("Alice"));
        assert_eq!(faces[1].person_name.as_deref(), Some("Bob"));
        assert_eq!(db.person_embeddings().unwrap().len(), 0, "no embedder, so zero embeddings");

        // Applying again lands on the manual faces instead of adding more.
        let again = apply_tags("h1", &tags, &db, None).unwrap();
        assert_eq!((again.matched, again.manual.len()), (2, 0));
        assert_eq!(db.faces_for_hash("h1").unwrap().len(), 2);
    }

    #[test]
    fn apply_tags_stores_the_embedding_the_closure_returns() {
        let db = FacesDb::open_in_memory().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[]).unwrap();
        let mut calls = 0;
        let mut embed = |_: &[[f32; 2]; 5]| {
            calls += 1;
            Some(embedding(0.5))
        };
        apply_tags("h1", &[tag("Alice", [0.1, 0.1, 0.5, 0.5])], &db, Some(&mut embed)).unwrap();
        assert_eq!(calls, 1);
        let alice = db.find_or_create_person("Alice").unwrap();
        let face = db.faces_for_hash("h1").unwrap().remove(0);
        assert!(face.manual && face.person_id == Some(alice));
        assert_eq!(db.embedding_of(face.id).unwrap(), embedding(0.5));
        // Stored, but a manual face steers no centroid (db::manual_faces_summary).
        assert!(!db.person_embeddings().unwrap().contains_key(&alice));
    }

    #[test]
    fn manual_face_idx_follows_the_detections() {
        let db = FacesDb::open_in_memory().unwrap();
        let unnamed = db.create_person().unwrap();
        db.record_scan("h1", MODEL_VER, 100, 100, &[detected_face([0.0, 0.0, 0.1, 0.1], unnamed)]).unwrap();
        let out = apply_tags("h1", &[tag("Alice", [0.8, 0.8, 0.9, 0.9])], &db, None).unwrap();
        assert_eq!(out.manual.len(), 1);
        let faces = db.faces_for_hash("h1").unwrap();
        assert_eq!(faces.len(), 2);
        assert_eq!(faces[1].id, out.manual[0].face_id);
    }
}
