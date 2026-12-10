//! Face detection, embedding, clustering and the People view's backend.
//!
//! - [`engine`] -- YuNet detection + SFace embedding, via `ort`.
//! - [`db`] -- `faces.db`, the derived/rebuildable SQLite file.
//! - [`cluster`] -- incremental centroid clustering.
//! - [`pass`] -- the background pass that ties the above together and the
//!   `FacesState` `lib.rs` holds in `AppState`.
//! - [`seed`] -- sidecar tags -> `faces.db`.
//! - [`persist`] -- `faces.db` -> sidecars, the coalescing writer thread.
//! - [`xmp`] -- XMP `mwg-rs:Regions` face tags read straight out of a JPEG.
//! - [`FacesConfig`]/[`load_config`]/[`save_config`] -- `faces.json`, same
//!   pattern as `immich::ImmichConfig`.
//!
//! `align` is a private helper (the Umeyama alignment transform `engine`
//! uses); it has no callers outside this module tree.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::sidecar::FaceTag;

mod align;
pub mod cluster;
pub mod db;
pub mod engine;
pub mod pass;
pub mod persist;
pub mod seed;
pub mod suggest;
pub mod xmp;

// ── Shared face-rect math ────────────────────────

/// IoU of two normalised `[l, t, r, b]` rects. Shared by the Picasa import's
/// tag dedup (`picasa.rs`) and `seed::apply_tags`'s tag-to-detection
/// matching.
pub(crate) fn rect_iou(a: [f32; 4], b: [f32; 4]) -> f32 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let inter = iw * ih;
    let area_a = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let area_b = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Maps a normalised `[l, t, r, b]` rect from raw-JPEG space into
/// oriented-image space: the rect-space inverse of
/// `thumbnails::apply_orientation`'s image transform. Picasa's `faces=` rects
/// are stored in raw space, so the importer needs this to land them on the
/// same oriented rects `faces.db` stores.
///
/// `None`/`Some(1)` is a no-op. Every other orientation maps each opposite
/// corner through the same per-point transform `apply_orientation` applies
/// to the image, then re-sorts into `l, t, r, b` -- a 90-degree-multiple
/// rotation or mirror keeps an axis-aligned rect axis-aligned, so min/max of
/// the two mapped corners is enough.
pub fn rotate_rect_raw_to_oriented(rect: [f32; 4], orientation: Option<i64>) -> [f32; 4] {
    let [l, t, r, b] = rect;
    let map = |u: f32, v: f32| -> (f32, f32) {
        match orientation {
            Some(2) => (1.0 - u, v),
            Some(3) => (1.0 - u, 1.0 - v),
            Some(4) => (u, 1.0 - v),
            Some(5) => (v, u),
            Some(6) => (1.0 - v, u),
            Some(7) => (1.0 - v, 1.0 - u),
            Some(8) => (v, 1.0 - u),
            _ => (u, v), // None or 1: no-op
        }
    };
    let (x1, y1) = map(l, t);
    let (x2, y2) = map(r, b);
    [x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)]
}

// ── XMP/ini tag merge ───────────────────────

/// Counts from [`merge_tags_prefer_new`]: how many incoming tags landed on
/// an existing rect with the same name, a different name, or found no match
/// at all.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TagMerge {
    pub added: u32,
    pub renamed: u32,
    pub unchanged: u32,
}

/// Merges `incoming` tags into `existing` in place, preferring the incoming
/// name on a matching rect: the XMP a photo carries is a *later* generation
/// of the same data as its `.picasa.ini` `faces=` line (nickname or
/// first-name-only ini spellings mapping onto a final `Family_Given` XMP
/// spelling, across 2,617 rects). So for each incoming tag, the existing tag
/// with the highest IoU wins the match; above 0.5 IoU, a differing name
/// (trimmed, case-insensitive) overwrites the existing one (`renamed`), a
/// matching name is left alone (`unchanged`), and no match at or above 0.5
/// appends the incoming tag (`added`).
pub fn merge_tags_prefer_new(existing: &mut Vec<FaceTag>, incoming: Vec<FaceTag>) -> TagMerge {
    let mut result = TagMerge::default();
    for tag in incoming {
        let best = existing
            .iter_mut()
            .map(|e| {
                let iou = rect_iou(e.rect, tag.rect);
                (iou, e)
            })
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap());

        match best {
            Some((iou, existing_tag)) if iou > 0.5 => {
                if existing_tag.name.trim().eq_ignore_ascii_case(tag.name.trim()) {
                    result.unchanged += 1;
                } else {
                    existing_tag.name = tag.name;
                    result.renamed += 1;
                }
            }
            _ => {
                existing.push(tag);
                result.added += 1;
            }
        }
    }
    result
}

