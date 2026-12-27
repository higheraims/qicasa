//! Edit log model and render pipeline.
//!
//! `EditOp` is the typed op envelope stored in `SidecarEntry.edits`. `rotate`,
//! `crop`, `tilt`, `redeye`, `autolight`, `autocolor`, `enhance`, and `tune` are
//! implemented; every other op name round-trips as `Unknown` so a newer app's
//! edit is never silently destroyed by an older one's read-modify-write, and it
//! marks the whole log unrenderable.
//!
//! `render_edited` is the one function that applies an edit log on top of the
//! original image bytes for display; export will call it with `target_long_edge
//! = None` for full resolution.

use std::path::Path;

use image::{DynamicImage, RgbImage};
use serde::de::Deserializer;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::scanner;
use crate::thumbnails::{self, ThumbnailError};

// ── Op envelope ────────────────────────────────────────────────────────────────

/// One edit-log op. `Rotate`, `Crop`, `Tilt`, `Redeye`, `AutoLight`,
/// `AutoColor`, and `Enhance` are the ops implemented so far; `Unknown`
/// carries the raw JSON of any op this build does not recognise.
#[derive(Debug, Clone, PartialEq)]
pub enum EditOp {
    /// Clockwise quarter turns, 1..3 (0 turns is never stored; see `push_rotate`).
    Rotate { turns: u8 },
    /// Normalised crop rect against the space produced by the ops before it.
    /// `l`,`t`,`r`,`b` are fractions of width/height, `l < r` and `t < b`.
    Crop { l: f32, t: f32, r: f32, b: f32 },
    /// Straighten angle in degrees, clamped to -15..15. Positive rotates the
    /// image content clockwise; the render auto-zooms so no empty canvas shows.
    Tilt { angle: f32 },
    /// Manual red-eye correction: one or more normalised rects against the space
    /// produced by the ops before it, same rule as `Crop`. Each rect needs `l <
    /// r`, `t < b`, all coordinates in [0, 1] (checked by the `redeye_file`
    /// command before this op is ever pushed).
    Redeye { rects: Vec<RedeyeRect> },
    /// Picasa "Auto Contrast": global luminance stretch, no parameters. Toggled
    /// by `push_autolight`; at most one per log.
    AutoLight,
    /// Picasa "Auto Color": gray-world white balance, no parameters. Toggled by
    /// `push_autocolor`; at most one per log.
    AutoColor,
    /// Picasa "I'm Feeling Lucky": autolight then autocolor composed, no
    /// parameters. Toggled by `push_enhance`; at most one per log.
    Enhance,
    /// Manual tone controls, Picasa's Tuning tab: `fill`, `highlights`,
    /// `shadows` in 0..=1 (0 = off, matching the sliders' left-end default),
    /// `temperature` in -1..=1 (negative cooler, positive warmer, 0 = off,
    /// matching the slider's centred default). Mirrors Picasa's `finetune2` ini
    /// token, minus the Neutral Color Picker and the two auto wands (out of
    /// scope for this slice). Dimension-preserving. Pushed by `push_tune`, which
    /// replaces a trailing `Tune` the same way `push_tilt` replaces a trailing
    /// `Tilt`, so undo is a pop.
    Tune { fill: f32, highlights: f32, shadows: f32, temperature: f32 },
    /// A named effect from Picasa's Effects tabs. `name` is one of
    /// [`EFFECT_NAMES`]; a name this build does not know deserialises as
    /// `Unknown`, so the log stays unrenderable rather than half-applied.
    /// `amount` is the effect's strength in 0..=1 (`effect_neutral(name)` is the
    /// value that means "no change": 0.5 for saturation, 0 for the rest, and
    /// `push_effect` drops the op there). `color` (tint, filtered B&W, graduated
    /// tint), `center` (normalised, soft focus / focal B&W / the graduated
    /// tint's position) and `radius` (normalised to the long edge) are only read
    /// by the effects that use them. Dimension-preserving, so it composes after
    /// crop/tilt freely, except border/drop_shadow/museum_matte/polaroid, which
    /// grow the canvas.
    Effect { name: String, amount: f32, color: Option<[u8; 3]>, center: Option<[f32; 2]>, radius: Option<f32> },
    /// Picasa's Retouch: clone strokes, each copying a feathered disc of radius
    /// `r` (fraction of the long edge) from `(sx, sy)` onto `(x, y)`, all
    /// normalised against the space the ops before it produce (the `Crop` rule).
    /// The list is the whole state of the tool: pushed by `push_retouch`, which
    /// replaces a trailing `Retouch`; empty removes. Dimension-preserving.
    Retouch { strokes: Vec<RetouchStroke> },
    /// Picasa's Text: captions rendered into the image with the bundled
    /// Liberation Sans. Each item is anchored at its centre `(x, y)`
    /// (normalised), `size` is the line height as a fraction of the image
    /// height. Whole-state list like `Retouch`; dimension-preserving.
    Text { items: Vec<TextItem> },
    /// A video's trim: play from `in_ms` to `out_ms`, both from the start of
    /// the file, `0 <= in_ms < out_ms`. Nothing is re-encoded; playback and the
    /// poster frame read it. At most one per log, set by `push_trim`. Images
    /// never carry it, and rendering skips it.
    Trim { in_ms: i64, out_ms: i64 },
    Unknown(Value),
}

/// One retouch clone stroke, normalised coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RetouchStroke {
    pub x: f32,
    pub y: f32,
    pub sx: f32,
    pub sy: f32,
    pub r: f32,
}

/// One text item. `outline` draws a contrasting edge first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextItem {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub color: [u8; 3],
    #[serde(default)]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline: Option<[u8; 3]>,
}

#[derive(Deserialize)]
struct RetouchFields {
    strokes: Vec<RetouchStroke>,
}

#[derive(Deserialize)]
struct TextFields {
    items: Vec<TextItem>,
}

/// Effect names this build renders, in Picasa's tab order.
pub const EFFECT_NAMES: &[&str] = &[
    "sharpen",
    "sepia",
    "bw",
    "warmify",
    "film_grain",
    "tint",
    "saturation",
    "soft_focus",
    "glow",
    "filtered_bw",
    "focal_bw",
    "graduated_tint",
    "infrared",
    "lomo",
    "holga",
    "hdr",
    "cinemascope",
    "orton",
    "sixties",
    "invert",
    "heat_map",
    "cross_process",
    "posterize",
    "duotone",
    "boost",
    "soften",
    "vignette",
    "pixelate",
    "focal_zoom",
    "pencil_sketch",
    "neon",
    "comic_book",
    "border",
    "drop_shadow",
    "museum_matte",
    "polaroid",
];

pub fn is_known_effect(name: &str) -> bool {
    EFFECT_NAMES.contains(&name)
}

/// The `amount` at which an effect does nothing; `push_effect` removes the
/// op there so "slider back to the start" and "effect off" are one state.
pub fn effect_neutral(name: &str) -> f32 {
    if name == "saturation" { 0.5 } else { 0.0 }
}

/// One red-eye correction rect, normalised [0,1] in the coordinate space
/// produced by the ops before the `Redeye` op that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RedeyeRect {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

/// Shape used only to recognise a well-formed rotate op during deserialize.
#[derive(Deserialize)]
struct RotateFields {
    turns: u8,
}

/// Shape used only to recognise a well-formed crop op during deserialize.
#[derive(Deserialize)]
struct CropFields {
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}

/// Shape used only to recognise a well-formed tilt op during deserialize.
#[derive(Deserialize)]
struct TiltFields {
    angle: f32,
}

/// Shape used only to recognise a well-formed redeye op during deserialize.
#[derive(Deserialize)]
struct RedeyeFields {
    rects: Vec<RedeyeRect>,
}

/// Shape used only to recognise a well-formed trim op during deserialize.
#[derive(Deserialize)]
struct TrimFields {
    in_ms: i64,
    out_ms: i64,
}

/// Shape used only to recognise a well-formed tune op during deserialize.
#[derive(Deserialize)]
struct TuneFields {
    fill: f32,
    highlights: f32,
    shadows: f32,
    temperature: f32,
}

impl Serialize for EditOp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            EditOp::Rotate { turns } => {
                serde_json::json!({ "op": "rotate", "turns": turns }).serialize(serializer)
            }
            EditOp::Crop { l, t, r, b } => {
                serde_json::json!({ "op": "crop", "l": l, "t": t, "r": r, "b": b })
                    .serialize(serializer)
            }
            EditOp::Tilt { angle } => {
                serde_json::json!({ "op": "tilt", "angle": angle }).serialize(serializer)
            }
            EditOp::Redeye { rects } => {
                serde_json::json!({ "op": "redeye", "rects": rects }).serialize(serializer)
            }
            EditOp::AutoLight => serde_json::json!({ "op": "autolight" }).serialize(serializer),
            EditOp::AutoColor => serde_json::json!({ "op": "autocolor" }).serialize(serializer),
            EditOp::Enhance => serde_json::json!({ "op": "enhance" }).serialize(serializer),
            EditOp::Tune { fill, highlights, shadows, temperature } => serde_json::json!({
                "op": "tune",
                "fill": fill,
                "highlights": highlights,
                "shadows": shadows,
                "temperature": temperature,
            })
            .serialize(serializer),
            EditOp::Retouch { strokes } => {
                serde_json::json!({ "op": "retouch", "strokes": strokes }).serialize(serializer)
            }
            EditOp::Text { items } => {
                serde_json::json!({ "op": "text", "items": items }).serialize(serializer)
            }
            EditOp::Effect { name, amount, color, center, radius } => {
                // Only the parameters an effect carries are written, so the
                // digest of {sepia 1.0} is the same whether or not a caller
                // passed `None`s along.
                let mut m = serde_json::Map::new();
                m.insert("op".into(), "effect".into());
                m.insert("name".into(), name.as_str().into());
                m.insert("amount".into(), serde_json::json!(amount));
                if let Some(c) = color {
                    m.insert("color".into(), serde_json::json!(c));
                }
                if let Some(c) = center {
                    m.insert("center".into(), serde_json::json!(c));
                }
                if let Some(r) = radius {
                    m.insert("radius".into(), serde_json::json!(r));
                }
                Value::Object(m).serialize(serializer)
            }
            EditOp::Trim { in_ms, out_ms } => {
                serde_json::json!({ "op": "trim", "in_ms": in_ms, "out_ms": out_ms }).serialize(serializer)
            }
            EditOp::Unknown(v) => v.serialize(serializer),
        }
    }
}

#[derive(Deserialize)]
struct EffectFields {
    name: String,
    #[serde(default = "one")]
    amount: f32,
    #[serde(default)]
    color: Option<[u8; 3]>,
    #[serde(default)]
    center: Option<[f32; 2]>,
    #[serde(default)]
    radius: Option<f32>,
}

fn one() -> f32 {
    1.0
}

impl<'de> Deserialize<'de> for EditOp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Parse into a generic Value first so an op we don't recognise (or a
        // malformed known op) is preserved whole rather than rejected.
        let value = Value::deserialize(deserializer)?;
        match value.get("op").and_then(Value::as_str) {
            Some("rotate") => {
                if let Ok(fields) = serde_json::from_value::<RotateFields>(value.clone()) {
                    return Ok(EditOp::Rotate { turns: fields.turns });
                }
            }
            Some("crop") => {
                if let Ok(fields) = serde_json::from_value::<CropFields>(value.clone()) {
                    return Ok(EditOp::Crop {
                        l: fields.l,
                        t: fields.t,
                        r: fields.r,
                        b: fields.b,
                    });
                }
            }
            Some("tilt") => {
                if let Ok(fields) = serde_json::from_value::<TiltFields>(value.clone()) {
                    return Ok(EditOp::Tilt { angle: fields.angle });
                }
            }
            Some("redeye") => {
                if let Ok(fields) = serde_json::from_value::<RedeyeFields>(value.clone()) {
                    return Ok(EditOp::Redeye { rects: fields.rects });
                }
            }
            // Parameterless ops: any object carrying this "op" value is
            // well-formed, no fields struct to validate against.
            Some("autolight") => return Ok(EditOp::AutoLight),
            Some("autocolor") => return Ok(EditOp::AutoColor),
            Some("enhance") => return Ok(EditOp::Enhance),
            Some("tune") => {
                if let Ok(fields) = serde_json::from_value::<TuneFields>(value.clone()) {
                    return Ok(EditOp::Tune {
                        fill: fields.fill,
                        highlights: fields.highlights,
                        shadows: fields.shadows,
                        temperature: fields.temperature,
                    });
                }
            }
            Some("retouch") => {
                if let Ok(f) = serde_json::from_value::<RetouchFields>(value.clone()) {
                    return Ok(EditOp::Retouch { strokes: f.strokes });
                }
            }
            Some("text") => {
                if let Ok(f) = serde_json::from_value::<TextFields>(value.clone()) {
                    return Ok(EditOp::Text { items: f.items });
                }
            }
            Some("trim") => {
                if let Ok(f) = serde_json::from_value::<TrimFields>(value.clone()) {
                    if 0 <= f.in_ms && f.in_ms < f.out_ms {
                        return Ok(EditOp::Trim { in_ms: f.in_ms, out_ms: f.out_ms });
                    }
                }
            }
            Some("effect") => {
                if let Ok(f) = serde_json::from_value::<EffectFields>(value.clone()) {
                    if is_known_effect(&f.name) {
                        return Ok(EditOp::Effect {
                            name: f.name,
                            amount: f.amount,
                            color: f.color,
                            center: f.center,
                            radius: f.radius,
                        });
                    }
                }
            }
            _ => {}
        }
        Ok(EditOp::Unknown(value))
    }
}

/// True if every op in the log is one this build understands. A renderer meeting
/// an unknown op must show the original rather than apply a partial log;
/// applying ops after a skipped one would render a different picture than the
/// user saved.
pub fn is_renderable(ops: &[EditOp]) -> bool {
    ops.iter().all(|op| !matches!(op, EditOp::Unknown(_)))
}

/// Append a rotate of `turns` clockwise quarter turns (1 or 3 for CW/CCW),
/// collapsing into a trailing rotate op and normalising the total mod 4. A total
/// of 0 removes the op entirely (the UI's append-and-normalise rule).
pub fn push_rotate(ops: &mut Vec<EditOp>, turns: u8) {
    let delta = turns % 4;
    if delta == 0 {
        return;
    }
    if let Some(EditOp::Rotate { turns: last }) = ops.last_mut() {
        let total = (*last + delta) % 4;
        if total == 0 {
            ops.pop();
        } else {
            *last = total;
        }
        return;
    }
    ops.push(EditOp::Rotate { turns: delta });
}

/// True if a crop rect covers (within a small tolerance) the entire frame,
/// i.e. is a no-op crop.
fn is_full_frame_crop(l: f32, t: f32, r: f32, b: f32) -> bool {
    l <= 0.0001 && t <= 0.0001 && r >= 0.9999 && b >= 0.9999
}

