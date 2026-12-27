//! YuNet detector + SFace embedder.
//!
//! Runtime is `ort` (ONNX Runtime bindings): an early benchmark showed it
//! 5-11x faster than the pure-Rust `tract` alternative on both models (YuNet
//! 12 ms vs 137 ms, SFace 23 ms vs 59 ms, one core), which is worth the
//! native library `ort` links in (Cargo.toml; on Windows, Linux and Intel
//! Macs it is loaded at run time instead, see [`init_runtime`]). Both fp32
//! models are embedded via `include_bytes!` so a release binary needs no
//! resource directory.
//!
//! [`Engine`] holds two `ort` `Session`s and is not `Sync`; `faces::pass`
//! creates one per worker thread rather than sharing one, and configures each
//! session with a single intra-op thread since the worker pool already
//! parallelises across files.

use image::RgbImage;
use imageproc::geometric_transformations::{warp_into, Interpolation, Projection};
use ort::ep::CPU;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

use super::align;

const YUNET_BYTES: &[u8] =
    include_bytes!("../../models/face_detection_yunet_2023mar.onnx");
const SFACE_BYTES: &[u8] =
    include_bytes!("../../models/face_recognition_sface_2021dec.onnx");

/// YuNet's fixed input size.
const INPUT_SIZE: u32 = 640;
/// SFace's fixed input: a 112x112 aligned crop.
const ALIGNED_SIZE: u32 = 112;

/// Strides of YuNet's three detection heads, matching
/// `cv::FaceDetectorYNImpl::postProcess`.
const STRIDES: [u32; 3] = [8, 16, 32];
/// Score threshold: `sqrt(cls * obj) >= this` keeps a candidate box, same
/// default OpenCV's `FaceDetectorYN` uses.
const SCORE_THRESHOLD: f32 = 0.9;
/// NMS IoU threshold, same default.
const NMS_THRESHOLD: f32 = 0.3;

/// A detected face, normalised to the *oriented* image passed to
/// [`Engine::detect`] -- `[0, 1)` rect and keypoints, matching the `faces`
/// table's storage convention.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    /// l, t, r, b.
    pub rect: [f32; 4],
    pub score: f32,
    /// right eye, left eye, nose tip, right mouth corner, left mouth corner.
    pub kps: [[f32; 2]; 5],
}

/// Loaded YuNet + SFace sessions.
pub struct Engine {
    yunet: Session,
    sface: Session,
}

impl Engine {
    /// Loads both models from the embedded bytes. No network; on Windows the
    /// ONNX Runtime DLL is loaded first (see [`init_runtime`]).
    pub fn load() -> Result<Self, EngineError> {
        init_runtime()?;
        Ok(Self { yunet: build_session(YUNET_BYTES)?, sface: build_session(SFACE_BYTES)? })
    }

    /// Detects faces in `img`, an oriented (EXIF-corrected) RGB image of any
    /// size. Internally letterboxes into YuNet's fixed 640x640 input
    /// (top-left, zero padding, never stretched) and maps results back to
    /// `img`'s own normalised coordinate space.
    pub fn detect(&mut self, img: &RgbImage) -> Result<Vec<Detection>, EngineError> {
        let (scale, resized_w, resized_h) = letterbox_params(img.width(), img.height(), INPUT_SIZE);
        let data = letterbox_blob(img, resized_w, resized_h, INPUT_SIZE);
        let tensor = Tensor::<f32>::from_array((
            [1i64, 3, INPUT_SIZE as i64, INPUT_SIZE as i64],
            data,
        ))?;
        let outputs = self.yunet.run(ort::inputs![tensor])?;

        // Output order confirmed against the model's declared graph outputs
        // and against the concrete shapes each head produces at 640x640
        // input: six Sigmoid heads (cls_8,16,32 then obj_8,16,32), then six
        // Reshape heads (bbox_8,16,32 then kps_8,16,32) -- indices 0..3 /
        // 3..6 / 6..9 / 9..12 below.
        let mut raw = Vec::new();
        for (i, &stride) in STRIDES.iter().enumerate() {
            let cells = (INPUT_SIZE / stride) as usize; // cols == rows, square input
            let (_, cls) = outputs[i].try_extract_tensor::<f32>()?;
            let (_, obj) = outputs[3 + i].try_extract_tensor::<f32>()?;
            let (_, bbox) = outputs[6 + i].try_extract_tensor::<f32>()?;
            let (_, kps) = outputs[9 + i].try_extract_tensor::<f32>()?;
            decode_head(stride as f32, cells, cls, obj, bbox, kps, &mut raw);
        }

        let kept = nms(raw, NMS_THRESHOLD);
        let (img_w, img_h) = (img.width() as f32, img.height() as f32);
        Ok(kept.into_iter().map(|f| to_detection(f, scale, img_w, img_h)).collect())
    }

