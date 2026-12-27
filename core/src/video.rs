//! Video files: which names count as video, whether the library includes
//! them, and how they are hashed.
//!
//! Videos are opt-in. With `include_videos` off (the default) the scanner
//! creates no row for a video file and never opens one. The setting lives in
//! `<app_data_dir>/videos.json`, outside SQLite, so a schema bump does not
//! reset it.
//!
//! The scanner reads the setting through a process-wide flag
//! (`set_included` / `included`) rather than a parameter: every scan entry
//! point and the watcher would otherwise need it threaded through, and the
//! flag is one value for the whole app, like the face join threshold.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

/// Extensions treated as video, lowercase.
pub const VIDEO_EXTS: &[&str] = &["mp4", "mov", "avi", "mkv", "m4v"];

pub fn is_video_ext(ext: &str) -> bool {
    VIDEO_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// True when `name` has a video extension.
pub fn is_video_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| is_video_ext(ext))
}

static INCLUDED: AtomicBool = AtomicBool::new(false);

/// Whether scans pick up video files. Off until `AppState::open` loads the
/// setting, so nothing reads a video before the user has turned it on.
pub fn included() -> bool {
    INCLUDED.load(Ordering::Relaxed)
}

pub fn set_included(on: bool) {
    INCLUDED.store(on, Ordering::Relaxed);
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoConfig {
    /// Show video files in the library. Turning it on or off takes effect at
    /// the next scan of each root.
    #[serde(default)]
    pub include_videos: bool,
    /// Download video assets in an Immich import. Separate from
    /// `include_videos`: a large video costs a long download even when the
    /// library would show it.
    #[serde(default)]
    pub immich_import_videos: bool,
}

/// Read `videos.json`. `Ok(None)` when the file does not exist yet.
pub fn load_config(path: &Path) -> std::io::Result<Option<VideoConfig>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let config = serde_json::from_slice(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(config))
}

/// Atomic write, same discipline as `places::save_config`.
pub fn save_config(path: &Path, config: &VideoConfig) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(config).map_err(std::io::Error::other)?;
    let mut tmp = path.to_path_buf();
    tmp.set_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// How much of each end of a video goes into its hash.
const HASH_SPAN: u64 = 1024 * 1024;

/// Content hash of a video, read from its first and last MiB and its size
/// rather than the whole file: a phone video can run to several GB, and the
/// hash is only an identity key (thumbnail cache, sidecar, albums).
///
/// A version tag goes in first, so this never equals the whole-file SHA-1
/// of the same bytes. Output is 40 hex characters like every other hash.
pub fn partial_hash(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut hasher = Sha1::new();
    hasher.update(b"qicasa-video-hash-1\0");
    hasher.update(size.to_le_bytes());
    let mut buf = Vec::with_capacity((2 * HASH_SPAN).min(size) as usize);
    if size <= 2 * HASH_SPAN {
        file.read_to_end(&mut buf)?;
    } else {
        (&mut file).take(HASH_SPAN).read_to_end(&mut buf)?;
        file.seek(SeekFrom::Start(size - HASH_SPAN))?;
        file.take(HASH_SPAN).read_to_end(&mut buf)?;
    }
    hasher.update(&buf);
    Ok(format!("{:x}", hasher.finalize()))
}

// ── ffmpeg and ffprobe ───────────────────────────────────────────────────────
//
// Video is read through the `ffmpeg` and `ffprobe` programs the user
// installs, not a linked library. `QICASA_FFMPEG` / `QICASA_FFPROBE` name a
// binary by path; otherwise each is looked up on PATH, then in `EXTRA_DIRS`.

/// Where package managers put ffmpeg outside the PATH an app gets. On macOS an
/// app started from Finder has only `/usr/bin:/bin:/usr/sbin:/sbin`, so
/// Homebrew (`/opt/homebrew/bin` on Apple Silicon, `/usr/local/bin` on Intel)
/// and MacPorts (`/opt/local/bin`) installs are not on it.
const EXTRA_DIRS: &[&str] = if cfg!(target_os = "macos") { &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] } else { &[] };

/// The first of `dirs` that holds a file called `name`.
fn find_in(name: &str, dirs: impl IntoIterator<Item = std::path::PathBuf>) -> Option<std::path::PathBuf> {
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// What to run for `name`: the override, else the bare name for PATH lookup,
/// else a copy in `EXTRA_DIRS` when PATH has none.
fn program(name: &'static str) -> std::ffi::OsString {
    let var = if name == "ffmpeg" { "QICASA_FFMPEG" } else { "QICASA_FFPROBE" };
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return v;
    }
    if !EXTRA_DIRS.is_empty() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        if find_in(name, std::env::split_paths(&path)).is_none() {
            if let Some(found) = find_in(name, EXTRA_DIRS.iter().map(std::path::PathBuf::from)) {
                return found.into();
            }
        }
    }
    name.into()
}

