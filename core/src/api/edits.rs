//! Edit operations: rotate, crop, tilt, red-eye, tune, retouch, text, effects,
//! undo, plus the live previews and the read path for the edit log. Each
//! write goes through `metadata::write_sidecar_field` and then re-renders.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::api::metadata::{write_sidecar_field, SidecarField};
use crate::scanner::ScanEmitter;
use crate::state::AppState;
use crate::types::FileRow;
use crate::{edits, scanner, sidecar, thumbnails};

/// Read a file's current edit-op list straight from the sidecar (the
/// canonical store), empty when the file has no `edits` entry at all. Shared
/// by `ensure_edited_view_cache`, `write_edit_and_rerender`, `get_edits`, and
/// `ensure_mode_view` -- every place that needs "what does the log say right
/// now" reads it the same way.
pub fn load_current_edits(folder_path: &str, name: &str) -> Result<Vec<edits::EditOp>, String> {
    let folder_dir = PathBuf::from(folder_path);
    Ok(sidecar::load(&folder_dir)
        .map_err(|e| format!("sidecar load error: {e}"))?
        .and_then(|sf| sf.files.get(name).and_then(|e| e.edits.clone()))
        .unwrap_or_default())
}

/// One entry of the effects catalogue the Effects tab is built from: the UI
/// never hard-codes names.
#[derive(Debug, Clone, Serialize)]
pub struct EffectInfo {
    pub name: &'static str,
    pub label: &'static str,
    /// Slider neutral value (saturation sits at 0.5, the rest at 0).
    pub neutral: f32,
    pub uses_color: bool,
    pub uses_center: bool,
    pub uses_radius: bool,
}

/// The effects this build renders, Picasa's first Effects tab in order.
pub fn list_effects() -> Result<Vec<EffectInfo>, String> {
    let info = |name: &'static str, label: &'static str, uses_color: bool, uses_center: bool, uses_radius: bool| EffectInfo {
        name,
        label,
        neutral: edits::effect_neutral(name),
        uses_color,
        uses_center,
        uses_radius,
    };
    Ok(vec![
        info("sharpen", "Sharpen", false, false, false),
        info("sepia", "Sepia", false, false, false),
        info("bw", "B&W", false, false, false),
        info("warmify", "Warmify", false, false, false),
        info("film_grain", "Film Grain", false, false, false),
        info("tint", "Tint", true, false, false),
        info("saturation", "Saturation", false, false, false),
        info("soft_focus", "Soft Focus", false, true, true),
        info("glow", "Glow", false, false, false),
        info("filtered_bw", "Filtered B&W", true, false, false),
        info("focal_bw", "Focal B&W", false, true, true),
        info("graduated_tint", "Graduated Tint", true, true, true),
        info("infrared", "Infrared Film", false, false, false),
        info("lomo", "Lo-mo-ish", false, false, false),
        info("holga", "Holga-ish", false, false, false),
        info("hdr", "HDR-ish", false, false, false),
        info("cinemascope", "Cinemascope", false, false, false),
        info("orton", "Orton-ish", false, false, false),
        info("sixties", "1960's", false, false, false),
        info("invert", "Invert Colours", false, false, false),
        info("heat_map", "Heat Map", false, false, false),
        info("cross_process", "Cross Process", false, false, false),
        info("posterize", "Posterise", false, false, false),
        info("duotone", "Duo-tone", true, false, false),
        info("boost", "Boost", false, false, false),
        info("soften", "Soften", false, false, false),
        info("vignette", "Vignette", false, true, true),
        info("pixelate", "Pixelate", false, false, true),
        info("focal_zoom", "Focal Zoom", false, true, true),
        info("pencil_sketch", "Pencil Sketch", false, false, false),
        info("neon", "Neon", false, false, false),
        info("comic_book", "Comic Book", false, false, false),
        info("border", "Border", true, false, false),
        info("drop_shadow", "Drop Shadow", false, false, false),
        info("museum_matte", "Museum Matte", true, false, false),
        info("polaroid", "Polaroid", false, false, false),
    ])
}