    /// Aligns `img` on `kps` (pixel coordinates in `img`, not normalised --
    /// the caller denormalises a [`Detection`]'s `kps` against the same image
    /// first) via a Umeyama similarity transform onto the ArcFace reference
    /// points, then embeds the 112x112 crop. Returns a unit-normalised 128-d
    /// embedding, so cosine similarity is a dot product.
    pub fn embed(&mut self, img: &RgbImage, kps: &[[f32; 2]; 5]) -> Result<[f32; 128], EngineError> {
        let src: [[f64; 2]; 5] = kps.map(|p| [p[0] as f64, p[1] as f64]);
        let m = align::similarity_matrix(&src, &align::ARCFACE_112);
        let projection = Projection::from_matrix(m)
            .ok_or_else(|| EngineError("singular face-alignment transform".to_string()))?;

        let mut aligned: RgbImage = image::ImageBuffer::new(ALIGNED_SIZE, ALIGNED_SIZE);
        warp_into(img, &projection, Interpolation::Bilinear, image::Rgb([0, 0, 0]), &mut aligned);

        let data = bgr_blob(&aligned);
        let tensor = Tensor::<f32>::from_array((
            [1i64, 3, ALIGNED_SIZE as i64, ALIGNED_SIZE as i64],
            data,
        ))?;
        let outputs = self.sface.run(ort::inputs![tensor])?;
        let (_, raw) = outputs[0].try_extract_tensor::<f32>()?;

        let mut out = [0f32; 128];
        out.copy_from_slice(&raw[..128]);
        let norm: f32 = out.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.0 {
            for v in out.iter_mut() {
                *v /= norm;
            }
        }
        Ok(out)
    }
}

/// Sets up ONNX Runtime once per process, with its telemetry off.
///
/// On Windows, Linux and Intel Macs it is Microsoft's official library, loaded
/// at run time by full path so no other copy on the system is picked up (see
/// [`runtime_library`]). The official Windows builds send usage telemetry
/// through Windows' event tracing unless it is turned off. Elsewhere ONNX
/// Runtime is linked in and has none, but turning it off costs nothing.
fn init_runtime() -> Result<(), EngineError> {
    static INIT: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        #[cfg(any(windows, target_os = "linux", all(target_os = "macos", target_arch = "x86_64")))]
        let builder = {
            let path = runtime_library()?;
            ort::init_from(&path).map_err(|e| format!("cannot load {}: {e}", path.display()))?
        };
        #[cfg(not(any(windows, target_os = "linux", all(target_os = "macos", target_arch = "x86_64"))))]
        let builder = ort::init();
        // `false` only when an environment already exists, which nothing else creates.
        let _ = builder.with_name("qicasa").with_telemetry(false).commit();
        Ok(())
    })
    .clone()
    .map_err(EngineError)
}

/// File name of the official ONNX Runtime library.
#[cfg(windows)]
const RUNTIME_FILE: &str = "onnxruntime.dll";
#[cfg(target_os = "linux")]
const RUNTIME_FILE: &str = "libonnxruntime.so.1";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const RUNTIME_FILE: &str = "libonnxruntime.dylib";