/// Why a video could not be read.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolError {
    /// The program is not installed (or not on PATH).
    Missing(&'static str),
    /// It ran and failed, or timed out: a broken file or a codec this build
    /// of ffmpeg cannot decode.
    Failed(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::Missing(name) => write!(f, "{name} is not installed"),
            ToolError::Failed(e) => f.write_str(e),
        }
    }
}

pub(crate) fn tool(name: &'static str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program(name));
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// A probe or a frame grab that takes longer than this is treated as a
/// failure (a damaged file can make ffmpeg spin).
const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Run `cmd`, collecting stdout, and kill it at `TOOL_TIMEOUT`.
fn run(name: &'static str, mut cmd: std::process::Command) -> Result<Vec<u8>, ToolError> {
    use std::process::Stdio;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ToolError::Missing(name)),
        Err(e) => return Err(ToolError::Failed(format!("starting {name}: {e}"))),
    };
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + TOOL_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ToolError::Failed(format!("{name} timed out")));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(e) => return Err(ToolError::Failed(format!("waiting for {name}: {e}"))),
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr);
        let last = msg.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no message");
        return Err(ToolError::Failed(format!("{name}: {last}")));
    }
    Ok(stdout)
}

/// What `ffprobe` says about a video.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Probe {
    pub duration_ms: Option<i64>,
    /// Display size: already swapped for a video recorded rotated 90 or 270
    /// degrees, which is how ffmpeg hands frames out.
    pub width: Option<i64>,
    pub height: Option<i64>,
    /// When it was recorded, as local wall-clock time stored as Unix ms --
    /// the same convention as a photo's EXIF `taken_at`.
    pub taken_at: Option<i64>,
    pub gps: Option<(f64, f64)>,
    pub codec: Option<String>,
    /// Frames per second of the video stream (its average rate).
    pub fps: Option<f64>,
    pub has_audio: bool,
}

pub fn probe(path: &Path) -> Result<Probe, ToolError> {
    let mut cmd = tool("ffprobe");
    cmd.args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"]).arg(path);
    let out = run("ffprobe", cmd)?;
    let json: serde_json::Value = serde_json::from_slice(&out).map_err(|e| ToolError::Failed(format!("ffprobe output: {e}")))?;
    Ok(parse_probe(&json))
}

fn parse_probe(json: &serde_json::Value) -> Probe {
    let format = &json["format"];
    let tags = &format["tags"];
    let video = json["streams"].as_array().and_then(|s| s.iter().find(|s| s["codec_type"] == "video"));
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64());

    let duration_ms = num(&format["duration"])
        .or_else(|| video.and_then(|v| num(&v["duration"])))
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| (d * 1000.0).round() as i64);

    let (mut width, mut height) = (None, None);
    let (mut codec, mut fps) = (None, None);
    let has_audio = json["streams"].as_array().is_some_and(|s| s.iter().any(|s| s["codec_type"] == "audio"));
    let rate = |v: &serde_json::Value| -> Option<f64> {
        let (n, d) = v.as_str()?.split_once('/')?;
        let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
        (d > 0.0 && n > 0.0).then(|| n / d).filter(|r| r.is_finite() && *r <= 1000.0)
    };
    if let Some(v) = video {
        fps = rate(&v["avg_frame_rate"]).or_else(|| rate(&v["r_frame_rate"]));
        width = v["width"].as_i64();
        height = v["height"].as_i64();
        codec = v["codec_name"].as_str().map(str::to_owned);
        let rotation = v["side_data_list"]
            .as_array()
            .and_then(|l| l.iter().find_map(|d| d["rotation"].as_f64()))
            .or_else(|| num(&v["tags"]["rotate"]))
            .unwrap_or(0.0);
        if (rotation.round() as i64).rem_euclid(180) == 90 {
            std::mem::swap(&mut width, &mut height);
        }
    }

    let tag = |key: &str| tags[key].as_str().or_else(|| video.and_then(|v| v["tags"][key].as_str()));
    let taken_at = tag("com.apple.quicktime.creationdate")
        .and_then(parse_local_datetime)
        .or_else(|| tag("creation_time").and_then(parse_utc_datetime).map(utc_to_local_ms));
    let gps = tag("com.apple.quicktime.location.ISO6709").or_else(|| tag("location")).and_then(parse_iso6709);

    Probe { duration_ms, width, height, taken_at, gps, codec, fps, has_audio }
}