// ── Options (same pattern as immich::ImmichConfig) ─────

/// `<app_data_dir>/faces.json`: the detection toggle, cluster threshold, and
/// the optional Picasa data folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FacesConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_join_threshold")]
    pub join_threshold: f32,
    /// Centroid similarity at or above which an unnamed cluster is offered as
    /// a suggestion for a named person (`faces::suggest`).
    /// `#[serde(default)]` so a `faces.json` from before the field loads.
    #[serde(default = "default_suggest_threshold")]
    pub suggest_threshold: f32,
    /// Path to Picasa's own data folder (`Picasa2` on Windows, `Picasa3` on a
    /// Mac), if the user has pointed at one. `#[serde(default)]` so a
    /// `faces.json` from before this field existed still loads, as `None` --
    /// it replaces the earlier `picasa_contacts_path` setting (a single
    /// `contacts.xml`), which a stored `faces.json` simply drops on load
    /// since nobody set it. Read by `import_picasa` and passed to
    /// `picasa::import_root`, which reads both `db3` and `contacts.xml` under
    /// it via `picasa_db3::picasa_names`.
    #[serde(default)]
    pub picasa_data_dir: Option<String>,
    /// Where Picasa saw the library being imported, as a path on the machine
    /// that wrote `db3` (e.g. `C:\Users\me\Pictures`): `thumbindex.db`
    /// carries those paths, not this machine's. `import_picasa` maps it to
    /// the root being imported; empty/`None` skips `db3`'s own face rects.
    #[serde(default)]
    pub picasa_path_prefix: Option<String>,
}

fn default_enabled() -> bool {
    true
}

fn default_join_threshold() -> f32 {
    cluster::JOIN_THRESHOLD
}

fn default_suggest_threshold() -> f32 {
    suggest::SUGGEST_THRESHOLD
}

impl Default for FacesConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            join_threshold: default_join_threshold(),
            suggest_threshold: default_suggest_threshold(),
            picasa_data_dir: None,
            picasa_path_prefix: None,
        }
    }
}

/// Read `faces.json` at `path`. `Ok(None)` means the file does not exist
/// yet -- defaults apply, not an error.
pub fn load_config(path: &Path) -> std::io::Result<Option<FacesConfig>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let config: FacesConfig = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(config))
}