/// Apply (or re-strength, or at the neutral amount remove) a named effect.
/// Same write-and-rerender path as `tune_file`.
///
/// `async` so this runs on the async pool, not the main/UI thread.
#[allow(clippy::too_many_arguments)]
pub fn effect_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    name: String,
    amount: f32,
    color: Option<[u8; 3]>,
    center: Option<[f32; 2]>,
    radius: Option<f32>,
) -> Result<FileRow, String> {
    if !edits::is_known_effect(&name) {
        return Err(format!("unknown effect {name:?}"));
    }
    if !(0.0..=1.0).contains(&amount) {
        return Err(format!("effect amount {amount} out of range 0..1"));
    }
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Effect { name, amount, color, center, radius })
}

/// Picasa's Retouch: commit the stroke list. Same path as `tune_file`;
/// previews written meanwhile are discarded.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn retouch_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    strokes: Vec<edits::RetouchStroke>,
) -> Result<FileRow, String> {
    validate_strokes(&strokes)?;
    let row = write_edit_and_rerender(state, emitter, file_id, SidecarField::Retouch(strokes))?;
    if let Some(hash) = &row.hash {
        discard_tune_previews_for_hash(state, hash, row.edit_digest.as_deref());
    }
    Ok(row)
}

/// Live preview of a retouch stroke list -- see `preview_candidate`.
pub fn preview_retouch(
    state: &AppState,
    file_id: i64,
    strokes: Vec<edits::RetouchStroke>,
) -> Result<String, String> {
    validate_strokes(&strokes)?;
    preview_candidate(
        state,
        file_id,
        edits::OpKind::Retouch,
        &|ops| edits::push_retouch(ops, &strokes),
        &|img| edits::apply_retouch(img, &strokes),
    )
}

fn validate_strokes(strokes: &[edits::RetouchStroke]) -> Result<(), String> {
    for s in strokes {
        let in_unit = |v: f32| (0.0..=1.0).contains(&v);
        if !(in_unit(s.x) && in_unit(s.y) && in_unit(s.sx) && in_unit(s.sy)) || !(0.0 < s.r && s.r <= 0.5) {
            return Err(format!("invalid retouch stroke {s:?}"));
        }
    }
    Ok(())
}

/// Picasa's Text: commit the item list.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn text_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    items: Vec<edits::TextItem>,
) -> Result<FileRow, String> {
    validate_text(&items)?;
    let row = write_edit_and_rerender(state, emitter, file_id, SidecarField::Text(items))?;
    if let Some(hash) = &row.hash {
        discard_tune_previews_for_hash(state, hash, row.edit_digest.as_deref());
    }
    Ok(row)
}

/// Live preview of a text item list -- see `preview_candidate`.
pub fn preview_text(
    state: &AppState,
    file_id: i64,
    items: Vec<edits::TextItem>,
) -> Result<String, String> {
    validate_text(&items)?;
    preview_candidate(
        state,
        file_id,
        edits::OpKind::Text,
        &|ops| edits::push_text(ops, &items),
        &|img| edits::apply_text(img, &items),
    )
}

fn validate_text(items: &[edits::TextItem]) -> Result<(), String> {
    for i in items {
        if !(0.0..=1.0).contains(&i.x) || !(0.0..=1.0).contains(&i.y) || !(0.005..=0.5).contains(&i.size) {
            return Err(format!("invalid text item placement/size: x={} y={} size={}", i.x, i.y, i.size));
        }
        if i.text.chars().count() > 500 {
            return Err("text item too long (500 chars max)".to_string());
        }
    }
    Ok(())
}

/// Rotate a file by `delta_turns` clockwise quarter turns (1 for the
/// clockwise button/Ctrl+R, 3 for counter-clockwise/Ctrl+Shift+R), writing
/// through the sidecar first.
///
/// See `write_edit_and_rerender` for the shared write/re-render path used by
/// this and the other edit commands (`crop_file`, `tilt_file`).
pub fn rotate_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    delta_turns: u8,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Rotate(delta_turns))
}

/// Crop a file to the normalised rect `(l, t, r, b)` (fractions of the
/// current edit space), writing through the sidecar first and re-rendering
/// same as `rotate_file`.
///
/// `l < r` and `t < b` are required; both must be in `[0, 1]`. A rect that
/// normalises to full-frame removes a trailing crop instead of storing a
/// no-op, same as `rotate_file`'s four-quarter-turns case.
pub fn crop_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
) -> Result<FileRow, String> {
    if !(0.0..=1.0).contains(&l) || !(0.0..=1.0).contains(&t)
        || !(0.0..=1.0).contains(&r) || !(0.0..=1.0).contains(&b)
        || l >= r || t >= b
    {
        return Err(format!("invalid crop rect: l={l} t={t} r={r} b={b}"));
    }
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Crop { l, t, r, b })
}