/// An RFC 3339 time with an offset (`2024-06-01T05:34:56-0700` or `-07:00`)
/// as its own wall-clock time, stored as Unix ms like EXIF `taken_at`.
fn parse_local_datetime(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<u16>().ok();
    let month = time::Month::try_from(n(5..7)? as u8).ok()?;
    let date = time::Date::from_calendar_date(n(0..4)? as i32, month, n(8..10)? as u8).ok()?;
    let wall = date.with_hms(n(11..13)? as u8, n(14..16)? as u8, n(17..19)? as u8).ok()?;
    Some(wall.assume_utc().unix_timestamp() * 1000)
}

/// `creation_time` as ffprobe prints it (`2024-06-01T12:34:56.000000Z`), as
/// Unix seconds.
fn parse_utc_datetime(s: &str) -> Option<i64> {
    time::OffsetDateTime::parse(s.trim(), &time::format_description::well_known::Rfc3339).ok().map(|t| t.unix_timestamp())
}

/// A UTC instant as this machine's wall-clock time at that moment (daylight
/// saving included), stored as Unix ms. Falls back to UTC where the offset
/// cannot be had.
fn utc_to_local_ms(unix_s: i64) -> i64 {
    (unix_s + local_offset_secs(unix_s)) * 1000
}

#[cfg(unix)]
fn local_offset_secs(unix_s: i64) -> i64 {
    let t = unix_s as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes only into `tm`, which outlives the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

#[cfg(not(unix))]
fn local_offset_secs(_unix_s: i64) -> i64 {
    0
}

/// ISO 6709 as phones write it: `+37.7749-122.4194/` or with an altitude,
/// `+37.7749-122.4194+012.345/`.
fn parse_iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim().trim_end_matches('/');
    let starts: Vec<usize> = s.char_indices().filter(|(_, c)| *c == '+' || *c == '-').map(|(i, _)| i).collect();
    if starts.len() < 2 || starts[0] != 0 {
        return None;
    }
    let lat: f64 = s[starts[0]..starts[1]].parse().ok()?;
    let lon: f64 = s[starts[1]..*starts.get(2).unwrap_or(&s.len())].parse().ok()?;
    if (lat == 0.0 && lon == 0.0) || lat.abs() > 90.0 || lon.abs() > 180.0 {
        return None;
    }
    Some((lat, lon))
}

/// Write the part of `src` from `in_ms` to `out_ms` to `dest`, copying the
/// video and audio streams without re-encoding. The cut can only start on a
/// keyframe, so the copy begins at the keyframe at or before `in_ms`: usually
/// a second or two early on phone video, more on a file with few keyframes. The container and its metadata
/// (recording date, location, rotation) carry over. There is no timeout:
/// copying a long clip is bounded by disk speed, not by decoding. A failed
/// copy leaves no file at `dest`.
pub fn trim_copy(src: &Path, dest: &Path, in_ms: i64, out_ms: i64) -> Result<(), ToolError> {
    let secs = |ms: i64| format!("{:.3}", ms.max(0) as f64 / 1000.0);
    let mut cmd = tool("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-n"]);
    cmd.args(["-ss", &secs(in_ms)]).arg("-i").arg(src);
    cmd.args(["-t", &secs(out_ms - in_ms)]);
    // Video and audio only: the data streams phones add (timecode, live photo
    // metadata) often cannot be written to the same container again.
    cmd.args(["-map", "0:v", "-map", "0:a?", "-c", "copy", "-map_metadata", "0", "-avoid_negative_ts", "make_zero"]);
    cmd.arg(dest);
    cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ToolError::Missing("ffmpeg")),
        Err(e) => return Err(ToolError::Failed(format!("starting ffmpeg: {e}"))),
    };
    if out.status.success() && dest.is_file() {
        return Ok(());
    }
    let _ = std::fs::remove_file(dest);
    let msg = String::from_utf8_lossy(&out.stderr);
    Err(ToolError::Failed(msg.lines().last().unwrap_or("ffmpeg failed").trim().to_owned()))
}

/// Where in a video its poster frame is taken: a second in, or a tenth of the
/// way through a clip shorter than ten seconds. The very first frame of a
/// phone clip is often black or blurred by the camera settling.
pub fn poster_time_ms(duration_ms: Option<i64>) -> i64 {
    duration_ms.map_or(0, |d| (d / 10).min(1000))
}