/// Write `faces.json` atomically: tmp file in the same directory, then
/// rename (same discipline as `immich::save`).
pub fn save_config(path: &Path, config: &FacesConfig) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(config).map_err(std::io::Error::other)?;
    let mut tmp = path.to_path_buf();
    tmp.set_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_iou_of_identical_rects_is_one() {
        let r = [0.1, 0.1, 0.5, 0.5];
        assert!((rect_iou(r, r) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn rect_iou_of_disjoint_rects_is_zero() {
        assert_eq!(rect_iou([0.0, 0.0, 0.1, 0.1], [0.9, 0.9, 1.0, 1.0]), 0.0);
    }

    // ── merge_tags_prefer_new ────────────────

    #[test]
    fn merge_tags_adds_a_tag_with_no_matching_rect() {
        let mut existing = vec![FaceTag { rect: [0.0, 0.0, 0.1, 0.1], name: "Alice".to_string() }];
        let incoming = vec![FaceTag { rect: [0.8, 0.8, 0.9, 0.9], name: "Bob".to_string() }];

        let result = merge_tags_prefer_new(&mut existing, incoming);

        assert_eq!(result, TagMerge { added: 1, renamed: 0, unchanged: 0 });
        assert_eq!(existing.len(), 2);
    }

    #[test]
    fn merge_tags_renames_the_existing_tag_on_a_matching_rect_with_a_different_name() {
        let mut existing = vec![FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "nickname".to_string() }];
        let incoming = vec![FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "Family_Given".to_string() }];

        let result = merge_tags_prefer_new(&mut existing, incoming);

        assert_eq!(result, TagMerge { added: 0, renamed: 1, unchanged: 0 });
        assert_eq!(existing[0].name, "Family_Given");
    }

    #[test]
    fn merge_tags_leaves_a_matching_rect_with_the_same_name_unchanged() {
        let mut existing = vec![FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "Family_Given".to_string() }];
        let incoming = vec![FaceTag { rect: [0.1, 0.1, 0.5, 0.5], name: "  family_given  ".to_string() }];

        let result = merge_tags_prefer_new(&mut existing, incoming);

        assert_eq!(result, TagMerge { added: 0, renamed: 0, unchanged: 1 });
        assert_eq!(existing[0].name, "Family_Given", "same name (trimmed, case-insensitive): left as-is");
    }

    /// An IoU just below the 0.5 threshold does not count as the same rect,
    /// so the incoming tag is added rather than renaming the near-miss.
    #[test]
    fn merge_tags_adds_rather_than_renames_just_below_the_iou_threshold() {
        let mut existing = vec![FaceTag { rect: [0.0, 0.0, 1.0, 1.0], name: "Alice".to_string() }];
        let incoming = vec![FaceTag { rect: [0.34, 0.0, 1.34, 1.0], name: "Bob".to_string() }];
        assert!(rect_iou(existing[0].rect, incoming[0].rect) < 0.5, "fixture must sit below the threshold");

        let result = merge_tags_prefer_new(&mut existing, incoming);

        assert_eq!(result, TagMerge { added: 1, renamed: 0, unchanged: 0 });
        assert_eq!(existing[0].name, "Alice", "the original tag must be untouched, not renamed");
    }

    #[test]
    fn rotate_rect_none_and_orientation_1_are_a_no_op() {
        let rect = [0.1, 0.2, 0.3, 0.4];
        assert_eq!(rotate_rect_raw_to_oriented(rect, None), rect);
        assert_eq!(rotate_rect_raw_to_oriented(rect, Some(1)), rect);
    }

    /// A rect near raw top-left ends up near oriented top-right under
    /// orientation 6.
    #[test]
    fn rotate_rect_orientation_6_matches_corner_mapping() {
        let rect = [0.0, 0.0, 0.1, 0.1];
        let got = rotate_rect_raw_to_oriented(rect, Some(6));
        assert!((got[0] - 0.9).abs() < 1e-6, "{got:?}");
        assert!((got[1] - 0.0).abs() < 1e-6, "{got:?}");
        assert!((got[2] - 1.0).abs() < 1e-6, "{got:?}");
        assert!((got[3] - 0.1).abs() < 1e-6, "{got:?}");
    }

    /// Same rect, near raw top-left, ends up near oriented bottom-left
    /// under orientation 8.
    #[test]
    fn rotate_rect_orientation_8_matches_corner_mapping() {
        let rect = [0.0, 0.0, 0.1, 0.1];
        let got = rotate_rect_raw_to_oriented(rect, Some(8));
        assert!((got[0] - 0.0).abs() < 1e-6, "{got:?}");
        assert!((got[1] - 0.9).abs() < 1e-6, "{got:?}");
        assert!((got[2] - 0.1).abs() < 1e-6, "{got:?}");
        assert!((got[3] - 1.0).abs() < 1e-6, "{got:?}");
    }

    #[test]
    fn faces_config_round_trips_through_save_and_load() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("faces.json");

        assert!(load_config(&path).unwrap().is_none(), "unwritten config is None, not an error");

        let config = FacesConfig {
            enabled: false,
            join_threshold: 0.6,
            suggest_threshold: 0.5,
            picasa_data_dir: Some("/synthetic/Picasa2".to_owned()),
            picasa_path_prefix: Some("C:\\Synthetic\\Pictures".to_owned()),
        };
        save_config(&path, &config).unwrap();
        let loaded = load_config(&path).unwrap().unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn faces_config_default_matches_the_documented_values() {
        let config = FacesConfig::default();
        assert!(config.enabled);
        assert_eq!(config.join_threshold, cluster::JOIN_THRESHOLD);
        assert_eq!(config.picasa_data_dir, None);
    }

    /// A `faces.json` written before `picasa_data_dir` existed has no such
    /// key (it may instead carry the old, now-dropped `picasa_contacts_path`
    /// which is simply ignored, not migrated); either way it must still load,
    /// defaulting the field to `None` rather than failing to parse.
    #[test]
    fn faces_config_loads_a_pre_existing_file_missing_the_data_dir_field() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("faces.json");
        std::fs::write(
            &path,
            r#"{"enabled":true,"join_threshold":0.55,"picasa_contacts_path":"/old/contacts.xml"}"#,
        )
        .unwrap();

        let loaded = load_config(&path).unwrap().unwrap();
        assert_eq!(loaded.picasa_data_dir, None);
        assert_eq!(loaded.picasa_path_prefix, None);
    }
}