/// Straighten a file by `angle` degrees (clamped to -15..15 by
/// `edits::push_tilt`), writing through the sidecar first and re-rendering
/// same as `rotate_file`. An angle that normalises to zero removes a trailing
/// tilt instead of storing a no-op.
pub fn tilt_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    angle: f32,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Tilt { angle })
}

/// Manually correct red-eye in `rects` (normalised against the current edit
/// space), writing through the sidecar first and re-rendering same as
/// `rotate_file`.
///
/// Each rect needs `l < r` and `t < b`, all coordinates in `[0, 1]`, same
/// validation shape as `crop_file`. An empty rect list removes a trailing
/// redeye instead of storing a no-op (`edits::push_redeye`'s empty-list rule).
pub fn redeye_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    rects: Vec<edits::RedeyeRect>,
) -> Result<FileRow, String> {
    for r in &rects {
        if !(0.0..=1.0).contains(&r.l) || !(0.0..=1.0).contains(&r.t)
            || !(0.0..=1.0).contains(&r.r) || !(0.0..=1.0).contains(&r.b)
            || r.l >= r.r || r.t >= r.b
        {
            return Err(format!("invalid redeye rect: l={} t={} r={} b={}", r.l, r.t, r.r, r.b));
        }
    }
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Redeye(rects))
}

/// Manual tone controls -- fill light, highlights, shadows, temperature --
/// writing through the sidecar first and re-rendering same as `rotate_file`.
///
/// `fill`, `highlights`, `shadows` must be in `0.0..=1.0`; `temperature` in
/// `-1.0..=1.0` (same validated-then-clamped-again shape as `crop_file` and
/// `redeye_file`: `edits::push_tune` clamps defensively, but a request
/// outside range is rejected here rather than silently clamped, matching
/// `redeye_file`'s contract). All four within tolerance of zero removes a
/// trailing tune instead of storing a no-op.
///
/// Also clears any live-preview renders left over from dragging the sliders
/// (`preview_tune`) for this file's hash, so they don't accumulate once the
/// user commits a value -- except one whose digest matches the value just
/// committed, which is not a leftover: it is now the real render.
pub fn tune_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    fill: f32,
    highlights: f32,
    shadows: f32,
    temperature: f32,
) -> Result<FileRow, String> {
    if !(0.0..=1.0).contains(&fill)
        || !(0.0..=1.0).contains(&highlights)
        || !(0.0..=1.0).contains(&shadows)
        || !(-1.0..=1.0).contains(&temperature)
    {
        return Err(format!(
            "invalid tune values: fill={fill} highlights={highlights} shadows={shadows} temperature={temperature}"
        ));
    }
    let row = write_edit_and_rerender(
        state,
        emitter,
        file_id,
        SidecarField::Tune { fill, highlights, shadows, temperature },
    )?;

    if let Some(hash) = &row.hash {
        discard_tune_previews_for_hash(state, hash, row.edit_digest.as_deref());
    }

    Ok(row)
}

/// Toggle Picasa "Auto Contrast" (global luminance stretch) on or off for a
/// file, writing through the sidecar first and re-rendering same as
/// `rotate_file`. See `edits::push_autolight` for the toggle/at-most-one
/// rule.
pub fn autolight_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::AutoLight)
}

/// Toggle Picasa "Auto Color" (gray-world white balance) on or off, same
/// shape as `autolight_file`.
pub fn autocolor_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::AutoColor)
}

/// Toggle Picasa "I'm Feeling Lucky" (autolight + autocolor composed) on or
/// off, same shape as `autolight_file`.
pub fn enhance_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Enhance)
}

/// Return a file's current edit-op list as JSON, read straight from the
/// sidecar. Empty list when the file has no edits.
///
/// The viewer fetches this on open and again whenever a returned `FileRow`'s
/// `edit_digest` changes, to seed the crop/straighten controls when
/// re-entering a mode and to know which op `undo_edit` just popped, for the
/// in-session redo stack.
pub fn get_edits(state: &AppState, file_id: i64) -> Result<Vec<edits::EditOp>, String> {
    let db = state.db.clone();
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;
    load_current_edits(&meta.folder_path, &meta.name)
}