/// Append or replace the crop op ("a re-crop replaces a trailing crop"). Unlike
/// `push_rotate`, this does not compose with the previous crop -- the UI always
/// passes the final rect for the whole crop gesture, not a delta. A trailing
/// crop is dropped rather than replaced when the new rect is full-frame, so an
/// undone crop leaves no no-op entry.
pub fn push_crop(ops: &mut Vec<EditOp>, l: f32, t: f32, r: f32, b: f32) {
    if matches!(ops.last(), Some(EditOp::Crop { .. })) {
        ops.pop();
    }
    if !is_full_frame_crop(l, t, r, b) {
        ops.push(EditOp::Crop { l, t, r, b });
    }
}

/// Append or replace the tilt op (angle clamped to -15..15), same
/// replace-not-compose contract as `push_crop`. A trailing tilt is dropped
/// rather than replaced when the new angle is (within tolerance) zero.
pub fn push_tilt(ops: &mut Vec<EditOp>, angle: f32) {
    let angle = angle.clamp(-15.0, 15.0);
    if matches!(ops.last(), Some(EditOp::Tilt { .. })) {
        ops.pop();
    }
    if angle.abs() > 0.0001 {
        ops.push(EditOp::Tilt { angle });
    }
}

/// Append or replace the trailing redeye op with `rects`, same
/// replace-not-compose contract as `push_crop`/`push_tilt`. An empty rects list
/// removes a trailing redeye and stores nothing, mirroring `push_crop`'s
/// full-frame-removes-trailing-crop rule.
pub fn push_redeye(ops: &mut Vec<EditOp>, rects: Vec<RedeyeRect>) {
    if matches!(ops.last(), Some(EditOp::Redeye { .. })) {
        ops.pop();
    }
    if !rects.is_empty() {
        ops.push(EditOp::Redeye { rects });
    }
}

/// Append or replace the trailing tune op, same replace-not-compose contract as
/// `push_crop`/`push_tilt`: clamps `fill`, `highlights`, `shadows` to 0..=1 and
/// `temperature` to -1..=1, then pops a trailing tune before deciding whether to
/// push the new one. All four values within tolerance of zero (the sliders'
/// shared default position) removes a trailing tune and stores nothing,
/// mirroring `push_tilt`'s zero-removes rule.
pub fn push_tune(ops: &mut Vec<EditOp>, fill: f32, highlights: f32, shadows: f32, temperature: f32) {
    let fill = fill.clamp(0.0, 1.0);
    let highlights = highlights.clamp(0.0, 1.0);
    let shadows = shadows.clamp(0.0, 1.0);
    let temperature = temperature.clamp(-1.0, 1.0);
    if matches!(ops.last(), Some(EditOp::Tune { .. })) {
        ops.pop();
    }
    let all_zero = fill.abs() <= 0.0001
        && highlights.abs() <= 0.0001
        && shadows.abs() <= 0.0001
        && temperature.abs() <= 0.0001;
    if !all_zero {
        ops.push(EditOp::Tune { fill, highlights, shadows, temperature });
    }
}

/// Replace the trailing `Retouch` with `strokes`, or append one; an empty list
/// removes it. Coordinates clamp to [0, 1], radius to (0, 0.5].
pub fn push_retouch(ops: &mut Vec<EditOp>, strokes: &[RetouchStroke]) {
    if matches!(ops.last(), Some(EditOp::Retouch { .. })) {
        ops.pop();
    }
    let strokes: Vec<RetouchStroke> = strokes
        .iter()
        .filter(|s| s.r > 0.0)
        .map(|s| RetouchStroke {
            x: s.x.clamp(0.0, 1.0),
            y: s.y.clamp(0.0, 1.0),
            sx: s.sx.clamp(0.0, 1.0),
            sy: s.sy.clamp(0.0, 1.0),
            r: s.r.clamp(0.001, 0.5),
        })
        .collect();
    if !strokes.is_empty() {
        ops.push(EditOp::Retouch { strokes });
    }
}

/// Replace the trailing `Text` with `items`, or append one; an empty list (or
/// only blank texts) removes it.
pub fn push_text(ops: &mut Vec<EditOp>, items: &[TextItem]) {
    if matches!(ops.last(), Some(EditOp::Text { .. })) {
        ops.pop();
    }
    let items: Vec<TextItem> = items
        .iter()
        .filter(|i| !i.text.trim().is_empty())
        .map(|i| TextItem {
            text: i.text.clone(),
            x: i.x.clamp(0.0, 1.0),
            y: i.y.clamp(0.0, 1.0),
            size: i.size.clamp(0.005, 0.5),
            color: i.color,
            bold: i.bold,
            outline: i.outline,
        })
        .collect();
    if !items.is_empty() {
        ops.push(EditOp::Text { items });
    }
}

/// Append a named effect. Re-applying the effect that is already last replaces
/// it, the way `push_tune` replaces a trailing `Tune`, so a strength slider is
/// an undoable single step; a different effect stacks on top (Picasa lets
/// effects pile up). At the effect's neutral amount the op is dropped. Unknown
/// names are ignored.
pub fn push_effect(
    ops: &mut Vec<EditOp>,
    name: &str,
    amount: f32,
    color: Option<[u8; 3]>,
    center: Option<[f32; 2]>,
    radius: Option<f32>,
) {
    if !is_known_effect(name) {
        return;
    }
    let amount = amount.clamp(0.0, 1.0);
    if matches!(ops.last(), Some(EditOp::Effect { name: last, .. }) if last == name) {
        ops.pop();
    }
    if (amount - effect_neutral(name)).abs() <= 0.0001 {
        return;
    }
    let center = center.map(|c| [c[0].clamp(0.0, 1.0), c[1].clamp(0.0, 1.0)]);
    let radius = radius.map(|r| r.clamp(0.0, 2.0));
    ops.push(EditOp::Effect { name: name.to_string(), amount, color, center, radius });
}

/// Toggle `autolight` in the log: remove it if present anywhere, else append at
/// the end. Removal from a non-trailing position is safe because
/// autolight/autocolor/enhance all preserve image dimensions, so lifting one out
/// never invalidates a crop/tilt/redeye rect defined by an op after it.
/// Invariant maintained: at most one autolight op per log.
pub fn push_autolight(ops: &mut Vec<EditOp>) {
    if let Some(pos) = ops.iter().position(|op| matches!(op, EditOp::AutoLight)) {
        ops.remove(pos);
    } else {
        ops.push(EditOp::AutoLight);
    }
}

/// Toggle `autocolor`; see `push_autolight` for the removal-safety reasoning.
pub fn push_autocolor(ops: &mut Vec<EditOp>) {
    if let Some(pos) = ops.iter().position(|op| matches!(op, EditOp::AutoColor)) {
        ops.remove(pos);
    } else {
        ops.push(EditOp::AutoColor);
    }
}

/// Toggle `enhance`; see `push_autolight` for the removal-safety reasoning.
pub fn push_enhance(ops: &mut Vec<EditOp>) {
    if let Some(pos) = ops.iter().position(|op| matches!(op, EditOp::Enhance)) {
        ops.remove(pos);
    } else {
        ops.push(EditOp::Enhance);
    }
}

/// Pop the last op off the list, whatever kind it is (undo). A no-op on an
/// already-empty list, same "still succeeds" contract as the `undo_edit` command
/// built on top of it.
/// Set a video's trim, replacing any earlier one; `None` removes it. A trim
/// that is not `0 <= in < out` is dropped rather than stored.
pub fn push_trim(ops: &mut Vec<EditOp>, trim: Option<(i64, i64)>) {
    ops.retain(|op| !matches!(op, EditOp::Trim { .. }));
    if let Some((in_ms, out_ms)) = trim.filter(|(i, o)| 0 <= *i && i < o) {
        ops.push(EditOp::Trim { in_ms, out_ms });
    }
}

/// The trim in a log, if any.
pub fn trim_of(ops: &[EditOp]) -> Option<(i64, i64)> {
    ops.iter().find_map(|op| match op {
        EditOp::Trim { in_ms, out_ms } => Some((*in_ms, *out_ms)),
        _ => None,
    })
}

pub fn pop_last(ops: &mut Vec<EditOp>) {
    ops.pop();
}

// ── Mode-view seeding ───────────────────────────────────────────

/// Which trailing op kind `without_trailing_op` looks for. Limited to the ops
/// whose edit mode needs to seed its controls from a render taken *before* that
/// op applied: rotate has no mode to re-enter, and redeye deliberately has no
/// variant here even though it has its own mode -- redeye is
/// dimension-preserving, so its box overlay lines up fine against the file's
/// current fully-rendered image and there is no earlier coordinate space to seed
/// from (see the comment where `ensure_mode_view` matches this in lib.rs).
/// `Tune` is also dimension-preserving but has a variant here anyway, unlike
/// redeye: its sliders preview against the pixels the tune would apply to, and a
/// slider drag calls `apply_tune` directly on that pre-op render (`preview_tune`
/// in lib.rs) rather than composing a second tune on top of whatever the log
/// already ends in -- previewing against the post-tune image would double up the
/// curve on every drag instead of replacing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Crop,
    Tilt,
    Tune,
    Retouch,
    Text,
}

/// Ops with the trailing op removed, if and only if that trailing op is of
/// `kind`. Returns `None` when the log is empty or its last op is a different
/// kind (including a different kind than `kind` that itself sits on top of an
/// earlier op of `kind` -- only a op in trailing position is ever "the pre-op
/// state" a mode can seed from, since ops apply in order).
///
/// This is the reduction `ensure_mode_view` renders and caches: re-entering
/// Crop/Straighten on a photo whose log ends in that op must show the image as
/// it was BEFORE that op, because the op's rect/angle is defined in that earlier
/// coordinate space, not the final one.
pub fn without_trailing_op(ops: &[EditOp], kind: OpKind) -> Option<Vec<EditOp>> {
    let trailing_matches = matches!(
        (ops.last(), kind),
        (Some(EditOp::Crop { .. }), OpKind::Crop)
            | (Some(EditOp::Tilt { .. }), OpKind::Tilt)
            | (Some(EditOp::Tune { .. }), OpKind::Tune)
            | (Some(EditOp::Retouch { .. }), OpKind::Retouch)
            | (Some(EditOp::Text { .. }), OpKind::Text)
    );
    if !trailing_matches {
        return None;
    }
    Some(ops[..ops.len() - 1].to_vec())
}

/// SHA-1 of the canonical JSON serialisation of the edit list, first 12 hex
/// chars. `serde_json::Value` is backed by a `BTreeMap` (no "preserve_order"
/// feature on this crate), so object keys always serialise in the same order
/// regardless of how the ops were built; that is what makes the digest stable
/// across independent serialisation runs.
pub fn edit_digest(ops: &[EditOp]) -> String {
    use sha1::{Digest, Sha1};
    let canonical = serde_json::to_vec(ops).expect("EditOp serialises infallibly");
    let mut hasher = Sha1::new();
    hasher.update(&canonical);
    let full = format!("{:x}", hasher.finalize());
    full[..12].to_string()
}

// ── Render pipeline ─────────────────────────────────────────────────────

/// Result of applying an edit log to the original image.
pub struct RenderOutput {
    pub image: DynamicImage,
    /// False if the log contains an op this build does not understand;
    /// `image` is then the original (oriented, not edited) picture.
    pub renderable: bool,
}