/// One frame of the video at `at_ms`, upright, scaled so its longer edge is
/// at most `max_edge`.
pub fn poster(path: &Path, at_ms: i64, max_edge: u32) -> Result<image::DynamicImage, ToolError> {
    let mut cmd = tool("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-threads", "2"]);
    if at_ms > 0 {
        cmd.args(["-ss", &format!("{:.3}", at_ms as f64 / 1000.0)]);
    }
    let scale = format!("scale='min({max_edge},iw)':'min({max_edge},ih)':force_original_aspect_ratio=decrease");
    cmd.arg("-i").arg(path).args(["-frames:v", "1", "-an", "-vf", &scale, "-f", "image2pipe", "-c:v", "png", "-"]);
    let png = run("ffmpeg", cmd)?;
    if png.is_empty() {
        return Err(ToolError::Failed("ffmpeg returned no frame".to_owned()));
    }
    image::load_from_memory_with_format(&png, image::ImageFormat::Png).map_err(|e| ToolError::Failed(format!("decoding the frame: {e}")))
}

/// What the installed ffmpeg can do, for the Settings line.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Tools {
    /// `ffmpeg -version`'s version word, `None` when ffmpeg is missing.
    pub ffmpeg: Option<String>,
    pub ffprobe: bool,
    /// Whether it decodes H.264 and HEVC (what phones record).
    pub h264: bool,
    pub hevc: bool,
}