/// Where to load ONNX Runtime from, first match wins:
/// 1. `ORT_DYLIB_PATH`, the full path (ort's own convention);
/// 2. `QICASA_ORT_DIR`, a folder holding it: `.cargo/config.toml` points this
///    at `third_party/onnxruntime/` for `cargo run` and `cargo test`;
/// 3. beside the executable, which is where the packages put it. On Linux the
///    executable path has symlinks resolved, so a `/usr/bin` link to the real
///    binary still finds the library beside the binary. On macOS it is the
///    app bundle's `Contents/Frameworks/` instead, Apple's place for it.
#[cfg(any(windows, target_os = "linux", all(target_os = "macos", target_arch = "x86_64")))]
fn runtime_library() -> Result<std::path::PathBuf, String> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    if let Some(path) = var("ORT_DYLIB_PATH") {
        return Ok(path);
    }
    if let Some(dir) = var("QICASA_ORT_DIR") {
        let path = dir.join(RUNTIME_FILE);
        if !path.exists() {
            return Err(format!("no {} (run scripts/fetch-onnxruntime.sh)", path.display()));
        }
        return Ok(path);
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the program folder: {e}"))?;
    let dir = exe.parent().ok_or("cannot find the program folder")?;
    #[cfg(target_os = "macos")]
    let dir = dir.join("../Frameworks");
    Ok(dir.join(RUNTIME_FILE))
}

fn build_session(bytes: &[u8]) -> Result<Session, EngineError> {
    let mut builder = Session::builder()?
        .with_execution_providers([CPU::default().build()])?
        .with_optimization_level(GraphOptimizationLevel::Level3)?
        .with_intra_threads(1)?;
    Ok(builder.commit_from_memory(bytes)?)
}

// ── Letterbox preprocessing ──────────────────────────────

/// Uniform scale and resized dimensions that fit `(img_w, img_h)` into a
/// `target`x`target` square canvas without stretching or cropping. The
/// resized image is drawn at `(0, 0)`; anything beyond `(resized_w,
/// resized_h)` stays zero padding. A pure function so the mapping is
/// testable without loading a model.
fn letterbox_params(img_w: u32, img_h: u32, target: u32) -> (f32, u32, u32) {
    let scale = (target as f32 / img_w as f32).min(target as f32 / img_h as f32);
    let resized_w = ((img_w as f32 * scale).round() as u32).clamp(1, target);
    let resized_h = ((img_h as f32 * scale).round() as u32).clamp(1, target);
    (scale, resized_w, resized_h)
}

/// Resizes `img` to `(resized_w, resized_h)` and packs it into a top-left
/// letterboxed `target`x`target` canvas: BGR planar, raw 0..255 float32,
/// matching `cv::dnn::blobFromImage`'s defaults (scalefactor=1, mean=0, no
/// swapRB). Padding beyond the resized image stays zero.
fn letterbox_blob(img: &RgbImage, resized_w: u32, resized_h: u32, target: u32) -> Vec<f32> {
    let resized = image::imageops::resize(img, resized_w, resized_h, image::imageops::FilterType::Triangle);
    let plane = (target * target) as usize;
    let mut data = vec![0f32; 3 * plane];
    for y in 0..resized_h {
        for x in 0..resized_w {
            let p = resized.get_pixel(x, y);
            let idx = (y * target + x) as usize;
            data[idx] = p[2] as f32; // RGB -> BGR
            data[plane + idx] = p[1] as f32;
            data[2 * plane + idx] = p[0] as f32;
        }
    }
    data
}

/// Packs an already-sized image into a BGR planar, raw 0..255 float32
/// buffer -- the aligned 112x112 crop needs no letterboxing, it already
/// fills the frame exactly.
fn bgr_blob(img: &RgbImage) -> Vec<f32> {
    let (w, h) = (img.width(), img.height());
    let plane = (w * h) as usize;
    let mut data = vec![0f32; 3 * plane];
    for y in 0..h {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            let idx = (y * w + x) as usize;
            data[idx] = p[2] as f32;
            data[plane + idx] = p[1] as f32;
            data[2 * plane + idx] = p[0] as f32;
        }
    }
    data
}

// ── YuNet postprocessing (cv::FaceDetectorYNImpl::postProcess) ───────────

/// One decoded box in the 640x640 canvas's own pixel space, before mapping
/// back through the letterbox scale.
#[derive(Debug, Clone)]
struct RawFace {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    score: f32,
    kps: [[f32; 2]; 5],
}