#[derive(Debug)]
pub enum RenderError {
    Decode,
    Resize(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::Decode => write!(f, "could not decode original image"),
            RenderError::Resize(s) => write!(f, "resize error: {s}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// Decode the original, apply `edits` in order, and downscale to
/// `target_long_edge` (`None` = full resolution, the export case).
///
/// Decode mirrors the existing thumbnail pipeline: turbojpeg DCT-scaled decode
/// for JPEG when a target size is given, falling back to the `image` crate; EXIF
/// orientation is baked in the same way `apply_orientation` already does for
/// thumbnails. An unrenderable log skips op application and returns the oriented
/// original.
///
/// `ext` is the original's file extension. For a Camera RAW it is the embedded
/// JPEG preview that is decoded and edited, not the sensor data (Picasa did the
/// same): `thumbnails::source_jpeg` swaps it in, while orientation is still read
/// from the RAW's own EXIF. A HEIC/HEIF is decoded in full and arrives upright
/// (`exif_meta_for` yields no orientation for it).
pub fn render_edited(
    original_bytes: &[u8],
    ext: &str,
    edits: &[EditOp],
    target_long_edge: Option<u32>,
) -> Result<RenderOutput, RenderError> {
    let img = thumbnails::decode_source(original_bytes, ext, target_long_edge.map(|e| e.saturating_mul(2)))
        .map_err(|e| {
            eprintln!("[render] {e}");
            RenderError::Decode
        })?;

    let orientation = scanner::exif_meta_for(original_bytes, ext).orientation;
    let img = thumbnails::apply_orientation(img, orientation);

    let renderable = is_renderable(edits);
    let img = if renderable { apply_ops(img, edits) } else { img };

    let img = match target_long_edge {
        Some(edge) => thumbnails::resize_rgb(&img, edge).map_err(|e| match e {
            ThumbnailError::Resize(s) => RenderError::Resize(s),
            ThumbnailError::Encode(e) => RenderError::Resize(e.to_string()),
        })?,
        None => img,
    };

    Ok(RenderOutput { image: img, renderable })
}

/// Apply every known op in order, each in the pixel space produced by the ops
/// before it. Unknown ops never reach here; callers check `is_renderable` first.
fn apply_ops(mut img: DynamicImage, ops: &[EditOp]) -> DynamicImage {
    for op in ops {
        img = match op {
            EditOp::Rotate { turns } => apply_rotate(img, *turns),
            EditOp::Crop { l, t, r, b } => apply_crop(img, *l, *t, *r, *b),
            EditOp::Tilt { angle } => apply_tilt(img, *angle),
            EditOp::Redeye { rects } => apply_redeye(img, rects),
            EditOp::AutoLight => apply_autolight(img),
            EditOp::AutoColor => apply_autocolor(img),
            EditOp::Enhance => apply_autocolor(apply_autolight(img)),
            EditOp::Tune { fill, highlights, shadows, temperature } => {
                apply_tune(img, *fill, *highlights, *shadows, *temperature)
            }
            EditOp::Effect { name, amount, color, center, radius } => {
                apply_effect(img, name, *amount, *color, *center, *radius)
            }
            EditOp::Retouch { strokes } => apply_retouch(img, strokes),
            EditOp::Text { items } => apply_text(img, items),
            EditOp::Trim { .. } | EditOp::Unknown(_) => img,
        };
    }
    img
}

/// Lossless quarter-turn reorientation, no resample. `turns` is clockwise
/// quarter turns (1, 2, 3); any other value (including 0) is a no-op.
fn apply_rotate(img: DynamicImage, turns: u8) -> DynamicImage {
    match turns % 4 {
        1 => img.rotate90(),
        2 => img.rotate180(),
        3 => img.rotate270(),
        _ => img,
    }
}

/// Pixel crop of the normalised rect `(l, t, r, b)` against the current image
/// space. Rect bounds are rounded to the nearest pixel; a degenerate rect (after
/// rounding, zero width or height) clamps to a 1-pixel-wide/tall strip rather
/// than panicking.
fn apply_crop(img: DynamicImage, l: f32, t: f32, r: f32, b: f32) -> DynamicImage {
    let w = img.width();
    let h = img.height();

    let x0 = ((l * w as f32).round() as i64).clamp(0, w as i64 - 1) as u32;
    let y0 = ((t * h as f32).round() as i64).clamp(0, h as i64 - 1) as u32;
    let x1 = ((r * w as f32).round() as i64).clamp(x0 as i64 + 1, w as i64) as u32;
    let y1 = ((b * h as f32).round() as i64).clamp(y0 as i64 + 1, h as i64) as u32;

    img.crop_imm(x0, y0, x1 - x0, y1 - y0)
}

/// Output size of straightening a `w`x`h` image by `angle_deg`: the largest
/// rectangle with the *same aspect ratio as the input* that fits entirely
/// inside the rotated input, centered. This is what "Picasa's straighten
/// behaviour" means in practice -- the photo keeps its original shape, just
/// zoomed in enough that rotating it leaves no empty corners -- as opposed
/// to a general max-area inscribed rectangle, which would change the aspect
/// ratio as the angle grows.
///
/// Scaling the output rect by a single factor `s` off the input dimensions
/// (`s*w`, `s*h`) keeps the aspect ratio fixed by construction; `s` is then the
/// tightest of two per-axis constraints, each derived from requiring the scaled
/// rect's corner, rotated back by `-angle_deg`, to still land inside the
/// original `w`x`h` rectangle. The UI's live preview computes the reciprocal of
/// this same `s` for its scale transform, so the two never drift.
fn tilt_output_size(w: u32, h: u32, angle_deg: f32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }
    let angle_rad = (angle_deg.abs() as f64).to_radians();
    let sin_a = angle_rad.sin();
    let cos_a = angle_rad.cos();

    if sin_a < 1e-9 {
        return (w, h);
    }

    let (wf, hf) = (w as f64, h as f64);
    let s = (wf / (wf * cos_a + hf * sin_a)).min(hf / (wf * sin_a + hf * cos_a));

    // Floor (not round) so the crop never reaches past the source bounds the
    // bilinear sampler below relies on.
    let wr = ((s * wf).floor() as u32).clamp(1, w);
    let hr = ((s * hf).floor() as u32).clamp(1, h);
    (wr, hr)
}

/// Straighten by `angle_deg` (clamped to -15..15 by the caller/`push_tilt`; this
/// function itself just clamps defensively) and auto-zoom so no empty canvas
/// shows (Picasa's straighten behaviour).
///
/// Renders directly into the cropped output size from `tilt_output_size`
/// rather than materialising a full rotated canvas and cropping it
/// afterwards: every output pixel's inverse-mapped source coordinate is
/// guaranteed by that geometry to land inside the source image (module
/// float rounding, guarded by a clamp), so there is nothing to fill in.
///
/// Positive `angle_deg` rotates the image content clockwise (in image
/// coordinates, y down); this is a convention fixed by this function and
/// `EditOp::Tilt`'s doc comment, not something the UI has to match by feel --
/// only self-consistency between apply and any future importer matters.
fn apply_tilt(img: DynamicImage, angle_deg: f32) -> DynamicImage {
    let angle_deg = angle_deg.clamp(-15.0, 15.0);
    let src = img.to_rgb8();
    let (w, h) = src.dimensions();
    if angle_deg == 0.0 || w == 0 || h == 0 {
        return DynamicImage::ImageRgb8(src);
    }

    let (out_w, out_h) = tilt_output_size(w, h, angle_deg);
    let theta = (angle_deg as f64).to_radians();
    let (sin_t, cos_t) = (theta.sin(), theta.cos());

    // Pixel-index-centered coordinates (center of pixel i is at continuous
    // position i, not i+0.5): at angle 0 this makes src_x/src_y land exactly
    // on integer source indices with no interpolation blur, which is what
    // the zero-angle identity test relies on.
    let out_cx = (out_w as f64 - 1.0) / 2.0;
    let out_cy = (out_h as f64 - 1.0) / 2.0;
    let src_cx = (w as f64 - 1.0) / 2.0;
    let src_cy = (h as f64 - 1.0) / 2.0;

    let mut out = image::RgbImage::new(out_w, out_h);
    for j in 0..out_h {
        let dy = j as f64 - out_cy;
        for i in 0..out_w {
            let dx = i as f64 - out_cx;
            // Inverse of "content rotates by theta": map the upright output
            // pixel back to where it came from in the source.
            let src_x = dx * cos_t + dy * sin_t + src_cx;
            let src_y = -dx * sin_t + dy * cos_t + src_cy;
            out.put_pixel(i, j, bilinear_sample(&src, src_x, src_y));
        }
    }

    DynamicImage::ImageRgb8(out)
}

/// Bilinear-sample `img` at continuous coordinate `(x, y)`, clamping to the
/// image bounds so an off-by-a-hair source coordinate (float rounding at the
/// crop edge) reads the nearest edge pixel instead of panicking.
fn bilinear_sample(img: &image::RgbImage, x: f64, y: f64) -> image::Rgb<u8> {
    let (w, h) = img.dimensions();
    let x = x.clamp(0.0, (w - 1) as f64);
    let y = y.clamp(0.0, (h - 1) as f64);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f64;
    let fy = y - y0 as f64;

    let p00 = img.get_pixel(x0, y0).0;
    let p10 = img.get_pixel(x1, y0).0;
    let p01 = img.get_pixel(x0, y1).0;
    let p11 = img.get_pixel(x1, y1).0;

    let mut out = [0u8; 3];
    for c in 0..3 {
        let top = p00[c] as f64 * (1.0 - fx) + p10[c] as f64 * fx;
        let bot = p01[c] as f64 * (1.0 - fx) + p11[c] as f64 * fx;
        out[c] = (top * (1.0 - fy) + bot * fy).round() as u8;
    }
    image::Rgb(out)
}

/// True if `(r, g, b)` reads as a red-eye pixel: red channel above a floor (so
/// near-black noise never qualifies) and well past the other two channels
/// combined-max (tuned constants). A pure-red pixel (`r=255,g=0,b=0`) always
/// qualifies since `1.8 * 0 == 0`.
fn is_redeye_pixel(r: u8, g: u8, b: u8) -> bool {
    r > 50 && r as f32 > 1.8 * g.max(b) as f32
}

/// Manual red-eye correction: for every rect, replace the red channel of each
/// pixel that reads as red-eye with `min(g, b)`, then darken the whole corrected
/// pixel by ~10%. Pixels that fail the redness test, and every pixel outside
/// every rect, are left byte-identical.
fn apply_redeye(img: DynamicImage, rects: &[RedeyeRect]) -> DynamicImage {
    let mut rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    for rect in rects {
        let x0 = ((rect.l * w as f32).round() as i64).clamp(0, w as i64 - 1) as u32;
        let y0 = ((rect.t * h as f32).round() as i64).clamp(0, h as i64 - 1) as u32;
        let x1 = ((rect.r * w as f32).round() as i64).clamp(x0 as i64 + 1, w as i64) as u32;
        let y1 = ((rect.b * h as f32).round() as i64).clamp(y0 as i64 + 1, h as i64) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = rgb.get_pixel_mut(x, y);
                let (r, g, b) = (p[0], p[1], p[2]);
                if !is_redeye_pixel(r, g, b) {
                    continue;
                }
                let corrected_r = g.min(b);
                p[0] = (corrected_r as f32 * 0.9).round().clamp(0.0, 255.0) as u8;
                p[1] = (g as f32 * 0.9).round().clamp(0.0, 255.0) as u8;
                p[2] = (b as f32 * 0.9).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    DynamicImage::ImageRgb8(rgb)
}

/// Rec.601 luma of one pixel, rounded to `u8` (autolight histogram).
fn rec601_luma(r: u8, g: u8, b: u8) -> u8 {
    (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32).round().clamp(0.0, 255.0) as u8
}

/// The 0.5th and 99.5th percentile luma levels over `img`, read off a 256-bucket
/// histogram by walking cumulative counts. An all-empty image (0 pixels) returns
/// the full range so callers treat it as identity.
fn luma_percentile_bounds(img: &image::RgbImage) -> (u8, u8) {
    let mut hist = [0u32; 256];
    for p in img.pixels() {
        hist[rec601_luma(p[0], p[1], p[2]) as usize] += 1;
    }
    let total: u32 = hist.iter().sum();
    if total == 0 {
        return (0, 255);
    }

    let lo_count = ((total as f64) * 0.005).round() as u32;
    let hi_count = ((total as f64) * 0.995).round() as u32;

    let mut cum = 0u32;
    let mut lo = 255u8;
    for (level, &count) in hist.iter().enumerate() {
        cum += count;
        if cum > lo_count {
            lo = level as u8;
            break;
        }
    }

    let mut cum = 0u32;
    let mut hi = 255u8;
    for (level, &count) in hist.iter().enumerate() {
        cum += count;
        if cum >= hi_count {
            hi = level as u8;
            break;
        }
    }

    (lo, hi)
}

/// Picasa "Auto Contrast": stretch the 0.5th-99.5th percentile luma range to the
/// full 0..255 range, linearly, applied identically to each channel. Identity
/// when the range collapses (`hi <= lo`, e.g. a flat-color image) rather than
/// dividing by zero.
fn apply_autolight(img: DynamicImage) -> DynamicImage {
    let mut rgb = img.to_rgb8();
    let (lo, hi) = luma_percentile_bounds(&rgb);
    if hi <= lo {
        return DynamicImage::ImageRgb8(rgb);
    }
    let lo_f = lo as f32;
    let scale = 255.0 / (hi as f32 - lo_f);
    for p in rgb.pixels_mut() {
        for c in p.0.iter_mut() {
            *c = ((*c as f32 - lo_f) * scale).round().clamp(0.0, 255.0) as u8;
        }
    }
    DynamicImage::ImageRgb8(rgb)
}

/// Picasa "Auto Color": gray-world white balance. Scales R and B toward the
/// green mean (green is left unchanged, matching how most sensors weight it),
/// each scale factor clamped to [0.5, 2.0] so a scene with very little of a
/// channel doesn't blow out. Identity on a zero-size image.
fn apply_autocolor(img: DynamicImage) -> DynamicImage {
    let mut rgb = img.to_rgb8();
    let n = rgb.width() as u64 * rgb.height() as u64;
    if n == 0 {
        return DynamicImage::ImageRgb8(rgb);
    }

    let (mut sum_r, mut sum_g, mut sum_b) = (0u64, 0u64, 0u64);
    for p in rgb.pixels() {
        sum_r += p[0] as u64;
        sum_g += p[1] as u64;
        sum_b += p[2] as u64;
    }
    let mean_r = sum_r as f32 / n as f32;
    let mean_g = sum_g as f32 / n as f32;
    let mean_b = sum_b as f32 / n as f32;

    let scale_r = if mean_r > 0.0 { (mean_g / mean_r).clamp(0.5, 2.0) } else { 1.0 };
    let scale_b = if mean_b > 0.0 { (mean_g / mean_b).clamp(0.5, 2.0) } else { 1.0 };

    for p in rgb.pixels_mut() {
        p[0] = (p[0] as f32 * scale_r).round().clamp(0.0, 255.0) as u8;
        p[2] = (p[2] as f32 * scale_b).round().clamp(0.0, 255.0) as u8;
    }
    DynamicImage::ImageRgb8(rgb)
}

/// Manual tone controls: fill light, highlights, shadows, and colour
/// temperature. These are qicasa's own curves, chosen to match the *qualitative*
/// behaviour the Picasa manuals describe -- fill lifts foreground shadows and
/// leaves highlights alone, highlights brightens bright spots, shadows deepens
/// darks and raises contrast, temperature pushes warmer to the right / cooler to
/// the left -- not Picasa's own exact math, which the corpus does not give us
/// (the shape is based on `finetune2` evidence).
///
/// `fill`/`highlights`/`shadows` are the same curve applied independently to
/// each of R, G, B (not to a derived luminance), so one 256-entry LUT serves
/// all three channels; `powf` only runs 256 times per call, not once per
/// pixel. Temperature is a per-channel scale applied after the LUT lookup,
/// since it depends on which channel (R vs B) a given lookup is for.
pub fn apply_tune(
    img: DynamicImage,
    fill: f32,
    highlights: f32,
    shadows: f32,
    temperature: f32,
) -> DynamicImage {
    let mut lut = [0u8; 256];
    for (i, entry) in lut.iter_mut().enumerate() {
        let v = i as f32 / 255.0;
        // Fill light: identity at fill=0; lifts darks, fixes white at white.
        let v = 1.0 - (1.0 - v).powf(1.0 + fill);
        // Highlights: peaks in the bright range, identity at black and white.
        let v = v + 1.5 * highlights * v * v * (1.0 - v);
        // Shadows: mirror of highlights, deepens the dark range.
        let v = v - 1.5 * shadows * v * (1.0 - v) * (1.0 - v);
        *entry = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    }

    let mut rgb = img.to_rgb8();
    let r_scale = 1.0 + 0.3 * temperature;
    let b_scale = 1.0 - 0.3 * temperature;
    for p in rgb.pixels_mut() {
        let r = lut[p[0] as usize] as f32 * r_scale;
        let g = lut[p[1] as usize] as f32;
        let b = lut[p[2] as usize] as f32 * b_scale;
        p[0] = r.round().clamp(0.0, 255.0) as u8;
        p[1] = g.round().clamp(0.0, 255.0) as u8;
        p[2] = b.round().clamp(0.0, 255.0) as u8;
    }
    DynamicImage::ImageRgb8(rgb)
}

// ── Retouch ──────────────────────────────────────────────────────

/// Clone strokes in order, each reading from the image as the previous
/// strokes left it (a later stroke may sample a healed area, as in Picasa).
/// The copied disc is feathered over its outer 40% so no edge shows.
pub fn apply_retouch(img: DynamicImage, strokes: &[RetouchStroke]) -> DynamicImage {
    let mut rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return DynamicImage::ImageRgb8(rgb);
    }
    let long_edge = w.max(h) as f32;
    for s in strokes {
        let r = (s.r * long_edge).max(1.0);
        let (tx, ty) = (s.x * w as f32, s.y * h as f32);
        let (dx, dy) = (s.sx * w as f32 - tx, s.sy * h as f32 - ty);
        let src = rgb.clone();
        let x0 = (tx - r).floor().max(0.0) as u32;
        let y0 = (ty - r).floor().max(0.0) as u32;
        let x1 = (tx + r).ceil().min(w as f32 - 1.0) as u32;
        let y1 = (ty + r).ceil().min(h as f32 - 1.0) as u32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let d = ((x as f32 - tx).powi(2) + (y as f32 - ty).powi(2)).sqrt();
                if d > r {
                    continue;
                }
                let wgt = 1.0 - smoothstep(r * 0.6, r, d);
                let sxp = (x as f32 + dx).round().clamp(0.0, w as f32 - 1.0) as u32;
                let syp = (y as f32 + dy).round().clamp(0.0, h as f32 - 1.0) as u32;
                let from = src.get_pixel(sxp, syp).0;
                let p = rgb.get_pixel_mut(x, y);
                for c in 0..3 {
                    p[c] = mix(p[c] as f32, from[c] as f32, wgt);
                }
            }
        }
    }
    DynamicImage::ImageRgb8(rgb)
}