/// Warm and identify the render of "every op except a trailing op of `kind`"
/// for a file. `kind` is `"crop"` or `"tilt"`.
///
/// A trailing crop's rect (or a trailing tilt's angle) is defined in the
/// coordinate space the ops before it produce, not the final rendered image.
/// Re-entering that edit mode has to show the photo as it looked right before
/// that op, or the overlay/slider would not line up with what Apply is about
/// to compose against. Returns `None` when the log is empty or its trailing
/// op is not of `kind`; the mode then falls back to today's behaviour: the
/// fully-rendered image, fresh defaults.
pub fn ensure_mode_view(
    state: &AppState,
    file_id: i64,
    kind: String,
) -> Result<Option<String>, String> {
    // "redeye" deliberately has no case here: redeye is dimension-preserving,
    // so its mode overlays boxes on the file's current fully-rendered image
    // and the box coordinates still line up -- there is no earlier coordinate
    // space to seed from, unlike crop/tilt which change the image's
    // dimensions (edits::OpKind's doc comment). "tune" IS
    // dimension-preserving like redeye, but has a case here anyway: its
    // sliders preview by running `apply_tune` directly on the pre-op pixels
    // (`preview_tune`), and previewing against the post-tune render would
    // compound the curve on every drag instead of replacing it, the same
    // reason a re-crop needs the pre-crop pixels.
    let op_kind = match kind.as_str() {
        "crop" => edits::OpKind::Crop,
        "tilt" => edits::OpKind::Tilt,
        "tune" => edits::OpKind::Tune,
        "retouch" => edits::OpKind::Retouch,
        "text" => edits::OpKind::Text,
        other => return Err(format!("ensure_mode_view: unknown kind {other:?}")),
    };

    let db = state.db.clone();
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;
    let hash = meta
        .hash
        .ok_or_else(|| "file has no hash yet -- open it in the viewer first".to_string())?;

    ensure_mode_view_render(&meta.folder_path, &meta.name, &hash, op_kind, &state.cache_dir)
}

/// Non-command tail of `ensure_mode_view`, factored out so it can be unit
/// tested without a live `AppState` (same split as `ensure_edited_view_cache`).
fn ensure_mode_view_render(
    folder_path: &str,
    name: &str,
    hash: &str,
    kind: edits::OpKind,
    cache_dir: &Path,
) -> Result<Option<String>, String> {
    let ops = load_current_edits(folder_path, name)?;
    let reduced = match edits::without_trailing_op(&ops, kind) {
        Some(r) => r,
        None => return Ok(None),
    };

    let file_path = PathBuf::from(folder_path).join(name);
    let bytes = std::fs::read(&file_path)
        .map_err(|e| format!("cannot read {}: {e}", file_path.display()))?;

    edits::render_and_cache_both(&bytes, thumbnails::ext_of(name), hash, &reduced, cache_dir).map(Some)
}

/// Live preview of the tune sliders: runs `edits::apply_tune` on the cached
/// 1280 render of the file's edit log with any trailing tune stripped --
/// exactly the render `ensure_mode_view("tune")` produces, or the file's
/// ordinary current 1280 render when the log has no trailing tune -- so a
/// slider drag pays for one small JPEG decode and a LUT pass instead of
/// redecoding the original file on every move.
///
/// Same range validation as `tune_file`. Writes the 1280 class only (a grid
/// thumbnail is never visible while dragging a slider, so rendering the 256
/// class here would be wasted work) to `edited_cache_path(cache_dir, hash,
/// 1280, digest)`, where `digest` is `edit_digest` of the reduced log with
/// this call's candidate tune appended -- the ordinary edited-render address,
/// not a separate scratch location. That is deliberate: it is the exact
/// digest `tune_file` would commit to if the user stopped dragging at these
/// values, so landing on a value the preview already rendered costs no
/// further render. Returns that digest, the same value `ensure_mode_view`
/// returns, for the UI to fold into `file.edit_digest` the same way.
///
/// Because this reuses the real cache address, `discard_tune_previews` needs
/// a separate record of which digests were only ever previews so it knows
/// which files it may delete -- see `AppState::tune_previews`.
pub fn preview_tune(
    state: &AppState,
    file_id: i64,
    fill: f32,
    highlights: f32,
    shadows: f32,
    temperature: f32,
) -> Result<String, String> {
    if !(0.0..=1.0).contains(&fill)
        || !(0.0..=1.0).contains(&highlights)
        || !(0.0..=1.0).contains(&shadows)
        || !(-1.0..=1.0).contains(&temperature)
    {
        return Err(format!(
            "invalid tune values: fill={fill} highlights={highlights} shadows={shadows} temperature={temperature}"
        ));
    }

    preview_candidate(
        state,
        file_id,
        edits::OpKind::Tune,
        &|ops| edits::push_tune(ops, fill, highlights, shadows, temperature),
        &|img| edits::apply_tune(img, fill, highlights, shadows, temperature),
    )
}