/// Decodes one detection head's flat tensor slices (shapes `(1,cells²,1)`
/// for `cls`/`obj`, `(1,cells²,4)` for `bbox`, `(1,cells²,10)` for `kps`,
/// row-major over the `cells`x`cells` grid) into candidate boxes, appending
/// survivors of `SCORE_THRESHOLD` to `out`.
#[allow(clippy::too_many_arguments)]
fn decode_head(stride: f32, cells: usize, cls: &[f32], obj: &[f32], bbox: &[f32], kps: &[f32], out: &mut Vec<RawFace>) {
    for r in 0..cells {
        for c in 0..cells {
            let idx = r * cells + c;
            let cls_s = cls[idx].clamp(0.0, 1.0);
            let obj_s = obj[idx].clamp(0.0, 1.0);
            let score = (cls_s * obj_s).sqrt();
            if score < SCORE_THRESHOLD {
                continue;
            }

            let bb = &bbox[idx * 4..idx * 4 + 4];
            let cx = (c as f32 + bb[0]) * stride;
            let cy = (r as f32 + bb[1]) * stride;
            let w = bb[2].exp() * stride;
            let h = bb[3].exp() * stride;
            let x1 = cx - w / 2.0;
            let y1 = cy - h / 2.0;

            let kp = &kps[idx * 10..idx * 10 + 10];
            let mut face_kps = [[0f32; 2]; 5];
            for n in 0..5 {
                face_kps[n][0] = (kp[2 * n] + c as f32) * stride;
                face_kps[n][1] = (kp[2 * n + 1] + r as f32) * stride;
            }
            out.push(RawFace { x: x1, y: y1, w, h, score, kps: face_kps });
        }
    }
}

fn iou(a: &RawFace, b: &RawFace) -> f32 {
    let ax2 = a.x + a.w;
    let ay2 = a.y + a.h;
    let bx2 = b.x + b.w;
    let by2 = b.y + b.h;
    let ix1 = a.x.max(b.x);
    let iy1 = a.y.max(b.y);
    let ix2 = ax2.min(bx2);
    let iy2 = ay2.min(by2);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let inter = iw * ih;
    let union = a.w * a.h + b.w * b.h - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn nms(mut faces: Vec<RawFace>, iou_threshold: f32) -> Vec<RawFace> {
    faces.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
    let mut kept: Vec<RawFace> = Vec::new();
    'outer: for f in faces {
        for k in &kept {
            if iou(&f, k) > iou_threshold {
                continue 'outer;
            }
        }
        kept.push(f);
    }
    kept
}

/// Maps a canvas-space [`RawFace`] back through the letterbox `scale` into
/// `img`'s own pixel space, then normalises by `(img_w, img_h)`.
fn to_detection(f: RawFace, scale: f32, img_w: f32, img_h: f32) -> Detection {
    let x = f.x / scale;
    let y = f.y / scale;
    let w = f.w / scale;
    let h = f.h / scale;
    let rect = [
        (x / img_w).clamp(0.0, 1.0),
        (y / img_h).clamp(0.0, 1.0),
        ((x + w) / img_w).clamp(0.0, 1.0),
        ((y + h) / img_h).clamp(0.0, 1.0),
    ];
    let mut kps = [[0f32; 2]; 5];
    for (n, p) in f.kps.iter().enumerate() {
        kps[n][0] = (p[0] / scale / img_w).clamp(0.0, 1.0);
        kps[n][1] = (p[1] / scale / img_h).clamp(0.0, 1.0);
    }
    Detection { rect, score: f.score, kps }
}

// ── Errors ─────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct EngineError(String);

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "face engine error: {}", self.0)
    }
}

impl std::error::Error for EngineError {}