// ── Text ─────────────────────────────────────────────────────────

static FONT_REGULAR: &[u8] = include_bytes!("../fonts/LiberationSans-Regular.ttf");
static FONT_BOLD: &[u8] = include_bytes!("../fonts/LiberationSans-Bold.ttf");

pub(crate) fn font(bold: bool) -> Option<ab_glyph::FontRef<'static>> {
    ab_glyph::FontRef::try_from_slice(if bold { FONT_BOLD } else { FONT_REGULAR }).ok()
}

/// Draws every item: lines split on '\n', block centred on the anchor,
/// optional outline drawn first in eight offsets. Text that runs off the
/// image is clipped by `draw_text_mut`.
pub fn apply_text(img: DynamicImage, items: &[TextItem]) -> DynamicImage {
    use imageproc::drawing::{draw_text_mut, text_size};
    let mut rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return DynamicImage::ImageRgb8(rgb);
    }
    for item in items {
        let Some(font) = font(item.bold) else { continue };
        let px = (item.size * h as f32).max(4.0);
        let scale = ab_glyph::PxScale::from(px);
        let lines: Vec<&str> = item.text.lines().collect();
        let line_h = px * 1.2;
        let total_h = line_h * lines.len() as f32;
        let cx = item.x * w as f32;
        let mut y = item.y * h as f32 - total_h / 2.0;
        let outline_px = (px / 24.0).round().max(1.0) as i32;
        for line in lines {
            let (tw, _) = text_size(scale, &font, line);
            let x = (cx - tw as f32 / 2.0).round() as i32;
            let yi = y.round() as i32;
            if let Some(o) = item.outline {
                let oc = image::Rgb(o);
                for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)] {
                    draw_text_mut(&mut rgb, oc, x + ox * outline_px, yi + oy * outline_px, scale, &font, line);
                }
            }
            draw_text_mut(&mut rgb, image::Rgb(item.color), x, yi, scale, &font, line);
            y += line_h;
        }
    }
    DynamicImage::ImageRgb8(rgb)
}

// ── Named effects ────────────────────────────────────────────────

/// Separable box blur, `radius` px each side, two passes (horizontal then
/// vertical) with running sums: O(pixels) whatever the radius. Edges clamp.
fn box_blur(src: &RgbImage, radius: u32) -> RgbImage {
    let (w, h) = src.dimensions();
    if radius == 0 || w == 0 || h == 0 {
        return src.clone();
    }
    let r = radius as i64;
    let mut tmp = RgbImage::new(w, h);
    for y in 0..h {
        let mut sum = [0i64; 3];
        let at = |x: i64| src.get_pixel(x.clamp(0, w as i64 - 1) as u32, y).0;
        for x in -r..=r {
            let p = at(x);
            for c in 0..3 { sum[c] += p[c] as i64; }
        }
        let n = 2 * r + 1;
        for x in 0..w as i64 {
            let px = tmp.get_pixel_mut(x as u32, y);
            for c in 0..3 { px[c] = (sum[c] / n) as u8; }
            let out = at(x - r);
            let inn = at(x + r + 1);
            for c in 0..3 { sum[c] += inn[c] as i64 - out[c] as i64; }
        }
    }
    let mut dst = RgbImage::new(w, h);
    for x in 0..w {
        let mut sum = [0i64; 3];
        let at = |y: i64| tmp.get_pixel(x, y.clamp(0, h as i64 - 1) as u32).0;
        for y in -r..=r {
            let p = at(y);
            for c in 0..3 { sum[c] += p[c] as i64; }
        }
        let n = 2 * r + 1;
        for y in 0..h as i64 {
            let px = dst.get_pixel_mut(x, y as u32);
            for c in 0..3 { px[c] = (sum[c] / n) as u8; }
            let out = at(y - r);
            let inn = at(y + r + 1);
            for c in 0..3 { sum[c] += inn[c] as i64 - out[c] as i64; }
        }
    }
    dst
}