/// The live-preview machinery behind `preview_tune`, `preview_retouch` and
/// `preview_text`: render the log minus its trailing op of `kind` (cached
/// 1280 mode view, produced on demand), apply the candidate op to that
/// image in memory, file the JPEG under the digest of the log with the
/// candidate pushed (so the viewer fetches it like any render), and record
/// the digest as a preview so `discard_tune_previews` can remove it later.
/// Serves the committed render untouched when the candidate equals it.
fn preview_candidate(
    state: &AppState,
    file_id: i64,
    kind: edits::OpKind,
    push: &dyn Fn(&mut Vec<edits::EditOp>),
    apply: &dyn Fn(image::DynamicImage) -> image::DynamicImage,
) -> Result<String, String> {
    let db = state.db.clone();
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;
    let hash = meta
        .hash
        .ok_or_else(|| "file has no hash yet -- open it in the viewer first".to_string())?;

    let ops = load_current_edits(&meta.folder_path, &meta.name)?;
    let source_ops = edits::without_trailing_op(&ops, kind).unwrap_or_else(|| ops.clone());
    let size = scanner::VIEW_THUMB_SIZE;

    // A log with no trailing tune to strip renders through the ordinary
    // per-file path (plain when the file has no edits at all, digest-suffixed
    // otherwise); a log with a trailing tune stripped always renders through
    // the digest-suffixed mode-view path, same as `ensure_mode_view_render`
    // (`render_and_cache_both` never special-cases an empty op list).
    let source_digest = edits::edit_digest(&source_ops);
    let digest_path = thumbnails::edited_cache_path(&state.cache_dir, &hash, size, &source_digest);
    let plain_path = thumbnails::cache_path(&state.cache_dir, &hash, size);
    let source_path = if source_ops.is_empty() { &plain_path } else { &digest_path };

    let source_bytes = match std::fs::read(source_path) {
        Ok(b) => b,
        Err(_) => {
            // Not cached yet -- produce it the same way `ensure_mode_view_render`
            // does rather than erroring.
            let file_path = PathBuf::from(&meta.folder_path).join(&meta.name);
            let original_bytes = std::fs::read(&file_path)
                .map_err(|e| format!("cannot read {}: {e}", file_path.display()))?;
            edits::render_and_cache_both(&original_bytes, thumbnails::ext_of(&meta.name), &hash, &source_ops, &state.cache_dir)?;
            std::fs::read(&digest_path)
                .map_err(|e| format!("cannot read freshly rendered {}: {e}", digest_path.display()))?
        }
    };

    // The digest this preview is filed under: the reduced log with the
    // candidate tune appended, via `push_tune` itself so clamping and the
    // all-zero-removes-it rule match `tune_file` exactly.
    let mut candidate_ops = source_ops.clone();
    push(&mut candidate_ops);
    let preview_digest = edits::edit_digest(&candidate_ops);

    // Same values as the committed trailing tune: the real render already
    // sits at this digest, made from the original by `tune_file`. Re-encoding
    // the 1280 over it would quietly degrade a committed render, so serve it
    // as is.
    if !ops.is_empty() && preview_digest == edits::edit_digest(&ops) {
        return Ok(preview_digest);
    }

    let img = image::load_from_memory(&source_bytes)
        .map_err(|e| format!("cannot decode cached render: {e}"))?;
    let previewed = apply(img);
    let jpeg = thumbnails::encode_jpeg(&previewed).map_err(|e| e.to_string())?;

    let preview_path = thumbnails::edited_cache_path(&state.cache_dir, &hash, size, &preview_digest);
    thumbnails::write_cache(&preview_path, &jpeg).map_err(|e| e.to_string())?;

    state
        .tune_previews
        .lock()
        .unwrap()
        .entry(hash)
        .or_default()
        .insert(preview_digest.clone());

    Ok(preview_digest)
}