pub fn tools() -> Tools {
    let version = {
        let mut cmd = tool("ffmpeg");
        cmd.arg("-version");
        run("ffmpeg", cmd).ok().map(|out| {
            let text = String::from_utf8_lossy(&out);
            text.split_whitespace().nth(2).unwrap_or("unknown").to_owned()
        })
    };
    let ffprobe = {
        let mut cmd = tool("ffprobe");
        cmd.arg("-version");
        run("ffprobe", cmd).is_ok()
    };
    let (mut h264, mut hevc) = (false, false);
    if version.is_some() {
        let mut cmd = tool("ffmpeg");
        cmd.args(["-hide_banner", "-decoders"]);
        if let Ok(out) = run("ffmpeg", cmd) {
            for line in String::from_utf8_lossy(&out).lines() {
                // " VFS..D h264   H.264 / AVC ...": the codec a decoder handles
                // is its name or, for a wrapper, "(codec h264)".
                let mut words = line.split_whitespace();
                let (Some(flags), Some(name)) = (words.next(), words.next()) else { continue };
                if !flags.starts_with('V') {
                    continue;
                }
                let codec = line.rsplit_once("(codec ").map(|(_, c)| c.trim_end_matches(')')).unwrap_or(name);
                h264 |= codec == "h264";
                hevc |= codec == "hevc";
            }
        }
    }
    Tools { ffmpeg: version, ffprobe, h264, hevc }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_in_takes_the_first_folder_holding_the_program() {
        let (a, b, c) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(b.path().join("ffmpeg"), b"").unwrap();
        std::fs::write(c.path().join("ffmpeg"), b"").unwrap();
        // A folder named like the program is not the program.
        std::fs::create_dir(a.path().join("ffprobe")).unwrap();
        let dirs = || [a.path(), b.path(), c.path()].map(std::path::Path::to_path_buf);
        assert_eq!(find_in("ffmpeg", dirs()), Some(b.path().join("ffmpeg")));
        assert_eq!(find_in("ffprobe", dirs()), None);
    }

    #[test]
    fn probe_json_rotation_dates_and_location() {
        let json: serde_json::Value = serde_json::from_str(r#"{
            "streams": [
                {"codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080,
                 "avg_frame_rate": "30000/1001", "r_frame_rate": "30/1",
                 "side_data_list": [{"side_data_type": "Display Matrix", "rotation": -90}]},
                {"codec_type": "audio", "codec_name": "aac"}
            ],
            "format": {"duration": "3.500000", "tags": {
                "creation_time": "2024-06-01T12:34:56.000000Z",
                "com.apple.quicktime.creationdate": "2024-06-01T05:34:56-0700",
                "com.apple.quicktime.location.ISO6709": "+37.7749-122.4194+012.345/"
            }}
        }"#).unwrap();
        let p = parse_probe(&json);
        assert_eq!(p.duration_ms, Some(3500));
        assert_eq!((p.width, p.height), (Some(1080), Some(1920)));
        assert_eq!(p.codec.as_deref(), Some("hevc"));
        assert!(p.fps.is_some_and(|f| (f - 29.97).abs() < 0.01));
        assert!(p.has_audio);
        // The Apple tag's own wall-clock time, 05:34:56.
        let wall = time::Date::from_calendar_date(2024, time::Month::June, 1).unwrap().with_hms(5, 34, 56).unwrap();
        assert_eq!(p.taken_at, Some(wall.assume_utc().unix_timestamp() * 1000));
        assert_eq!(p.gps, Some((37.7749, -122.4194)));
    }

    #[test]
    fn probe_json_without_tags() {
        let json: serde_json::Value = serde_json::from_str(r#"{
            "streams": [{"codec_type": "video", "codec_name": "h264", "width": 640, "height": 360, "avg_frame_rate": "0/0"}],
            "format": {"duration": "N/A"}
        }"#).unwrap();
        let p = parse_probe(&json);
        assert_eq!(p, Probe { width: Some(640), height: Some(360), codec: Some("h264".into()), ..Probe::default() });
    }

    #[test]
    fn iso6709_and_poster_time() {
        assert_eq!(parse_iso6709("+37.7749-122.4194/"), Some((37.7749, -122.4194)));
        assert_eq!(parse_iso6709("-33.8688+151.2093+005.000/"), Some((-33.8688, 151.2093)));
        assert_eq!(parse_iso6709("+00.0000+000.0000/"), None);
        assert_eq!(parse_iso6709("garbage"), None);
        assert_eq!(poster_time_ms(None), 0);
        assert_eq!(poster_time_ms(Some(3500)), 350);
        assert_eq!(poster_time_ms(Some(60_000)), 1000);
    }

    /// Runs only where ffmpeg is installed: makes a two-second clip and reads
    /// it back through `probe` and `poster`.
    #[test]
    fn probe_and_poster_with_real_ffmpeg() {
        if tools().ffmpeg.is_none() || !tools().h264 {
            eprintln!("skipped: no ffmpeg with H.264");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mp4");
        let status = tool("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=10:duration=2", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success());
        let p = probe(&clip).unwrap();
        assert_eq!((p.width, p.height), (Some(320), Some(180)));
        assert!(p.duration_ms.is_some_and(|d| (1900..=2100).contains(&d)), "{:?}", p.duration_ms);
        let img = poster(&clip, poster_time_ms(p.duration_ms), 256).unwrap();
        assert_eq!((img.width(), img.height()), (256, 144));
        assert!(matches!(poster(&dir.path().join("missing.mp4"), 0, 256), Err(ToolError::Failed(_))));
    }

    #[test]
    fn video_names() {
        assert!(is_video_name("clip.MP4"));
        assert!(is_video_name("a.b.mov"));
        assert!(!is_video_name("photo.jpg"));
        assert!(!is_video_name("mp4"));
    }

    #[test]
    fn partial_hash_reads_both_ends_and_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let big = vec![7u8; (3 * HASH_SPAN) as usize];
        let a = dir.path().join("a.mp4");
        std::fs::write(&a, &big).unwrap();
        let ha = partial_hash(&a).unwrap();
        assert_eq!(ha.len(), 40);

        // A change in the middle is outside both spans: same hash.
        let mut mid = big.clone();
        mid[(HASH_SPAN + 10) as usize] = 1;
        let b = dir.path().join("b.mp4");
        std::fs::write(&b, &mid).unwrap();
        assert_eq!(partial_hash(&b).unwrap(), ha);

        // A change near the end is inside the tail span.
        let mut tail = big.clone();
        *tail.last_mut().unwrap() = 1;
        std::fs::write(&b, &tail).unwrap();
        assert_ne!(partial_hash(&b).unwrap(), ha);

        // One extra byte changes the size.
        let mut longer = big;
        longer.push(7);
        std::fs::write(&b, &longer).unwrap();
        assert_ne!(partial_hash(&b).unwrap(), ha);
    }

    #[test]
    fn partial_hash_differs_from_whole_file_sha1() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("small.mov");
        std::fs::write(&p, b"tiny").unwrap();
        let whole = format!("{:x}", Sha1::digest(b"tiny"));
        assert_ne!(partial_hash(&p).unwrap(), whole);
    }

    #[test]
    fn config_defaults_off_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("videos.json");
        assert_eq!(load_config(&p).unwrap(), None);
        assert_eq!(VideoConfig::default(), VideoConfig { include_videos: false, immich_import_videos: false });
        let c = VideoConfig { include_videos: true, immich_import_videos: false };
        save_config(&p, &c).unwrap();
        assert_eq!(load_config(&p).unwrap(), Some(c));
        std::fs::write(&p, b"{}").unwrap();
        assert_eq!(load_config(&p).unwrap(), Some(VideoConfig::default()));
    }
}