fn luma_u8(p: &image::Rgb<u8>) -> f32 {
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

fn mix(a: f32, b: f32, t: f32) -> u8 {
    (a + (b - a) * t).round().clamp(0.0, 255.0) as u8
}

/// 0 inside `inner`, 1 beyond `outer`, smooth between.
fn smoothstep(inner: f32, outer: f32, d: f32) -> f32 {
    if outer <= inner {
        return if d >= outer { 1.0 } else { 0.0 };
    }
    let t = ((d - inner) / (outer - inner)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Deterministic per-pixel noise in -1..1 (film grain must render the same
/// bytes every time, or the digest-addressed cache would be a lie).
fn hash_noise(x: u32, y: u32) -> f32 {
    let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    (h as f32 / u32::MAX as f32) * 2.0 - 1.0
}

/// Pad `src` with a solid frame: margins are [left, top, right, bottom].
/// All-zero margins return the image unchanged.
fn frame_canvas(src: &RgbImage, m: [u32; 4], fill: [u8; 3]) -> RgbImage {
    if m == [0; 4] {
        return src.clone();
    }
    let (w, h) = src.dimensions();
    let mut canvas = RgbImage::from_pixel(w + m[0] + m[2], h + m[1] + m[3], image::Rgb(fill));
    image::imageops::replace(&mut canvas, src, m[0] as i64, m[1] as i64);
    canvas
}

/// Picasa's Effects, all three tabs. Dimension-preserving except the four
/// framing effects (border, drop_shadow, museum_matte, polaroid). Original doc
/// follows: first tab. Every branch returns an image of the same size. `amount`
/// is 0..1 (saturation: 0.5 = unchanged).
pub(crate) fn apply_effect(
    img: DynamicImage,
    name: &str,
    amount: f32,
    color: Option<[u8; 3]>,
    center: Option<[f32; 2]>,
    radius: Option<f32>,
) -> DynamicImage {
    let mut rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return DynamicImage::ImageRgb8(rgb);
    }
    let a = amount.clamp(0.0, 1.0);
    let long_edge = w.max(h) as f32;
    let center = center.unwrap_or([0.5, 0.5]);
    let cx = center[0] * w as f32;
    let cy = center[1] * h as f32;
    // Radial weight helper: 0 at the centre out to `radius`, 1 past a soft
    // edge half as wide again. Used by the three "focal" effects.
    let radial = |x: u32, y: u32, rad: f32| -> f32 {
        let r_px = rad.max(0.01) * long_edge;
        let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
        smoothstep(r_px, r_px * 1.5, d)
    };
    match name {
        "sepia" => {
            for p in rgb.pixels_mut() {
                let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
                let sr = 0.393 * r + 0.769 * g + 0.189 * b;
                let sg = 0.349 * r + 0.686 * g + 0.168 * b;
                let sb = 0.272 * r + 0.534 * g + 0.131 * b;
                p[0] = mix(r, sr, a);
                p[1] = mix(g, sg, a);
                p[2] = mix(b, sb, a);
            }
        }
        "bw" => {
            for p in rgb.pixels_mut() {
                let l = luma_u8(p);
                for c in 0..3 { p[c] = mix(p[c] as f32, l, a); }
            }
        }
        "warmify" => {
            let rs = 1.0 + 0.25 * a;
            let bs = 1.0 - 0.25 * a;
            for p in rgb.pixels_mut() {
                p[0] = (p[0] as f32 * rs).round().clamp(0.0, 255.0) as u8;
                p[2] = (p[2] as f32 * bs).round().clamp(0.0, 255.0) as u8;
            }
        }
        "saturation" => {
            // 0 = fully desaturated, 0.5 = as shot, 1 = doubled.
            let factor = a * 2.0;
            for p in rgb.pixels_mut() {
                let l = luma_u8(p);
                for c in 0..3 { p[c] = mix(l, p[c] as f32, factor); }
            }
        }
        "sharpen" => {
            let blur = box_blur(&rgb, 1);
            let k = 1.5 * a;
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let b = blur.get_pixel(x, y);
                for c in 0..3 {
                    let v = p[c] as f32 + k * (p[c] as f32 - b[c] as f32);
                    p[c] = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        "film_grain" => {
            let strength = 48.0 * a;
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let n = hash_noise(x, y) * strength;
                for c in 0..3 { p[c] = (p[c] as f32 + n).round().clamp(0.0, 255.0) as u8; }
            }
        }
        "tint" => {
            let col = color.unwrap_or([255, 200, 120]);
            for p in rgb.pixels_mut() {
                let l = luma_u8(p) / 255.0;
                for c in 0..3 { p[c] = mix(p[c] as f32, l * col[c] as f32, a); }
            }
        }
        "soft_focus" => {
            let blur = box_blur(&rgb, ((0.015 * long_edge) as u32).max(1));
            let rad = radius.unwrap_or(0.25);
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let wgt = radial(x, y, rad) * a;
                if wgt > 0.0 {
                    let b = blur.get_pixel(x, y);
                    for c in 0..3 { p[c] = mix(p[c] as f32, b[c] as f32, wgt); }
                }
            }
        }
        "glow" => {
            let blur = box_blur(&rgb, ((0.02 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let b = blur.get_pixel(x, y);
                for c in 0..3 {
                    // Screen blend of the blurred copy, scaled by amount.
                    let bl = b[c] as f32 * a;
                    let v = 255.0 - (255.0 - p[c] as f32) * (255.0 - bl) / 255.0;
                    p[c] = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        "filtered_bw" => {
            let col = color.unwrap_or([255, 0, 0]);
            let sum = (col[0] as f32 + col[1] as f32 + col[2] as f32).max(1.0);
            let wts = [col[0] as f32 / sum, col[1] as f32 / sum, col[2] as f32 / sum];
            for p in rgb.pixels_mut() {
                let l = wts[0] * p[0] as f32 + wts[1] * p[1] as f32 + wts[2] * p[2] as f32;
                for c in 0..3 { p[c] = mix(p[c] as f32, l, a); }
            }
        }
        "focal_bw" => {
            let rad = radius.unwrap_or(0.25);
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let wgt = radial(x, y, rad) * a;
                if wgt > 0.0 {
                    let l = luma_u8(p);
                    for c in 0..3 { p[c] = mix(p[c] as f32, l, wgt); }
                }
            }
        }
        "graduated_tint" => {
            // Tint from the top down to `center.y`, fading over `radius`
            // (a fraction of the height) below it -- Picasa's sky tint.
            let col = color.unwrap_or([60, 110, 200]);
            let edge = center[1] * h as f32;
            let feather = (radius.unwrap_or(0.2) * h as f32).max(1.0);
            for (_, y, p) in rgb.enumerate_pixels_mut() {
                let wgt = (1.0 - smoothstep(edge - feather, edge + feather, y as f32)) * a;
                if wgt > 0.0 {
                    let l = luma_u8(p) / 255.0;
                    for c in 0..3 { p[c] = mix(p[c] as f32, l * col[c] as f32, wgt); }
                }
            }
        }
        // ── Effects, second tab ──────────────────────────────────────────
        "infrared" => {
            // Green-heavy luma, lifted, with a soft screen-blended bloom.
            let blur = box_blur(&rgb, ((0.01 * long_edge) as u32).max(1));
            let ir = |p: &image::Rgb<u8>| 0.1 * p[0] as f32 + 0.8 * p[1] as f32 + 0.1 * p[2] as f32;
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let lifted = (ir(p) * 0.85 + 38.0).min(255.0);
                let bl = (ir(blur.get_pixel(x, y)) * 0.85 + 38.0).min(255.0) * 0.5;
                let t = 255.0 - (255.0 - lifted) * (255.0 - bl) / 255.0;
                for c in 0..3 { p[c] = mix(p[c] as f32, t, a); }
            }
        }
        "lomo" => {
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let l = luma_u8(p);
                let dark = 1.0 - 0.75 * a * radial(x, y, 0.25);
                for c in 0..3 {
                    let s = mix(l, p[c] as f32, 1.0 + 0.6 * a) as f32;
                    let k = (s - 128.0) * (1.0 + 0.3 * a) + 128.0;
                    p[c] = (k * dark).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        "holga" => {
            // Vignette plus softness that grows towards the corners.
            let blur = box_blur(&rgb, ((0.012 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let v = radial(x, y, 0.28);
                let b = blur.get_pixel(x, y);
                let dark = 1.0 - 0.6 * a * v;
                for c in 0..3 {
                    let s = mix(p[c] as f32, b[c] as f32, v * a) as f32;
                    p[c] = (s * dark).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        "hdr" => {
            let blur = box_blur(&rgb, ((0.02 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let b = blur.get_pixel(x, y);
                let l = luma_u8(p);
                for c in 0..3 {
                    let local = p[c] as f32 + 1.5 * a * (p[c] as f32 - b[c] as f32);
                    p[c] = mix(l, local, 1.0 + 0.3 * a);
                }
            }
        }
        "cinemascope" => {
            // Black bars to a 2.35:1 window; image size is unchanged. The
            // bars are solid whenever the effect is on (amount > 0).
            let win = w as f32 / 2.35;
            if win < h as f32 {
                let bar = (h as f32 - win) / 2.0;
                for (_, y, p) in rgb.enumerate_pixels_mut() {
                    let yc = y as f32 + 0.5;
                    if yc < bar || yc > h as f32 - bar {
                        *p = image::Rgb([0, 0, 0]);
                    }
                }
            }
        }
        "orton" => {
            let blur = box_blur(&rgb, ((0.02 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let b = blur.get_pixel(x, y);
                for c in 0..3 {
                    let s = 255.0 - (255.0 - p[c] as f32) * (255.0 - b[c] as f32) / 255.0;
                    let k = (s - 128.0) * 1.2 + 128.0;
                    p[c] = mix(p[c] as f32, k, a);
                }
            }
        }
        "sixties" => {
            for p in rgb.pixels_mut() {
                let l = luma_u8(p);
                let t = [
                    (mix(l, p[0] as f32, 0.8) as f32 * 0.85 + 30.0) * 1.05,
                    mix(l, p[1] as f32, 0.8) as f32 * 0.85 + 30.0,
                    (mix(l, p[2] as f32, 0.8) as f32 * 0.85 + 30.0) * 0.8,
                ];
                for c in 0..3 { p[c] = mix(p[c] as f32, t[c], a); }
            }
        }
        "invert" => {
            for p in rgb.pixels_mut() {
                for c in 0..3 { p[c] = mix(p[c] as f32, 255.0 - p[c] as f32, a); }
            }
        }
        "heat_map" => {
            const RAMP: [[f32; 3]; 5] = [
                [0.0, 0.0, 255.0],
                [0.0, 255.0, 255.0],
                [0.0, 255.0, 0.0],
                [255.0, 255.0, 0.0],
                [255.0, 0.0, 0.0],
            ];
            for p in rgb.pixels_mut() {
                let t = (luma_u8(p) / 255.0).clamp(0.0, 1.0) * 4.0;
                let i = (t as usize).min(3);
                let f = t - i as f32;
                for c in 0..3 {
                    let v = RAMP[i][c] + (RAMP[i + 1][c] - RAMP[i][c]) * f;
                    p[c] = mix(p[c] as f32, v, a);
                }
            }
        }
        "cross_process" => {
            for p in rgb.pixels_mut() {
                let (r, g, b) = (p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0);
                let s = |x: f32| x * x * (3.0 - 2.0 * x);
                let t = [
                    r.powf(0.75) * 255.0,
                    (g + 0.5 * (s(g) - g)) * 255.0,
                    (0.12 + 0.76 * b.powf(1.1)) * 255.0,
                ];
                for c in 0..3 { p[c] = mix(p[c] as f32, t[c], a); }
            }
        }
        "posterize" => {
            let levels = (2.0 + (1.0 - a) * 6.0).round().max(2.0);
            let step = levels - 1.0;
            for p in rgb.pixels_mut() {
                for c in 0..3 { p[c] = ((p[c] as f32 / 255.0 * step).round() / step * 255.0).round() as u8; }
            }
        }
        "duotone" => {
            let col = color.unwrap_or([255, 200, 120]);
            for p in rgb.pixels_mut() {
                let l = luma_u8(p) / 255.0;
                for c in 0..3 { p[c] = mix(p[c] as f32, l * col[c] as f32, a); }
            }
        }
        // ── Effects, third tab ───────────────────────────────────────────
        "boost" => {
            for p in rgb.pixels_mut() {
                let l = luma_u8(p);
                for c in 0..3 {
                    let s = mix(l, p[c] as f32, 1.0 + 0.5 * a) as f32;
                    p[c] = ((s - 128.0) * (1.0 + 0.25 * a) + 128.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        "soften" => {
            let blur = box_blur(&rgb, ((0.01 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let b = blur.get_pixel(x, y);
                for c in 0..3 { p[c] = mix(p[c] as f32, b[c] as f32, a); }
            }
        }
        "vignette" => {
            let rad = radius.unwrap_or(0.3);
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let dark = 1.0 - a * radial(x, y, rad);
                for c in 0..3 { p[c] = (p[c] as f32 * dark).round().clamp(0.0, 255.0) as u8; }
            }
        }
        "pixelate" => {
            // Amount grows the block from 1px up to `radius` (default 4%)
            // of the long edge.
            let block = (1.0 + a * radius.unwrap_or(0.04) * long_edge).round().max(1.0) as u32;
            if block > 1 {
                let src = rgb.clone();
                for by in (0..h).step_by(block as usize) {
                    for bx in (0..w).step_by(block as usize) {
                        let (x1, y1) = ((bx + block).min(w), (by + block).min(h));
                        let mut sum = [0u64; 3];
                        for y in by..y1 {
                            for x in bx..x1 {
                                let p = src.get_pixel(x, y);
                                for c in 0..3 { sum[c] += p[c] as u64; }
                            }
                        }
                        let n = ((x1 - bx) * (y1 - by)) as u64;
                        let avg = image::Rgb([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]);
                        for y in by..y1 {
                            for x in bx..x1 { rgb.put_pixel(x, y, avg); }
                        }
                    }
                }
            }
        }
        "focal_zoom" => {
            // Approximation: sharp inside the radius, blur rising radially.
            let blur = box_blur(&rgb, ((0.03 * long_edge) as u32).max(1));
            let rad = radius.unwrap_or(0.25);
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let wgt = radial(x, y, rad) * a;
                if wgt > 0.0 {
                    let b = blur.get_pixel(x, y);
                    for c in 0..3 { p[c] = mix(p[c] as f32, b[c] as f32, wgt); }
                }
            }
        }
        "pencil_sketch" => {
            // Colour-dodge of the grey image by its own blur (the classic
            // invert-blur-dodge sketch).
            let blur = box_blur(&rgb, ((0.01 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let g = luma_u8(p);
                let bl = luma_u8(blur.get_pixel(x, y)).max(1.0);
                let s = (g * 255.0 / bl).min(255.0);
                for c in 0..3 { p[c] = mix(p[c] as f32, s, a); }
            }
        }
        "neon" => {
            let blur = box_blur(&rgb, ((0.004 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let b = blur.get_pixel(x, y);
                let e = ((0..3).map(|c| (p[c] as f32 - b[c] as f32).abs()).sum::<f32>() * 3.0 / 255.0).min(1.0);
                let mx = p[0].max(p[1]).max(p[2]).max(1) as f32;
                for c in 0..3 {
                    let hue = if p[0].max(p[1]).max(p[2]) == 0 { 1.0 } else { p[c] as f32 / mx };
                    p[c] = mix(p[c] as f32, e * hue * 255.0, a);
                }
            }
        }
        "comic_book" => {
            let blur = box_blur(&rgb, ((0.004 * long_edge) as u32).max(1));
            for (x, y, p) in rgb.enumerate_pixels_mut() {
                let edge = (luma_u8(p) - luma_u8(blur.get_pixel(x, y))).abs() > 6.0;
                let t = if edge {
                    [0.0; 3]
                } else {
                    let q = |v: u8| (v as f32 / 255.0 * 3.0).round() / 3.0 * 255.0;
                    [q(p[0]), q(p[1]), q(p[2])]
                };
                for c in 0..3 { p[c] = mix(p[c] as f32, t[c], a); }
            }
        }
        // The next four change the image dimensions (they add a frame), so
        // they belong at the end of an edit log; `push_effect` appends.
        //
        // Border: solid frame of `amount` * 5% of the long edge. Grows canvas.
        "border" => {
            let m = (a * 0.05 * long_edge).round() as u32;
            rgb = frame_canvas(&rgb, [m, m, m, m], color.unwrap_or([255, 255, 255]));
        }
        // Drop shadow: white canvas, soft offset shadow behind the photo
        // (margin = `amount` * 8% of the long edge). Grows canvas.
        "drop_shadow" => {
            let m = (a * 0.08 * long_edge).round() as u32;
            if m > 0 {
                let (cw, ch) = (w + 2 * m, h + 2 * m);
                let off = m / 2;
                let mut canvas = RgbImage::from_pixel(cw, ch, image::Rgb([255, 255, 255]));
                let shadow = RgbImage::from_pixel(w, h, image::Rgb([70, 70, 70]));
                image::imageops::replace(&mut canvas, &shadow, (off + off) as i64, (off + off) as i64);
                let blur_r = (m / 3).max(1);
                canvas = box_blur(&box_blur(&canvas, blur_r), blur_r);
                image::imageops::replace(&mut canvas, &rgb, off as i64, off as i64);
                rgb = canvas;
            }
        }
        // Museum matte: wide matte (`amount` * 12% of the long edge) with a
        // thin darker inner border against the photo. Grows canvas.
        "museum_matte" => {
            let m = (a * 0.12 * long_edge).round() as u32;
            if m > 0 {
                let col = color.unwrap_or([245, 242, 235]);
                let t = ((m as f32 * 0.06).round() as u32).max(1).min(m);
                let line = [(col[0] as f32 * 0.35) as u8, (col[1] as f32 * 0.35) as u8, (col[2] as f32 * 0.35) as u8];
                let inner = frame_canvas(&rgb, [t, t, t, t], line);
                rgb = frame_canvas(&inner, [m - t, m - t, m - t, m - t], col);
            }
        }
        // Polaroid: white frame, thin on three sides and a larger bottom
        // margin (side = `amount` * 4% of the long edge). Grows canvas.
        "polaroid" => {
            let s = (a * 0.04 * long_edge).round() as u32;
            rgb = frame_canvas(&rgb, [s, s, s, s * 4], [250, 250, 247]);
        }
        _ => {}
    }
    DynamicImage::ImageRgb8(rgb)
}

// ── Cache generation (write-path addition) ────────────────────────────────

/// Render and cache the edited image for one size class, at
/// `thumbnails::edited_cache_path(cache_dir, hash, size, edit_digest(edits))`.
/// Returns the encoded JPEG bytes so a caller that just produced this render
/// can serve them directly instead of reading the cache file straight back
/// off disk (the thumb protocol's import fallback, lib.rs).
fn render_and_cache_class(
    bytes: &[u8],
    ext: &str,
    hash: &str,
    ops: &[EditOp],
    size: u32,
    digest: &str,
    cache_dir: &Path,
) -> Result<Vec<u8>, String> {
    let out = render_edited(bytes, ext, ops, Some(size)).map_err(|e| e.to_string())?;
    let jpeg = thumbnails::encode_jpeg(&out.image).map_err(|e| e.to_string())?;
    let path = thumbnails::edited_cache_path(cache_dir, hash, size, digest);
    thumbnails::write_cache(&path, &jpeg).map_err(|e| e.to_string())?;
    Ok(jpeg)
}

/// Re-render both the grid (256) and viewer (1280) classes for a file after an
/// edit save ("the only addition is invalidating/re-rendering the two cached
/// size classes for the file"). Returns the digest the UI should fold into the
/// thumbnail key so a stale cached copy is bypassed.
pub fn render_and_cache_both(
    bytes: &[u8],
    ext: &str,
    hash: &str,
    ops: &[EditOp],
    cache_dir: &Path,
) -> Result<String, String> {
    let digest = edit_digest(ops);
    render_and_cache_class(bytes, ext, hash, ops, scanner::THUMB_SIZE, &digest, cache_dir)?;
    render_and_cache_class(bytes, ext, hash, ops, scanner::VIEW_THUMB_SIZE, &digest, cache_dir)?;
    Ok(digest)
}

/// Render and cache exactly one size class (the on-demand thumb-protocol
/// fallback, lib.rs: a bulk import can write thousands of edit logs with no
/// pre-rendered cache entry, and a grid scroll only ever needs the 256 class
/// -- rendering both here would double the cost of that for no benefit).
/// `digest` is the caller's already-known `edit_digest(ops)`; unlike
/// `render_and_cache_both`, this does not recompute it, since the caller
/// typically already validated it against a DB row before getting here.
pub fn render_and_cache_one(
    bytes: &[u8],
    ext: &str,
    hash: &str,
    ops: &[EditOp],
    size: u32,
    digest: &str,
    cache_dir: &Path,
) -> Result<Vec<u8>, String> {
    render_and_cache_class(bytes, ext, hash, ops, size, digest, cache_dir)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;

    /// `set_edits` receives what `get_edits` returned, as JSON: the round trip
    /// must be exact, order included.
    #[test]
    fn edit_list_round_trips_for_set_edits() {
        let ops = vec![
            EditOp::Rotate { turns: 1 },
            EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.8 },
            EditOp::Tilt { angle: 2.5 },
            EditOp::AutoLight,
            EditOp::Tune { fill: 0.2, highlights: 0.0, shadows: 0.1, temperature: -0.3 },
            EditOp::Effect { name: "sepia".into(), amount: 0.7, color: None, center: None, radius: None },
        ];
        let json = serde_json::to_value(&ops).unwrap();
        let back: Vec<EditOp> = serde_json::from_value(json).unwrap();
        assert_eq!(back, ops);
    }

    // Timing probe behind the [profile.dev] opt-level override in Cargo.toml
    // (tone toggles were very slow in unoptimised dev builds before it).
    // Ignored: wall-clock, not an assertion. Run with:
    //   cargo test timing_tone_ops -- --ignored --nocapture           (dev)
    //   cargo test --release timing_tone_ops -- --ignored --nocapture
    #[test]
    #[ignore]
    fn timing_tone_ops() {
        use std::time::Instant;
        let t0 = Instant::now();
        // 6000x4000 (24MP) deterministic non-flat image, encoded as JPEG.
        let img = image::RgbImage::from_fn(6000, 4000, |x, y| {
            image::Rgb([
                ((x * 7 + y * 13) % 256) as u8,
                ((x * 3 + y * 5) % 200 + 30) as u8,
                ((x + y * 2) % 180 + 40) as u8,
            ])
        });
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Jpeg)
            .unwrap();
        println!("build+encode 24MP fixture: {:?}", t0.elapsed());

        let dir = tempfile::TempDir::new().unwrap();
        for (label, ops) in [
            ("autolight", vec![EditOp::AutoLight]),
            ("autocolor", vec![EditOp::AutoColor]),
            ("enhance", vec![EditOp::Enhance]),
            ("rotate1", vec![EditOp::Rotate { turns: 1 }]),
        ] {
            let hash = format!("{label:0<40}");
            let t = Instant::now();
            render_and_cache_both(&bytes, "jpg", &hash, &ops, dir.path()).unwrap();
            println!("render_and_cache_both [{label}]: {:?}", t.elapsed());
        }
    }

    // ── Normalisation (consecutive rotate ops collapse; 0 removes) ────────

    #[test]
    fn push_rotate_collapses_consecutive() {
        let mut ops = Vec::new();
        push_rotate(&mut ops, 1);
        push_rotate(&mut ops, 1);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 2 }]);
    }

    /// The grid's batch-rotate undo reverses a rotate by pushing its complement,
    /// not by popping the trailing op. These two cases are why: a photo that
    /// already carried a rotate has the batch's turn merged into that op, so
    /// popping it would throw away the photo's own rotation as well as the
    /// batch's.
    #[test]
    fn push_rotate_complement_restores_a_pre_existing_rotate() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }];
        push_rotate(&mut ops, 1); // batch rotates clockwise
        assert_eq!(ops, vec![EditOp::Rotate { turns: 2 }], "the batch merged in");
        push_rotate(&mut ops, 3); // undo pushes the complement
        assert_eq!(ops, vec![EditOp::Rotate { turns: 1 }], "back to the photo's own rotation");
    }

    #[test]
    fn push_rotate_complement_restores_a_log_ending_in_another_kind() {
        let mut ops = vec![EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 }];
        let before = ops.clone();
        push_rotate(&mut ops, 1); // appends, nothing to merge with
        push_rotate(&mut ops, 3); // complement cancels it back out
        assert_eq!(ops, before);
    }

    #[test]
    fn push_rotate_ccw_is_turns_three() {
        let mut ops = Vec::new();
        push_rotate(&mut ops, 3);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 3 }]);
    }

    #[test]
    fn push_rotate_full_turn_removes_op() {
        let mut ops = Vec::new();
        push_rotate(&mut ops, 1);
        push_rotate(&mut ops, 1);
        push_rotate(&mut ops, 1);
        push_rotate(&mut ops, 1);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_rotate_cw_then_ccw_cancels_to_zero() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }];
        push_rotate(&mut ops, 3);
        assert!(ops.is_empty());
    }

    // ── Digest (stable across runs; changes with the edit) ────────────────

    #[test]
    fn edit_digest_is_twelve_hex_chars_and_stable() {
        let ops = vec![EditOp::Rotate { turns: 1 }];
        let a = edit_digest(&ops);
        let b = edit_digest(&ops);
        assert_eq!(a, b);
        assert_eq!(a.len(), 12);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn edit_digest_changes_with_the_edit() {
        let a = vec![EditOp::Rotate { turns: 1 }];
        let b = vec![EditOp::Rotate { turns: 2 }];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    // ── Pixel-level rotate assertions (4x2 two-colour synthetic image) ────
    //
    // A 4-wide x 2-tall image, all pixels colour A except the top-right corner
    // (3,0), which is colour B. Corner-tracking pins down rotation direction,
    // not just dimensions.

    const A: image::Rgb<u8> = image::Rgb([10, 20, 30]);
    const B: image::Rgb<u8> = image::Rgb([200, 100, 50]);

    fn make_test_image() -> image::RgbImage {
        let mut img = image::RgbImage::from_pixel(4, 2, A);
        img.put_pixel(3, 0, B);
        img
    }

    #[test]
    fn rotate_one_turn_is_90_clockwise() {
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_rotate(img, 1).to_rgb8();
        assert_eq!(out.dimensions(), (2, 4));
        // Top-right corner of the original lands at bottom-right after CW90.
        assert_eq!(out.get_pixel(1, 3), &B);
        assert_eq!(out.get_pixel(0, 0), &A);
    }

    #[test]
    fn rotate_two_turns_is_180() {
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_rotate(img, 2).to_rgb8();
        assert_eq!(out.dimensions(), (4, 2));
        // Top-right corner lands at bottom-left after 180.
        assert_eq!(out.get_pixel(0, 1), &B);
        assert_eq!(out.get_pixel(3, 0), &A);
    }

    #[test]
    fn rotate_three_turns_is_90_counterclockwise() {
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_rotate(img, 3).to_rgb8();
        assert_eq!(out.dimensions(), (2, 4));
        // Top-right corner lands at top-left after CCW90.
        assert_eq!(out.get_pixel(0, 0), &B);
        assert_eq!(out.get_pixel(1, 3), &A);
    }

    #[test]
    fn rotate_zero_and_four_are_no_ops() {
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_rotate(img, 0).to_rgb8();
        assert_eq!(out.dimensions(), (4, 2));
        assert_eq!(out.get_pixel(3, 0), &B);
    }

    // ── render_edited: applies rotate; unknown op blocks rendering ───

    fn png_bytes(img: &image::RgbImage) -> Vec<u8> {
        let dyn_img = DynamicImage::ImageRgb8(img.clone());
        let mut buf = Vec::new();
        dyn_img
            .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn render_edited_applies_rotate_and_is_renderable() {
        let bytes = png_bytes(&make_test_image());
        let ops = vec![EditOp::Rotate { turns: 1 }];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(out.renderable);
        assert_eq!((out.image.width(), out.image.height()), (2, 4));
    }

    #[test]
    fn render_edited_unknown_op_shows_original_unrenderable() {
        let bytes = png_bytes(&make_test_image());
        let ops = vec![
            EditOp::Rotate { turns: 1 },
            EditOp::Unknown(serde_json::json!({ "op": "sepia" })),
        ];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(!out.renderable);
        // Original (unrotated) dimensions; the whole log was skipped.
        assert_eq!((out.image.width(), out.image.height()), (4, 2));
    }

    #[test]
    fn render_edited_empty_log_is_renderable_noop() {
        let bytes = png_bytes(&make_test_image());
        let out = render_edited(&bytes, "jpg", &[], None).unwrap();
        assert!(out.renderable);
        assert_eq!((out.image.width(), out.image.height()), (4, 2));
    }

    // ── Crop normalisation (replace trailing crop; full-frame removes) ────

    #[test]
    fn push_crop_appends_to_empty_log() {
        let mut ops = Vec::new();
        push_crop(&mut ops, 0.1, 0.0, 0.9, 1.0);
        assert_eq!(ops, vec![EditOp::Crop { l: 0.1, t: 0.0, r: 0.9, b: 1.0 }]);
    }

    #[test]
    fn push_crop_replaces_trailing_crop() {
        let mut ops = vec![EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 }];
        push_crop(&mut ops, 0.2, 0.2, 0.8, 0.8);
        assert_eq!(ops, vec![EditOp::Crop { l: 0.2, t: 0.2, r: 0.8, b: 0.8 }]);
    }

    #[test]
    fn push_crop_does_not_collapse_across_a_different_op() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }];
        push_crop(&mut ops, 0.1, 0.1, 0.9, 0.9);
        assert_eq!(
            ops,
            vec![EditOp::Rotate { turns: 1 }, EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 }]
        );
    }

    #[test]
    fn push_crop_full_frame_removes_trailing_crop() {
        let mut ops = vec![EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 }];
        push_crop(&mut ops, 0.0, 0.0, 1.0, 1.0);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_crop_full_frame_on_empty_log_stores_nothing() {
        let mut ops = Vec::new();
        push_crop(&mut ops, 0.0, 0.0, 1.0, 1.0);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_crop_full_frame_leaves_a_preceding_different_op_alone() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }];
        push_crop(&mut ops, 0.0, 0.0, 0.9999, 0.9999);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 1 }]);
    }

    // ── Tilt normalisation (clamp -15..15; replace trailing; 0 removes) ─

    #[test]
    fn push_tilt_appends_to_empty_log() {
        let mut ops = Vec::new();
        push_tilt(&mut ops, -2.5);
        assert_eq!(ops, vec![EditOp::Tilt { angle: -2.5 }]);
    }

    #[test]
    fn push_tilt_clamps_to_range() {
        let mut ops = Vec::new();
        push_tilt(&mut ops, 40.0);
        assert_eq!(ops, vec![EditOp::Tilt { angle: 15.0 }]);

        let mut ops = Vec::new();
        push_tilt(&mut ops, -40.0);
        assert_eq!(ops, vec![EditOp::Tilt { angle: -15.0 }]);
    }

    #[test]
    fn push_tilt_replaces_trailing_tilt() {
        let mut ops = vec![EditOp::Tilt { angle: 5.0 }];
        push_tilt(&mut ops, -3.0);
        assert_eq!(ops, vec![EditOp::Tilt { angle: -3.0 }]);
    }

    #[test]
    fn push_tilt_zero_removes_trailing_tilt() {
        let mut ops = vec![EditOp::Tilt { angle: 5.0 }];
        push_tilt(&mut ops, 0.0);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_tilt_zero_on_empty_log_stores_nothing() {
        let mut ops = Vec::new();
        push_tilt(&mut ops, 0.0);
        assert!(ops.is_empty());
    }

    // ── pop_last (undo pops whatever op is trailing) ───────────────

    #[test]
    fn trim_round_trips_and_replaces_itself() {
        let mut ops = Vec::new();
        push_trim(&mut ops, Some((1500, 4000)));
        push_trim(&mut ops, Some((500, 2500)));
        assert_eq!(ops, vec![EditOp::Trim { in_ms: 500, out_ms: 2500 }]);
        let json = serde_json::to_string(&ops).unwrap();
        assert_eq!(json, r#"[{"in_ms":500,"op":"trim","out_ms":2500}]"#);
        assert_eq!(serde_json::from_str::<Vec<EditOp>>(&json).unwrap(), ops);
        assert_eq!(trim_of(&ops), Some((500, 2500)));
        // A backwards trim is neither stored nor read as one.
        push_trim(&mut ops, Some((3000, 1000)));
        assert!(ops.is_empty());
        let bad: EditOp = serde_json::from_str(r#"{"op":"trim","in_ms":900,"out_ms":100}"#).unwrap();
        assert!(matches!(bad, EditOp::Unknown(_)));
        push_trim(&mut ops, Some((0, 10)));
        push_trim(&mut ops, None);
        assert_eq!(trim_of(&ops), None);
    }

    #[test]
    fn pop_last_removes_the_trailing_op() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }, EditOp::Tilt { angle: 2.0 }];
        pop_last(&mut ops);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 1 }]);
    }

    #[test]
    fn pop_last_on_empty_log_is_a_no_op() {
        let mut ops: Vec<EditOp> = Vec::new();
        pop_last(&mut ops);
        assert!(ops.is_empty());
    }

    // ── without_trailing_op (seed mode from the pre-op render) ────

    #[test]
    fn without_trailing_op_strips_a_matching_trailing_crop() {
        let ops = vec![
            EditOp::Rotate { turns: 1 },
            EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
        ];
        let reduced = without_trailing_op(&ops, OpKind::Crop).unwrap();
        assert_eq!(reduced, vec![EditOp::Rotate { turns: 1 }]);
    }

    #[test]
    fn without_trailing_op_strips_a_matching_trailing_tilt() {
        let ops = vec![EditOp::Tilt { angle: -3.0 }];
        let reduced = without_trailing_op(&ops, OpKind::Tilt).unwrap();
        assert!(reduced.is_empty());
    }

    #[test]
    fn without_trailing_op_is_none_when_the_trailing_op_is_a_different_kind() {
        // An earlier crop sitting under a later rotate must be left alone:
        // the rotate is trailing, not the crop, so there is nothing to seed.
        let ops = vec![
            EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
            EditOp::Rotate { turns: 1 },
        ];
        assert_eq!(without_trailing_op(&ops, OpKind::Crop), None);
        assert_eq!(without_trailing_op(&ops, OpKind::Tilt), None);
    }

    #[test]
    fn without_trailing_op_is_none_on_an_empty_log() {
        assert_eq!(without_trailing_op(&[], OpKind::Crop), None);
    }

    #[test]
    fn without_trailing_op_removes_only_the_trailing_op_not_earlier_ones() {
        // Two crops in the list can only happen with a different op between
        // them (push_crop replaces a trailing crop outright); the earlier
        // one must survive the reduction.
        let ops = vec![
            EditOp::Crop { l: 0.0, t: 0.0, r: 0.5, b: 0.5 },
            EditOp::Rotate { turns: 2 },
            EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
        ];
        let reduced = without_trailing_op(&ops, OpKind::Crop).unwrap();
        assert_eq!(
            reduced,
            vec![EditOp::Crop { l: 0.0, t: 0.0, r: 0.5, b: 0.5 }, EditOp::Rotate { turns: 2 }]
        );
    }

    // ── Crop pixel exactness (tiny asymmetric synthetic image) ────────────

    #[test]
    fn apply_crop_is_pixel_exact() {
        // 4x2 image, corner marker at (3, 0). Crop away the left column
        // (l=0.25 -> x0=1) and keep the rest: (1,0)-(4,2), width 3.
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_crop(img, 0.25, 0.0, 1.0, 1.0).to_rgb8();
        assert_eq!(out.dimensions(), (3, 2));
        // The marker (originally at (3,0)) is now at local (2,0).
        assert_eq!(out.get_pixel(2, 0), &B);
        assert_eq!(out.get_pixel(0, 0), &A);
        assert_eq!(out.get_pixel(1, 1), &A);
    }

    #[test]
    fn apply_crop_full_frame_is_identity() {
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_crop(img, 0.0, 0.0, 1.0, 1.0).to_rgb8();
        assert_eq!(out.dimensions(), (4, 2));
        assert_eq!(out.get_pixel(3, 0), &B);
    }

    // ── Tilt geometry (output dimensions and corner sampling) ─────────────

    #[test]
    fn tilt_output_size_square_at_45_degrees_matches_known_identity() {
        // The largest axis-aligned square inscribed in a square rotated 45
        // degrees has side = original_side / sqrt(2); a textbook identity,
        // independent of how `tilt_output_size` derives it.
        let (w, h) = tilt_output_size(100, 100, 45.0);
        let expected = (100.0_f64 / std::f64::consts::SQRT_2).floor() as u32;
        assert_eq!((w, h), (expected, expected));
    }

    #[test]
    fn tilt_output_size_zero_angle_is_identity() {
        assert_eq!(tilt_output_size(37, 21, 0.0), (37, 21));
    }

    #[test]
    fn tilt_output_size_shrinks_as_angle_grows() {
        let (w1, h1) = tilt_output_size(200, 150, 3.0);
        let (w2, h2) = tilt_output_size(200, 150, 10.0);
        let (w3, h3) = tilt_output_size(200, 150, 15.0);
        assert!(w1 > w2 && w2 > w3);
        assert!(h1 > h2 && h2 > h3);
    }

    #[test]
    fn tilt_output_size_preserves_original_aspect_ratio() {
        // Picasa's straighten keeps the photo's shape; it doesn't morph a
        // 4:3 photo into some other ratio as the angle grows. Allow 1px of
        // slack per side since w' and h' floor independently.
        let (w, h) = tilt_output_size(800, 600, 12.0);
        let orig_ratio = 800.0 / 600.0;
        let out_ratio = w as f64 / h as f64;
        assert!(
            (out_ratio - orig_ratio).abs() < 0.01,
            "expected ~{orig_ratio}, got {out_ratio} ({w}x{h})"
        );
    }

    #[test]
    fn apply_tilt_zero_angle_is_pixel_exact_identity() {
        // Pixel-index-centered sampling makes angle 0 land exactly on
        // integer source coordinates, so this must match the input exactly,
        // not just approximately (bilinear blur would show up as a failure).
        let img = DynamicImage::ImageRgb8(make_test_image());
        let out = apply_tilt(img, 0.0).to_rgb8();
        assert_eq!(out.dimensions(), (4, 2));
        assert_eq!(out.get_pixel(3, 0), &B);
        assert_eq!(out.get_pixel(0, 0), &A);
    }

    #[test]
    fn apply_tilt_shrinks_output_dimensions_for_nonzero_angle() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(200, 150, A));
        let out = apply_tilt(img, 10.0).to_rgb8();
        let expected = tilt_output_size(200, 150, 10.0);
        assert_eq!(out.dimensions(), expected);
        assert!(out.width() < 200);
        assert!(out.height() < 150);
    }

    #[test]
    fn apply_tilt_corners_sample_within_bounds_no_black_fill() {
        // A uniform background with no black anywhere in the source: if a
        // corner sample ever fell outside the source, `bilinear_sample`'s
        // clamp would still avoid black, but a wrong sign/axis convention in
        // the inverse-rotation math would show up as an out-of-range
        // coordinate elsewhere in the image. Cross-check by ensuring every
        // corner still reads the background colour exactly (uniform image,
        // so bilinear blending of any in-bounds neighbours still yields A).
        let bg = image::Rgb([40u8, 80, 120]);
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(120, 80, bg));
        let out = apply_tilt(img, -7.5).to_rgb8();
        let (w, h) = out.dimensions();
        assert!(w > 0 && h > 0);
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            assert_eq!(out.get_pixel(x, y), &bg);
        }
    }

    // ── Order sensitivity (crop-then-rotate differs from the reverse) ─

    #[test]
    fn op_order_changes_the_result() {
        let img_a = DynamicImage::ImageRgb8(make_test_image());
        let img_b = img_a.clone();

        let crop_then_rotate =
            apply_ops(img_a, &[EditOp::Crop { l: 0.0, t: 0.0, r: 0.5, b: 1.0 }, EditOp::Rotate { turns: 1 }])
                .to_rgb8();
        let rotate_then_crop =
            apply_ops(img_b, &[EditOp::Rotate { turns: 1 }, EditOp::Crop { l: 0.0, t: 0.0, r: 0.5, b: 1.0 }])
                .to_rgb8();

        // Crop-then-rotate: crop the 4x2 to its left half (2x2, both A),
        // then rotate 90 CW -> 2x2, still both A.
        assert_eq!(crop_then_rotate.dimensions(), (2, 2));
        // Rotate-then-crop: rotate the 4x2 to 2x4 first (marker now at
        // (1,3)), then crop to the left half of THAT -> 1x4, no marker.
        assert_eq!(rotate_then_crop.dimensions(), (1, 4));
        assert_ne!(crop_then_rotate.dimensions(), rotate_then_crop.dimensions());
    }

    // ── Digest changes with crop/tilt too ─────────────────────────────────

    #[test]
    fn edit_digest_changes_when_crop_changes() {
        let a = vec![EditOp::Crop { l: 0.0, t: 0.0, r: 0.5, b: 0.5 }];
        let b = vec![EditOp::Crop { l: 0.0, t: 0.0, r: 0.6, b: 0.5 }];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    #[test]
    fn edit_digest_changes_when_tilt_changes() {
        let a = vec![EditOp::Tilt { angle: 1.0 }];
        let b = vec![EditOp::Tilt { angle: 2.0 }];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    // ── render_edited applies crop and tilt ───────────────────────────────

    #[test]
    fn render_edited_applies_crop() {
        let bytes = png_bytes(&make_test_image());
        let ops = vec![EditOp::Crop { l: 0.25, t: 0.0, r: 1.0, b: 1.0 }];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(out.renderable);
        assert_eq!((out.image.width(), out.image.height()), (3, 2));
    }

    #[test]
    fn render_edited_applies_tilt() {
        let img = image::RgbImage::from_pixel(200, 150, A);
        let bytes = png_bytes(&img);
        let ops = vec![EditOp::Tilt { angle: 10.0 }];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(out.renderable);
        let expected = tilt_output_size(200, 150, 10.0);
        assert_eq!((out.image.width(), out.image.height()), expected);
    }

    // ── EditOp JSON shape round-trips (example: {"op":"crop","l":...}) ─────

    #[test]
    fn crop_op_serialises_with_documented_field_names() {
        let op = EditOp::Crop { l: 0.05, t: 0.0, r: 0.98, b: 0.91 };
        let value = serde_json::to_value(&op).unwrap();
        assert_eq!(value["op"], "crop");
        // f32 -> JSON number -> f64 does not round-trip to the same literal
        // (0.05_f32 as f64 != 0.05_f64), so compare via the round-tripped
        // EditOp instead of the raw JSON number.
        assert!(value.get("l").is_some());
        assert!(value.get("b").is_some());
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, op);
    }

    #[test]
    fn tilt_op_serialises_with_documented_field_names() {
        let op = EditOp::Tilt { angle: -2.5 };
        let value = serde_json::to_value(&op).unwrap();
        assert_eq!(value["op"], "tilt");
        assert_eq!(value["angle"], -2.5);
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, op);
    }

    // ── Redeye normalisation (replace trailing; empty rects removes) ────

    #[test]
    fn push_redeye_appends_to_empty_log() {
        let mut ops = Vec::new();
        let rects = vec![RedeyeRect { l: 0.1, t: 0.1, r: 0.2, b: 0.2 }];
        push_redeye(&mut ops, rects.clone());
        assert_eq!(ops, vec![EditOp::Redeye { rects }]);
    }

    #[test]
    fn push_redeye_replaces_trailing_redeye() {
        let mut ops = vec![EditOp::Redeye { rects: vec![RedeyeRect { l: 0.1, t: 0.1, r: 0.2, b: 0.2 }] }];
        let rects = vec![RedeyeRect { l: 0.3, t: 0.3, r: 0.4, b: 0.4 }];
        push_redeye(&mut ops, rects.clone());
        assert_eq!(ops, vec![EditOp::Redeye { rects }]);
    }

    #[test]
    fn push_redeye_does_not_collapse_across_a_different_op() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }];
        let rects = vec![RedeyeRect { l: 0.1, t: 0.1, r: 0.2, b: 0.2 }];
        push_redeye(&mut ops, rects.clone());
        assert_eq!(ops, vec![EditOp::Rotate { turns: 1 }, EditOp::Redeye { rects }]);
    }

    #[test]
    fn push_redeye_empty_rects_removes_trailing_redeye() {
        let mut ops = vec![EditOp::Redeye { rects: vec![RedeyeRect { l: 0.1, t: 0.1, r: 0.2, b: 0.2 }] }];
        push_redeye(&mut ops, vec![]);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_redeye_empty_rects_on_empty_log_stores_nothing() {
        let mut ops = Vec::new();
        push_redeye(&mut ops, vec![]);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_redeye_empty_rects_leaves_a_preceding_different_op_alone() {
        let mut ops = vec![EditOp::Rotate { turns: 1 }, EditOp::Redeye { rects: vec![RedeyeRect { l: 0.0, t: 0.0, r: 0.1, b: 0.1 }] }];
        push_redeye(&mut ops, vec![]);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 1 }]);
    }

    // ── Toggle normalisation (at most one, safe removal at any position) ─

    #[test]
    fn push_autolight_toggle_adds_then_removes() {
        let mut ops = Vec::new();
        push_autolight(&mut ops);
        assert_eq!(ops, vec![EditOp::AutoLight]);
        push_autolight(&mut ops);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_autocolor_toggle_adds_then_removes() {
        let mut ops = Vec::new();
        push_autocolor(&mut ops);
        assert_eq!(ops, vec![EditOp::AutoColor]);
        push_autocolor(&mut ops);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_enhance_toggle_adds_then_removes() {
        let mut ops = Vec::new();
        push_enhance(&mut ops);
        assert_eq!(ops, vec![EditOp::Enhance]);
        push_enhance(&mut ops);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_autolight_removes_from_a_non_trailing_position_with_geometry_ops_after_it() {
        // autolight sits under a later crop; toggling it off must remove it
        // in place and leave the crop (whose coordinates it cannot affect,
        // since autolight preserves dimensions) untouched.
        let mut ops = vec![
            EditOp::AutoLight,
            EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
        ];
        push_autolight(&mut ops);
        assert_eq!(ops, vec![EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 }]);
    }

    #[test]
    fn toggle_pushes_maintain_at_most_one_of_each_kind() {
        let mut ops = Vec::new();
        push_autolight(&mut ops);
        push_autocolor(&mut ops);
        push_enhance(&mut ops);
        // Toggling autolight back on again after it was never removed is not
        // this test's concern -- pushing it a second time here would toggle
        // it off, so instead assert the invariant on the log as built: one
        // of each.
        assert_eq!(ops.iter().filter(|op| matches!(op, EditOp::AutoLight)).count(), 1);
        assert_eq!(ops.iter().filter(|op| matches!(op, EditOp::AutoColor)).count(), 1);
        assert_eq!(ops.iter().filter(|op| matches!(op, EditOp::Enhance)).count(), 1);
    }

    // ── Digest changes with the new ops too ───────────────────────────────

    #[test]
    fn edit_digest_changes_when_redeye_changes() {
        let a = vec![EditOp::Redeye { rects: vec![RedeyeRect { l: 0.0, t: 0.0, r: 0.1, b: 0.1 }] }];
        let b: Vec<EditOp> = vec![];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    #[test]
    fn edit_digest_changes_when_autolight_toggles() {
        let a: Vec<EditOp> = vec![];
        let b = vec![EditOp::AutoLight];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    #[test]
    fn edit_digest_changes_when_autocolor_toggles() {
        let a: Vec<EditOp> = vec![];
        let b = vec![EditOp::AutoColor];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    #[test]
    fn edit_digest_changes_when_enhance_toggles() {
        let a: Vec<EditOp> = vec![];
        let b = vec![EditOp::Enhance];
        assert_ne!(edit_digest(&a), edit_digest(&b));
    }

    // ── JSON shape round-trips ──────────────────────────────────────────

    #[test]
    fn redeye_op_serialises_with_documented_field_names() {
        let op = EditOp::Redeye { rects: vec![RedeyeRect { l: 0.1, t: 0.2, r: 0.3, b: 0.4 }] };
        let value = serde_json::to_value(&op).unwrap();
        assert_eq!(value["op"], "redeye");
        assert!(value["rects"].is_array());
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, op);
    }

    #[test]
    fn autolight_op_serialises_with_documented_field_names() {
        let value = serde_json::to_value(&EditOp::AutoLight).unwrap();
        assert_eq!(value["op"], "autolight");
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, EditOp::AutoLight);
    }

    #[test]
    fn autocolor_op_serialises_with_documented_field_names() {
        let value = serde_json::to_value(&EditOp::AutoColor).unwrap();
        assert_eq!(value["op"], "autocolor");
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, EditOp::AutoColor);
    }

    #[test]
    fn enhance_op_serialises_with_documented_field_names() {
        let value = serde_json::to_value(&EditOp::Enhance).unwrap();
        assert_eq!(value["op"], "enhance");
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, EditOp::Enhance);
    }

    // ── Pixel-level: redeye (tiny synthetic image) ──────────────────────────

    #[test]
    fn apply_redeye_corrects_a_pure_red_block_inside_a_rect() {
        // 4x2 image, all background (A, not red), except a pure-red 2x1
        // block at (0..2, 0) which sits fully inside the rect [0, 0, 0.5, 1].
        let mut img = image::RgbImage::from_pixel(4, 2, A);
        img.put_pixel(0, 0, image::Rgb([255, 0, 0]));
        img.put_pixel(1, 0, image::Rgb([255, 0, 0]));
        let rects = vec![RedeyeRect { l: 0.0, t: 0.0, r: 0.5, b: 1.0 }];
        let out = apply_redeye(DynamicImage::ImageRgb8(img), &rects).to_rgb8();

        // Corrected: red replaced by min(g,b)=0, then darkened by 0.9 -- still 0.
        assert_eq!(out.get_pixel(0, 0), &image::Rgb([0, 0, 0]));
        assert_eq!(out.get_pixel(1, 0), &image::Rgb([0, 0, 0]));
    }

    #[test]
    fn apply_redeye_leaves_pixels_outside_every_rect_byte_identical() {
        let mut img = image::RgbImage::from_pixel(4, 2, A);
        img.put_pixel(3, 1, image::Rgb([255, 0, 0])); // outside the rect below
        let rects = vec![RedeyeRect { l: 0.0, t: 0.0, r: 0.5, b: 0.5 }];
        let out = apply_redeye(DynamicImage::ImageRgb8(img.clone()), &rects).to_rgb8();
        assert_eq!(out.get_pixel(3, 1), img.get_pixel(3, 1));
    }

    #[test]
    fn apply_redeye_leaves_non_red_pixels_inside_the_rect_byte_identical() {
        // Whole image is background colour A (not red); a rect covering the
        // full frame must still leave every pixel untouched.
        let img = image::RgbImage::from_pixel(4, 2, A);
        let rects = vec![RedeyeRect { l: 0.0, t: 0.0, r: 1.0, b: 1.0 }];
        let out = apply_redeye(DynamicImage::ImageRgb8(img.clone()), &rects).to_rgb8();
        assert_eq!(out, img);
    }

    // ── Pixel-level: autolight (low-contrast two-gray image) ───────────────

    #[test]
    fn apply_autolight_stretches_a_low_contrast_image_to_full_range() {
        // Half the image at gray 100, half at gray 120 -- low contrast. The
        // 0.5th/99.5th percentile bounds land at 100 and 120 on a 200-pixel
        // image (percentile counts of 1 each side), stretching that span to
        // the full 0..255 range: darker half maps near 0, lighter half near 255.
        let mut img = image::RgbImage::from_pixel(20, 10, image::Rgb([100, 100, 100]));
        for y in 0..10 {
            for x in 10..20 {
                img.put_pixel(x, y, image::Rgb([120, 120, 120]));
            }
        }
        let out = apply_autolight(DynamicImage::ImageRgb8(img)).to_rgb8();
        let dark = out.get_pixel(0, 0)[0];
        let light = out.get_pixel(19, 0)[0];
        assert!(dark < 10, "expected dark half near 0, got {dark}");
        assert!(light > 245, "expected light half near 255, got {light}");
    }

    #[test]
    fn apply_autolight_is_identity_on_a_flat_color_image() {
        let img = image::RgbImage::from_pixel(4, 2, image::Rgb([80, 80, 80]));
        let out = apply_autolight(DynamicImage::ImageRgb8(img.clone())).to_rgb8();
        assert_eq!(out, img);
    }

    // ── Pixel-level: autocolor (red-tinted uniform image) ───────────────────

    #[test]
    fn apply_autocolor_equalises_a_red_tinted_image_toward_gray() {
        // Uniform red-tinted color: R much higher than G/B. Gray-world scales
        // R down toward the green mean, leaving G unchanged and pulling the
        // result closer to neutral.
        let img = image::RgbImage::from_pixel(4, 2, image::Rgb([200, 100, 100]));
        let out = apply_autocolor(DynamicImage::ImageRgb8(img)).to_rgb8();
        let p = out.get_pixel(0, 0);
        // scale_r = 100/200 = 0.5 (within the clamp), so R lands at 100.
        assert_eq!(p[0], 100);
        assert_eq!(p[1], 100, "green is left unchanged");
        assert_eq!(p[2], 100, "scale_b = 100/100 = 1.0, unchanged");
    }

    // ── enhance == autolight then autocolor composed ──────────────────────

    #[test]
    fn apply_ops_enhance_matches_autolight_then_autocolor_composition() {
        let mut img = image::RgbImage::from_pixel(20, 10, image::Rgb([120, 60, 60]));
        for y in 0..10 {
            for x in 10..20 {
                img.put_pixel(x, y, image::Rgb([160, 100, 100]));
            }
        }
        let via_enhance = apply_ops(DynamicImage::ImageRgb8(img.clone()), &[EditOp::Enhance]).to_rgb8();
        let composed = apply_autocolor(apply_autolight(DynamicImage::ImageRgb8(img))).to_rgb8();
        assert_eq!(via_enhance, composed);
    }

    // ── render_edited applies the new ops ─────────────────────────────────

    #[test]
    fn render_edited_applies_redeye() {
        let mut img = image::RgbImage::from_pixel(4, 2, A);
        img.put_pixel(0, 0, image::Rgb([255, 0, 0]));
        let bytes = png_bytes(&img);
        let ops = vec![EditOp::Redeye { rects: vec![RedeyeRect { l: 0.0, t: 0.0, r: 0.5, b: 1.0 }] }];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(out.renderable);
        assert_eq!(out.image.to_rgb8().get_pixel(0, 0), &image::Rgb([0, 0, 0]));
    }

    // ── Tune normalisation (clamp; replace trailing; all-zero removes) ───────

    #[test]
    fn push_tune_appends_to_empty_log() {
        let mut ops = Vec::new();
        push_tune(&mut ops, 0.5, 0.2, 0.1, -0.3);
        assert_eq!(ops, vec![EditOp::Tune { fill: 0.5, highlights: 0.2, shadows: 0.1, temperature: -0.3 }]);
    }

    #[test]
    fn push_tune_replaces_trailing_tune() {
        let mut ops = vec![EditOp::Tune { fill: 0.5, highlights: 0.5, shadows: 0.5, temperature: 0.5 }];
        push_tune(&mut ops, 0.1, 0.1, 0.1, 0.1);
        assert_eq!(ops, vec![EditOp::Tune { fill: 0.1, highlights: 0.1, shadows: 0.1, temperature: 0.1 }]);
    }

    #[test]
    fn push_tune_all_zero_removes_trailing_tune_and_stores_nothing() {
        let mut ops = vec![EditOp::Tune { fill: 0.5, highlights: 0.5, shadows: 0.5, temperature: 0.5 }];
        push_tune(&mut ops, 0.0, 0.0, 0.0, 0.0);
        assert!(ops.is_empty());

        let mut ops = Vec::new();
        push_tune(&mut ops, 0.0, 0.0, 0.0, 0.0);
        assert!(ops.is_empty());
    }

    #[test]
    fn push_tune_clamps_out_of_range_values() {
        let mut ops = Vec::new();
        push_tune(&mut ops, 2.0, -1.0, 5.0, 3.0);
        assert_eq!(ops, vec![EditOp::Tune { fill: 1.0, highlights: 0.0, shadows: 1.0, temperature: 1.0 }]);

        let mut ops = Vec::new();
        push_tune(&mut ops, -1.0, -1.0, -1.0, -3.0);
        assert_eq!(ops, vec![EditOp::Tune { fill: 0.0, highlights: 0.0, shadows: 0.0, temperature: -1.0 }]);
    }

    #[test]
    fn push_tune_under_a_later_crop_is_not_replaced_but_appended_after() {
        let mut ops = vec![
            EditOp::Tune { fill: 0.2, highlights: 0.0, shadows: 0.0, temperature: 0.0 },
            EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
        ];
        push_tune(&mut ops, 0.4, 0.0, 0.0, 0.0);
        assert_eq!(
            ops,
            vec![
                EditOp::Tune { fill: 0.2, highlights: 0.0, shadows: 0.0, temperature: 0.0 },
                EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
                EditOp::Tune { fill: 0.4, highlights: 0.0, shadows: 0.0, temperature: 0.0 },
            ]
        );
    }

    #[test]
    fn tune_op_serialises_with_documented_field_names() {
        let op = EditOp::Tune { fill: 0.25, highlights: 0.5, shadows: 0.75, temperature: -0.5 };
        let value = serde_json::to_value(&op).unwrap();
        assert_eq!(value["op"], "tune");
        assert!(value.get("fill").is_some());
        assert!(value.get("highlights").is_some());
        assert!(value.get("shadows").is_some());
        assert!(value.get("temperature").is_some());
        let round_tripped: EditOp = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped, op);
    }

    // ── without_trailing_op for Tune ───────────────────────────────

    #[test]
    fn without_trailing_op_strips_a_matching_trailing_tune() {
        let ops = vec![
            EditOp::Rotate { turns: 1 },
            EditOp::Tune { fill: 0.3, highlights: 0.0, shadows: 0.0, temperature: 0.0 },
        ];
        let reduced = without_trailing_op(&ops, OpKind::Tune).unwrap();
        assert_eq!(reduced, vec![EditOp::Rotate { turns: 1 }]);
    }

    // ── Pixel-level: apply_tune (tiny synthetic pixels) ─────────

    #[test]
    fn apply_tune_all_zeros_is_pixel_identical() {
        let img = image::RgbImage::from_fn(4, 2, |x, y| image::Rgb([(x * 50) as u8, (y * 80) as u8, 128]));
        let out = apply_tune(DynamicImage::ImageRgb8(img.clone()), 0.0, 0.0, 0.0, 0.0).to_rgb8();
        assert_eq!(out, img);
    }

    #[test]
    fn apply_tune_fill_raises_dark_grey_and_leaves_white_alone() {
        let mut img = image::RgbImage::from_pixel(2, 1, image::Rgb([50, 50, 50]));
        img.put_pixel(1, 0, image::Rgb([255, 255, 255]));
        let out = apply_tune(DynamicImage::ImageRgb8(img), 1.0, 0.0, 0.0, 0.0).to_rgb8();
        assert!(out.get_pixel(0, 0)[0] > 50, "fill should raise a dark grey pixel");
        assert_eq!(out.get_pixel(1, 0), &image::Rgb([255, 255, 255]));
    }

    #[test]
    fn apply_tune_shadows_lowers_dark_mid_and_leaves_black_and_white_alone() {
        let mut img = image::RgbImage::from_pixel(3, 1, image::Rgb([80, 80, 80]));
        img.put_pixel(1, 0, image::Rgb([0, 0, 0]));
        img.put_pixel(2, 0, image::Rgb([255, 255, 255]));
        let out = apply_tune(DynamicImage::ImageRgb8(img), 0.0, 0.0, 1.0, 0.0).to_rgb8();
        assert!(out.get_pixel(0, 0)[0] < 80, "shadows should lower a dark-mid pixel");
        assert_eq!(out.get_pixel(1, 0), &image::Rgb([0, 0, 0]));
        assert_eq!(out.get_pixel(2, 0), &image::Rgb([255, 255, 255]));
    }

    #[test]
    fn apply_tune_temperature_shifts_r_and_b_on_mid_grey() {
        let img = image::RgbImage::from_pixel(1, 1, image::Rgb([128, 128, 128]));

        let warmer = apply_tune(DynamicImage::ImageRgb8(img.clone()), 0.0, 0.0, 0.0, 1.0).to_rgb8();
        let p = warmer.get_pixel(0, 0);
        assert!(p[0] > 128, "temperature +1 should raise R");
        assert!(p[2] < 128, "temperature +1 should lower B");

        let cooler = apply_tune(DynamicImage::ImageRgb8(img), 0.0, 0.0, 0.0, -1.0).to_rgb8();
        let p = cooler.get_pixel(0, 0);
        assert!(p[0] < 128, "temperature -1 should lower R");
        assert!(p[2] > 128, "temperature -1 should raise B");
    }

    #[test]
    fn apply_tune_preserves_dimensions() {
        let img = image::RgbImage::from_pixel(7, 3, image::Rgb([90, 90, 90]));
        let out = apply_tune(DynamicImage::ImageRgb8(img), 0.5, 0.5, 0.5, 0.5).to_rgb8();
        assert_eq!(out.dimensions(), (7, 3));
    }

    #[test]
    fn render_edited_applies_tune() {
        let img = image::RgbImage::from_pixel(4, 2, image::Rgb([50, 50, 50]));
        let bytes = png_bytes(&img);
        let ops = vec![EditOp::Tune { fill: 1.0, highlights: 0.0, shadows: 0.0, temperature: 0.0 }];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(out.renderable);
        assert!(out.image.to_rgb8().get_pixel(0, 0)[0] > 50);
    }


    // ── Named effects ───────────────────────────────────────────

    fn gradient() -> DynamicImage {
        let img = RgbImage::from_fn(16, 8, |x, y| image::Rgb([(x * 16) as u8, 90, (y * 30) as u8]));
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn effect_round_trips_and_unknown_names_stay_unrenderable() {
        let op = EditOp::Effect { name: "sepia".into(), amount: 0.5, color: None, center: None, radius: None };
        let json = serde_json::to_string(&op).unwrap();
        // 0.5 is exact in binary; 0.7 would widen to f64 digits through
        // serde_json's Value, as every f32 op field does (digests stay stable).
        assert_eq!(json, r#"{"amount":0.5,"name":"sepia","op":"effect"}"#, "optional params are omitted");
        let back: EditOp = serde_json::from_str(&json).unwrap();
        assert_eq!(back, op);
        let full = EditOp::Effect { name: "soft_focus".into(), amount: 1.0, color: Some([1, 2, 3]), center: Some([0.25, 0.75]), radius: Some(0.3) };
        let back: EditOp = serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        assert_eq!(back, full);
        let future: Vec<EditOp> = serde_json::from_str(r#"[{"op":"effect","name":"hologram","amount":1.0}]"#).unwrap();
        assert!(matches!(future[0], EditOp::Unknown(_)));
        assert!(!is_renderable(&future), "an effect this build lacks must not half-render");
    }

    #[test]
    fn push_effect_replaces_trailing_same_effect_and_drops_neutral() {
        let mut ops = Vec::new();
        push_effect(&mut ops, "sepia", 0.5, None, None, None);
        push_effect(&mut ops, "sepia", 0.9, None, None, None);
        assert_eq!(ops.len(), 1, "same effect on top replaces");
        assert!(matches!(ops[0], EditOp::Effect { ref name, amount, .. } if name == "sepia" && (amount - 0.9).abs() < 1e-6));
        push_effect(&mut ops, "glow", 1.0, None, None, None);
        assert_eq!(ops.len(), 2, "a different effect stacks");
        push_effect(&mut ops, "glow", 0.0, None, None, None);
        assert_eq!(ops.len(), 1, "neutral amount removes the trailing op");
        push_effect(&mut ops, "saturation", 0.5, None, None, None);
        assert_eq!(ops.len(), 1, "saturation's neutral is 0.5");
        push_effect(&mut ops, "nope", 1.0, None, None, None);
        assert_eq!(ops.len(), 1, "unknown names are ignored");
    }

    #[test]
    fn effects_keep_dimensions_and_do_what_they_say() {
        let base = gradient();
        for name in EFFECT_NAMES {
            let out = apply_effect(base.clone(), name, 1.0, None, None, None);
            let framing = ["border", "drop_shadow", "museum_matte", "polaroid"].contains(name);
            if framing {
                assert!(out.width() > base.width() && out.height() > base.height(), "{name} should grow the canvas");
            } else {
                assert_eq!((out.width(), out.height()), (base.width(), base.height()), "{name} changed size");
            }
        }
        let inv = apply_effect(base.clone(), "invert", 1.0, None, None, None).to_rgb8();
        let o = base.to_rgb8().get_pixel(10, 3).0;
        assert_eq!(inv.get_pixel(10, 3).0, [255 - o[0], 255 - o[1], 255 - o[2]], "invert is 255-p");
        let duo = apply_effect(base.clone(), "duotone", 1.0, Some([200, 100, 0]), None, None).to_rgb8();
        let d = duo.get_pixel(10, 3);
        assert!(d[0] > d[1] && d[1] > d[2] && d[2] == 0, "duotone maps luma onto the colour: {d:?}");
        let cine = apply_effect(base.clone(), "cinemascope", 1.0, None, None, None).to_rgb8();
        assert_eq!(cine.get_pixel(5, 0).0, [0, 0, 0], "top bar is black");
        assert_eq!(cine.get_pixel(5, 7).0, [0, 0, 0], "bottom bar is black");
        assert_eq!(cine.get_pixel(5, 4), base.to_rgb8().get_pixel(5, 4), "window is untouched");
        let bw = apply_effect(base.clone(), "bw", 1.0, None, None, None).to_rgb8();
        let p = bw.get_pixel(10, 3);
        assert!(p[0] == p[1] && p[1] == p[2], "bw at full amount is grey: {p:?}");
        let half = apply_effect(base.clone(), "bw", 0.5, None, None, None).to_rgb8();
        let q = half.get_pixel(10, 3);
        assert!(q[0] != q[1], "half amount keeps some colour");
        let same = apply_effect(base.clone(), "saturation", 0.5, None, None, None).to_rgb8();
        assert_eq!(same.get_pixel(10, 3), base.to_rgb8().get_pixel(10, 3), "saturation 0.5 is identity");
        let warm = apply_effect(base.clone(), "warmify", 1.0, None, None, None).to_rgb8();
        let (o, n) = (base.to_rgb8().get_pixel(8, 4).0, warm.get_pixel(8, 4).0);
        assert!(n[0] >= o[0] && n[2] <= o[2], "warmify raises red, lowers blue");
        let g1 = apply_effect(base.clone(), "film_grain", 1.0, None, None, None);
        let g2 = apply_effect(base.clone(), "film_grain", 1.0, None, None, None);
        assert_eq!(g1.to_rgb8().as_raw(), g2.to_rgb8().as_raw(), "grain is deterministic");
        let focal = apply_effect(base.clone(), "focal_bw", 1.0, None, Some([0.0, 0.0]), Some(0.05)).to_rgb8();
        let far = focal.get_pixel(15, 7);
        assert!(far[0] == far[1] && far[1] == far[2], "far from the focus is grey");
    }

    #[test]
    fn render_edited_applies_an_effect() {
        let mut bytes = Vec::new();
        gradient().write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
        let ops = vec![EditOp::Effect { name: "bw".into(), amount: 1.0, color: None, center: None, radius: None }];
        let out = render_edited(&bytes, "jpg", &ops, None).unwrap();
        assert!(out.renderable);
        let p = out.image.to_rgb8().get_pixel(10, 3).0;
        assert!(p[0] == p[1] && p[1] == p[2]);
    }

    // ── Retouch and text ────────────────────────────

    #[test]
    fn retouch_and_text_round_trip_and_replace_trailing() {
        let stroke = RetouchStroke { x: 0.5, y: 0.5, sx: 0.25, sy: 0.25, r: 0.1 };
        let item = TextItem { text: "Hi".into(), x: 0.5, y: 0.5, size: 0.1, color: [255, 255, 255], bold: true, outline: Some([0, 0, 0]) };
        let ops = vec![EditOp::Retouch { strokes: vec![stroke] }, EditOp::Text { items: vec![item.clone()] }];
        let json = serde_json::to_string(&ops).unwrap();
        let back: Vec<EditOp> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ops);
        assert!(is_renderable(&back));

        let mut log = Vec::new();
        push_retouch(&mut log, &[stroke]);
        push_retouch(&mut log, &[stroke, RetouchStroke { x: 0.1, y: 0.1, sx: 0.2, sy: 0.2, r: 0.05 }]);
        assert_eq!(log.len(), 1, "retouch replaces the trailing retouch");
        assert!(matches!(&log[0], EditOp::Retouch { strokes } if strokes.len() == 2));
        push_retouch(&mut log, &[]);
        assert!(log.is_empty(), "empty strokes removes it");
        push_text(&mut log, std::slice::from_ref(&item));
        push_text(&mut log, &[TextItem { text: "   ".into(), ..item.clone() }]);
        assert!(log.is_empty(), "blank text removes it");
        assert_eq!(without_trailing_op(&[EditOp::Text { items: vec![item] }], OpKind::Text).unwrap().len(), 0);
    }

    #[test]
    fn retouch_copies_the_source_disc_onto_the_target() {
        // Left half red, right half blue; clone a blue disc onto the red side.
        let img = RgbImage::from_fn(64, 32, |x, _| if x < 32 { image::Rgb([200, 0, 0]) } else { image::Rgb([0, 0, 200]) });
        let out = apply_retouch(DynamicImage::ImageRgb8(img), &[RetouchStroke { x: 0.25, y: 0.5, sx: 0.75, sy: 0.5, r: 0.1 }]).to_rgb8();
        assert_eq!(out.get_pixel(16, 16).0, [0, 0, 200], "centre of the target is now the source colour");
        assert_eq!(out.get_pixel(2, 2).0, [200, 0, 0], "outside the disc is untouched");
    }

    #[test]
    fn text_draws_pixels_around_its_anchor() {
        let img = RgbImage::from_pixel(200, 100, image::Rgb([0, 0, 0]));
        let item = TextItem { text: "Hello\nWorld".into(), x: 0.5, y: 0.5, size: 0.2, color: [255, 255, 255], bold: false, outline: None };
        let out = apply_text(DynamicImage::ImageRgb8(img), &[item]).to_rgb8();
        let lit = out.enumerate_pixels().filter(|(_, _, p)| p[0] > 128).count();
        assert!(lit > 100, "text rendered ({lit} bright pixels)");
        assert_eq!(out.get_pixel(2, 2).0, [0, 0, 0], "corner stays black");
        assert_eq!((out.width(), out.height()), (200, 100));
    }
}