/// Remove every live-preview 1280 render `preview_tune` wrote for a file,
/// e.g. when the tune mode is backed out of without committing a value,
/// keeping whichever one (if any) equals the file's current real
/// `edit_digest` -- a preview that became the committed render is no longer a
/// preview. Ok (a no-op) when none exist, same "still succeeds" contract as
/// `undo_edit` on an already-empty log.
pub fn discard_tune_previews(state: &AppState, file_id: i64) -> Result<(), String> {
    let db = state.db.clone();
    let meta = db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;
    let Some(hash) = meta.hash else { return Ok(()) };

    let current_ops = load_current_edits(&meta.folder_path, &meta.name)?;
    let keep = (!current_ops.is_empty()).then(|| edits::edit_digest(&current_ops));

    discard_tune_previews_for_hash(state, &hash, keep.as_deref());
    Ok(())
}

/// Non-command tail of `discard_tune_previews`, also called by `tune_file`
/// after a successful write so committing a value cleans up the previews the
/// drag left behind (passing its own new digest as `keep`, for the same
/// reason: a preview that just became the real render must survive). Removes
/// the recorded digests' 1280 files from the real cache and clears the
/// record for `hash`; best-effort deletes, same contract as
/// `thumbnails::sweep_hash`.
fn discard_tune_previews_for_hash(state: &AppState, hash: &str, keep: Option<&str>) {
    let mut previews = state.tune_previews.lock().unwrap();
    let Some(digests) = previews.remove(hash) else { return };
    for digest in digests {
        if Some(digest.as_str()) == keep {
            continue;
        }
        let path = thumbnails::edited_cache_path(&state.cache_dir, hash, scanner::VIEW_THUMB_SIZE, &digest);
        let _ = std::fs::remove_file(path);
    }
}

/// Pop the last op off a file's edit log (Ctrl+Z in the viewer), writing
/// through the sidecar and re-rendering same as `rotate_file`. Still `Ok` (a
/// no-op) when the log is already empty.
pub fn undo_edit<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Undo)
}

/// Drop a file's entire edit log at once ("Undo all edits" in the viewer
/// sidebar), writing through the sidecar same as `rotate_file`. Still `Ok` (a
/// no-op) when the log is already empty.
pub fn clear_edits<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::ClearEdits)
}

/// Replace a file's whole edit log with `ops` (Edit > Paste All Effects).
/// Exact: the caller decides which ops to send (the UI drops red-eye, retouch
/// and unknown ops at Copy time); an empty list is `clear_edits`. Sidecar
/// only, same re-render as `rotate_file`.
pub fn set_edits<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    ops: Vec<edits::EditOp>,
) -> Result<FileRow, String> {
    write_edit_and_rerender(state, emitter, file_id, SidecarField::ReplaceEdits(ops))
}

/// Set a video's trim to play from `in_ms` to `out_ms`, or remove it with
/// `None`. The trim is stored in the sidecar's edit log like an image edit;
/// nothing is re-encoded. The grid thumbnail becomes a frame at the in-point.
pub fn trim_file<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    trim: Option<(i64, i64)>,
) -> Result<FileRow, String> {
    if let Some((in_ms, out_ms)) = trim {
        if in_ms < 0 || out_ms - in_ms < MIN_TRIM_MS {
            return Err(format!("a trim must keep at least {MIN_TRIM_MS} ms"));
        }
    }
    let meta = state
        .db
        .get_file_meta_for_write(file_id)
        .map_err(|e| format!("DB error: {e}"))?
        .ok_or_else(|| format!("file {file_id} not found"))?;
    if !crate::video::is_video_name(&meta.name) {
        return Err(format!("{} is not a video", meta.name));
    }
    write_edit_and_rerender(state, emitter, file_id, SidecarField::Trim(trim))
}

/// The shortest trim `trim_file` accepts.
pub const MIN_TRIM_MS: i64 = 100;