impl<R> From<ort::Error<R>> for EngineError {
    fn from(e: ort::Error<R>) -> Self {
        EngineError(e.to_string())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// The real runtime and both models load (on Windows and Linux, the
    /// library `runtime_library` finds), and a blank image runs through
    /// detection with no faces.
    #[test]
    fn engine_loads_and_finds_no_face_in_a_blank_image() {
        let mut engine = Engine::load().expect("the face engine loads");
        let blank = RgbImage::from_pixel(320, 240, image::Rgb([128, 128, 128]));
        assert!(engine.detect(&blank).expect("detection runs").is_empty());
    }

    #[test]
    fn letterbox_landscape_fits_width() {
        let (scale, w, h) = letterbox_params(1000, 500, 640);
        assert!((scale - 0.64).abs() < 1e-6);
        assert_eq!((w, h), (640, 320));
    }

    #[test]
    fn letterbox_portrait_fits_height() {
        let (scale, w, h) = letterbox_params(500, 1000, 640);
        assert!((scale - 0.64).abs() < 1e-6);
        assert_eq!((w, h), (320, 640));
    }

    #[test]
    fn letterbox_square_no_padding() {
        let (scale, w, h) = letterbox_params(640, 640, 640);
        assert_eq!(scale, 1.0);
        assert_eq!((w, h), (640, 640));
    }

    #[test]
    fn letterbox_small_image_upscales_to_fit() {
        let (scale, w, h) = letterbox_params(100, 50, 640);
        assert!((scale - 6.4).abs() < 1e-6);
        assert_eq!((w, h), (640, 320));
    }

    #[test]
    fn to_detection_maps_canvas_point_back_through_scale_and_normalises() {
        // A 1280x960 image letterboxed at scale 0.5 (canvas 640x480 used,
        // 160px of vertical padding below). A box at canvas (100,100,50,50)
        // should land at oriented-image pixel (200,200)-(300,300).
        let raw = RawFace {
            x: 100.0,
            y: 100.0,
            w: 50.0,
            h: 50.0,
            score: 0.95,
            kps: [[100.0, 100.0]; 5],
        };
        let det = to_detection(raw, 0.5, 1280.0, 960.0);
        assert!((det.rect[0] - 200.0 / 1280.0).abs() < 1e-5);
        assert!((det.rect[1] - 200.0 / 960.0).abs() < 1e-5);
        assert!((det.rect[2] - 300.0 / 1280.0).abs() < 1e-5);
        assert!((det.rect[3] - 300.0 / 960.0).abs() < 1e-5);
        assert!((det.kps[0][0] - 200.0 / 1280.0).abs() < 1e-5);
    }

    fn face(x: f32, y: f32, w: f32, h: f32, score: f32) -> RawFace {
        RawFace { x, y, w, h, score, kps: [[0.0, 0.0]; 5] }
    }

    #[test]
    fn nms_collapses_overlapping_boxes_to_the_higher_score() {
        let faces = vec![face(0.0, 0.0, 100.0, 100.0, 0.9), face(5.0, 5.0, 100.0, 100.0, 0.95)];
        let kept = nms(faces, 0.3);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].score, 0.95);
    }

    #[test]
    fn nms_keeps_disjoint_boxes() {
        let faces = vec![face(0.0, 0.0, 50.0, 50.0, 0.9), face(500.0, 500.0, 50.0, 50.0, 0.95)];
        let kept = nms(faces, 0.3);
        assert_eq!(kept.len(), 2);
    }

    /// Full pipeline on the test image: one face, a finite unit-norm
    /// embedding. Gated on the fixture existing so a checkout missing large
    /// test data doesn't fail the suite outright.
    #[test]
    fn detect_and_embed_lena() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/lena.jpg");
        if !std::path::Path::new(path).exists() {
            eprintln!("skipping detect_and_embed_lena: {path} not present");
            return;
        }
        let img = image::open(path).unwrap().to_rgb8();

        let mut engine = Engine::load().expect("engine should load embedded models");
        let detections = engine.detect(&img).expect("detect should run");
        assert_eq!(detections.len(), 1, "expected exactly one face in lena.jpg");

        let det = &detections[0];
        let (w, h) = (img.width() as f32, img.height() as f32);
        let mut px_kps = det.kps;
        for p in px_kps.iter_mut() {
            p[0] *= w;
            p[1] *= h;
        }
        let embedding = engine.embed(&img, &px_kps).expect("embed should run");
        assert!(embedding.iter().all(|v| v.is_finite()), "embedding must be finite");
        let norm: f32 = embedding.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-3, "embedding norm {norm} should be ~1.0");
    }
}