/// Shared tail of `rotate_file`/`crop_file`/`tilt_file`: write the edit
/// through the sidecar (ordered path, via `write_sidecar_field`), then, if
/// the file still has edits after normalisation, re-render and cache the
/// 256/1280 classes for it so the grid and viewer show the new pixels without
/// waiting for anything else to trigger it.
///
/// If the edit log normalised back to empty (e.g. four quarter turns, a
/// tilt undone back to 0, or a crop reset to full-frame), no re-render is
/// needed: the plain hash-addressed cache is already correct and
/// `FileRow.edit_digest` is `None`, so callers naturally fall back to the
/// unedited thumbnail URL.
fn write_edit_and_rerender<E: ScanEmitter>(
    state: &AppState,
    emitter: &E,
    file_id: i64,
    field: SidecarField,
) -> Result<FileRow, String> {
    // A video takes only its trim, and undoing or clearing edits (which can
    // only remove a trim); every other edit is an image edit with no render to
    // apply it to.
    let is_video = matches!(state.db.get_file_meta_for_write(file_id), Ok(Some(meta)) if crate::video::is_video_name(&meta.name));
    if is_video && !matches!(field, SidecarField::Trim(_) | SidecarField::Undo | SidecarField::ClearEdits) {
        return Err("image edits do not apply to a video".to_string());
    }
    let row = write_sidecar_field(state, &emitter.clone(), file_id, field)?;
    if is_video {
        if let (Some(digest), Some(hash)) = (&row.edit_digest, &row.hash) {
            let meta = state.db.get_file_meta_for_write(file_id).map_err(|e| format!("DB error: {e}"))?.ok_or_else(|| format!("file {file_id} not found"))?;
            let ops = load_current_edits(&meta.folder_path, &meta.name)?;
            let file_path = PathBuf::from(&meta.folder_path).join(&meta.name);
            // The trim is saved either way; a missing poster only leaves the old one showing.
            if let Err(e) = scanner::write_trimmed_poster(&file_path, hash, digest, edits::trim_of(&ops).map_or(0, |t| t.0), &state.cache_dir) {
                eprintln!("[video] no poster at the trim for {}: {e}", file_path.display());
            }
        }
        return Ok(row);
    }

    if row.edit_digest.is_some() {
        let db = state.db.clone();
        let meta = db
            .get_file_meta_for_write(file_id)
            .map_err(|e| format!("DB error: {e}"))?
            .ok_or_else(|| format!("file {file_id} not found"))?;
        let file_path = PathBuf::from(&meta.folder_path).join(&meta.name);
        let hash = meta.hash.ok_or_else(|| "file has no hash after edit write".to_string())?;

        let ops = load_current_edits(&meta.folder_path, &meta.name)?;

        let bytes = std::fs::read(&file_path)
            .map_err(|e| format!("cannot read {}: {e}", file_path.display()))?;

        // Digest computed here is `edit_digest(&ops)` by construction, same as
        // `row.edit_digest` (derived from the same freshly-written entry), so
        // there is nothing further to reconcile against the row.
        edits::render_and_cache_both(&bytes, thumbnails::ext_of(&meta.name), &hash, &ops, &state.cache_dir)?;
    }

    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::make_test_jpeg;

    // ── load_current_edits (get_edits' read path) ───────

    #[test]
    fn load_current_edits_round_trips_through_the_sidecar() {
        let folder = tempfile::TempDir::new().unwrap();

        let ops = vec![edits::EditOp::Rotate { turns: 1 }, edits::EditOp::Tilt { angle: 2.5 }];
        let mut sf = sidecar::SidecarFile::new();
        let entry = sidecar::SidecarEntry {
            hash: "aabbcc0000000000000000000000000000000001".to_string(),
            edits: Some(ops.clone()),
            ..Default::default()
        };
        sf.files.insert("photo.jpg".to_string(), entry);
        sidecar::save(folder.path(), &sf).unwrap();

        let read_back = load_current_edits(folder.path().to_str().unwrap(), "photo.jpg").unwrap();
        assert_eq!(read_back, ops);
    }

    #[test]
    fn load_current_edits_is_empty_for_a_file_with_no_sidecar_entry() {
        let folder = tempfile::TempDir::new().unwrap();
        let read_back = load_current_edits(folder.path().to_str().unwrap(), "photo.jpg").unwrap();
        assert!(read_back.is_empty());
    }

    // ── ensure_mode_view_render (seed crop/straighten from the ─────
    // pre-op render) ───────────────────────────────────────────────────────

    fn write_sidecar_with_edits(folder: &Path, name: &str, hash: &str, ops: Vec<edits::EditOp>) {
        let mut sf = sidecar::SidecarFile::new();
        let entry = sidecar::SidecarEntry { hash: hash.to_string(), edits: Some(ops), ..Default::default() };
        sf.files.insert(name.to_string(), entry);
        sidecar::save(folder, &sf).unwrap();
    }

    #[test]
    fn ensure_mode_view_render_is_none_without_a_trailing_op_of_that_kind() {
        let folder = tempfile::TempDir::new().unwrap();
        let cache_dir = tempfile::TempDir::new().unwrap();
        let bytes = make_test_jpeg(4, 2);
        std::fs::write(folder.path().join("photo.jpg"), &bytes).unwrap();

        use sha1::{Digest, Sha1};
        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let hash = format!("{:x}", hasher.finalize());

        // Trailing op is Rotate, not Crop: nothing to seed.
        write_sidecar_with_edits(folder.path(), "photo.jpg", &hash, vec![edits::EditOp::Rotate { turns: 1 }]);

        let result = ensure_mode_view_render(
            folder.path().to_str().unwrap(), "photo.jpg", &hash, edits::OpKind::Crop, cache_dir.path(),
        )
        .unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn ensure_mode_view_render_renders_the_pre_crop_image_and_leaves_an_earlier_rotate() {
        let folder = tempfile::TempDir::new().unwrap();
        let cache_dir = tempfile::TempDir::new().unwrap();
        let bytes = make_test_jpeg(4, 2);
        std::fs::write(folder.path().join("photo.jpg"), &bytes).unwrap();

        use sha1::{Digest, Sha1};
        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let hash = format!("{:x}", hasher.finalize());

        // rotate (4x2 -> 2x4), then a trailing crop against THAT space.
        let ops = vec![
            edits::EditOp::Rotate { turns: 1 },
            edits::EditOp::Crop { l: 0.0, t: 0.0, r: 1.0, b: 0.5 },
        ];
        write_sidecar_with_edits(folder.path(), "photo.jpg", &hash, ops);

        let digest = ensure_mode_view_render(
            folder.path().to_str().unwrap(), "photo.jpg", &hash, edits::OpKind::Crop, cache_dir.path(),
        )
        .unwrap()
        .expect("a trailing crop must produce a pre-crop render");

        // The reduced list is just the rotate: 4x2 -> 2x4, no crop applied.
        let expected_digest = edits::edit_digest(&[edits::EditOp::Rotate { turns: 1 }]);
        assert_eq!(digest, expected_digest);

        let view_path = thumbnails::edited_cache_path(cache_dir.path(), &hash, scanner::VIEW_THUMB_SIZE, &digest);
        let view_img = image::load_from_memory(&std::fs::read(&view_path).unwrap()).unwrap();
        assert_eq!((view_img.width(), view_img.height()), (2, 4));
    }

    #[test]
    fn ensure_mode_view_render_is_none_when_an_earlier_crop_sits_under_a_later_rotate() {
        let folder = tempfile::TempDir::new().unwrap();
        let cache_dir = tempfile::TempDir::new().unwrap();
        let bytes = make_test_jpeg(4, 2);
        std::fs::write(folder.path().join("photo.jpg"), &bytes).unwrap();

        use sha1::{Digest, Sha1};
        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let hash = format!("{:x}", hasher.finalize());

        // Crop first, then rotate: the trailing op is the rotate, so an
        // earlier crop must NOT be treated as seedable.
        let ops = vec![
            edits::EditOp::Crop { l: 0.0, t: 0.0, r: 1.0, b: 0.5 },
            edits::EditOp::Rotate { turns: 1 },
        ];
        write_sidecar_with_edits(folder.path(), "photo.jpg", &hash, ops);

        let result = ensure_mode_view_render(
            folder.path().to_str().unwrap(), "photo.jpg", &hash, edits::OpKind::Crop, cache_dir.path(),
        )
        .unwrap();
        assert_eq!(result, None);
    }
}
