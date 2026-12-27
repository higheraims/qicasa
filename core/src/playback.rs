//! Streaming a video for playback: decoded frames and audio samples from two
//! `ffmpeg` processes started at the same point in the file.
//!
//! The video comes out as RGBA at a constant frame rate, so frame `n` belongs
//! at `start + n / fps` without any timestamps passed along. The audio comes
//! out as interleaved 32-bit float samples at the rate and channel count the
//! caller's output device wants, so nothing downstream resamples.
//!
//! Both are read on a thread into a small bounded channel. When the player
//! falls behind, the channel fills, the thread blocks, the pipe fills and
//! ffmpeg waits: decoding runs only as far ahead as playback needs. Dropping
//! a stream kills its process, which is also how a seek works: drop both and
//! start again at the new time.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, TryRecvError};

use crate::video::{tool, ToolError};

/// One decoded picture.
pub struct Frame {
    /// When it should be on screen, in ms from the start of the video.
    pub pts_ms: i64,
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, RGBA.
    pub rgba: Vec<u8>,
}

/// What a stream has to give right now.
pub enum Next<T> {
    Ready(T),
    /// Nothing decoded yet; ask again later.
    Waiting,
    /// The stream ended: the end of the file, or ffmpeg failed.
    Ended,
}

fn next<T>(rx: &Receiver<T>) -> Next<T> {
    match rx.try_recv() {
        Ok(v) => Next::Ready(v),
        Err(TryRecvError::Empty) => Next::Waiting,
        Err(TryRecvError::Disconnected) => Next::Ended,
    }
}

/// `w` x `h` fitted inside `max_w` x `max_h` without enlarging, rounded to
/// even numbers (the scaler and most pixel formats want them).
pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let (w, h) = (w.max(2), h.max(2));
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

/// Frames per second the player is fed: the file's own rate up to 60, or 30
/// when the probe gave none.
pub fn play_fps(probed: Option<f64>) -> f64 {
    probed.filter(|f| *f >= 1.0).map_or(30.0, |f| f.min(60.0))
}

fn seek_args(cmd: &mut std::process::Command, start_ms: i64) {
    if start_ms > 0 {
        cmd.args(["-ss", &format!("{:.3}", start_ms as f64 / 1000.0)]);
    }
}

fn spawn(name: &'static str, mut cmd: std::process::Command) -> Result<Child, ToolError> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ToolError::Missing(name),
        _ => ToolError::Failed(format!("starting {name}: {e}")),
    })
}

/// A running ffmpeg killed when its stream is dropped.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Decoded frames of one video from `start_ms` on.
pub struct VideoFrames {
    rx: Receiver<Frame>,
    _process: Process,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// Frames decoded ahead of the one on screen.
const FRAMES_AHEAD: usize = 6;

impl VideoFrames {
    /// Start decoding `path` at `start_ms`, scaled to exactly `width` x
    /// `height` (see `fit`) at `fps` frames a second. ffmpeg turns a rotated
    /// phone video upright on its own.
    pub fn start(path: &Path, start_ms: i64, width: u32, height: u32, fps: f64) -> Result<VideoFrames, ToolError> {
        let mut cmd = tool("ffmpeg");
        cmd.args(["-v", "error", "-nostdin"]);
        seek_args(&mut cmd, start_ms);
        cmd.arg("-i").arg(path).args([
            "-map", "0:v:0", "-an", "-sn",
            "-vf", &format!("scale={width}:{height}:flags=bilinear"),
            "-r", &format!("{fps:.6}"),
            "-pix_fmt", "rgba", "-f", "rawvideo", "-",
        ]);
        let mut child = spawn("ffmpeg", cmd)?;
        let mut stdout = child.stdout.take().expect("piped");
        let (tx, rx) = sync_channel(FRAMES_AHEAD);
        let size = width as usize * height as usize * 4;
        std::thread::Builder::new()
            .name("video-frames".into())
            .spawn(move || {
                for n in 0u64.. {
                    let mut rgba = vec![0u8; size];
                    if stdout.read_exact(&mut rgba).is_err() {
                        break;
                    }
                    let pts_ms = start_ms + (n as f64 * 1000.0 / fps).round() as i64;
                    if tx.send(Frame { pts_ms, width, height, rgba }).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| ToolError::Failed(format!("starting the frame reader: {e}")))?;
        Ok(VideoFrames { rx, _process: Process(child), width, height, fps })
    }

    pub fn next(&self) -> Next<Frame> {
        next(&self.rx)
    }
}

/// Decoded audio of one video from `start_ms` on: interleaved f32 samples,
/// `channels` to a frame, `rate` frames a second.
pub struct AudioSamples {
    rx: Receiver<Vec<f32>>,
    _process: Process,
    pub rate: u32,
    pub channels: u16,
}

/// Audio frames per chunk sent to the player (about 21 ms at 48 kHz), and
/// how many chunks are decoded ahead.
const CHUNK_FRAMES: usize = 1024;
const CHUNKS_AHEAD: usize = 24;

impl AudioSamples {
    pub fn start(path: &Path, start_ms: i64, rate: u32, channels: u16) -> Result<AudioSamples, ToolError> {
        let mut cmd = tool("ffmpeg");
        cmd.args(["-v", "error", "-nostdin"]);
        seek_args(&mut cmd, start_ms);
        cmd.arg("-i").arg(path).args([
            "-map", "0:a:0", "-vn", "-sn",
            "-ac", &channels.to_string(),
            "-ar", &rate.to_string(),
            "-f", "f32le", "-",
        ]);
        let mut child = spawn("ffmpeg", cmd)?;
        let mut stdout = child.stdout.take().expect("piped");
        let (tx, rx) = sync_channel(CHUNKS_AHEAD);
        let chunk_bytes = CHUNK_FRAMES * channels as usize * 4;
        std::thread::Builder::new()
            .name("video-audio".into())
            .spawn(move || {
                let mut buf = vec![0u8; chunk_bytes];
                loop {
                    // Fill a whole chunk unless the stream ends part way.
                    let mut filled = 0;
                    while filled < buf.len() {
                        match stdout.read(&mut buf[filled..]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => filled += n,
                        }
                    }
                    let whole = filled - filled % 4;
                    if whole > 0 {
                        let samples = buf[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
                        if tx.send(samples).is_err() {
                            break;
                        }
                    }
                    if filled < buf.len() {
                        break;
                    }
                }
            })
            .map_err(|e| ToolError::Failed(format!("starting the audio reader: {e}")))?;
        Ok(AudioSamples { rx, _process: Process(child), rate, channels })
    }

    pub fn next(&self) -> Next<Vec<f32>> {
        next(&self.rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_never_enlarges_and_stays_even() {
        assert_eq!(fit(1920, 1080, 1280, 1280), (1280, 720));
        assert_eq!(fit(1080, 1920, 1000, 800), (450, 800));
        assert_eq!(fit(640, 360, 1920, 1080), (640, 360));
        assert_eq!(fit(641, 361, 320, 320), (320, 180));
        assert_eq!(fit(0, 0, 100, 100), (2, 2));
    }

    #[test]
    fn play_fps_caps_and_defaults() {
        assert_eq!(play_fps(None), 30.0);
        assert_eq!(play_fps(Some(0.0)), 30.0);
        assert_eq!(play_fps(Some(29.97)), 29.97);
        assert_eq!(play_fps(Some(120.0)), 60.0);
    }

    fn drain<T>(mut take: impl FnMut() -> Next<T>) -> Vec<T> {
        let mut out = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            match take() {
                Next::Ready(v) => out.push(v),
                Next::Waiting => std::thread::sleep(std::time::Duration::from_millis(5)),
                Next::Ended => return out,
            }
        }
        panic!("stream did not end");
    }

    /// Runs only where ffmpeg is installed: a one-second clip with a tone,
    /// streamed from the start and from half way.
    #[test]
    fn frames_and_samples_from_real_ffmpeg() {
        if crate::video::tools().ffmpeg.is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mkv");
        let status = tool("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=10:duration=1", "-f", "lavfi", "-i", "sine=frequency=440:duration=1", "-c:v", "ffv1", "-c:a", "flac", "-shortest"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success());

        let video = VideoFrames::start(&clip, 0, 160, 90, 10.0).unwrap();
        let frames = drain(|| video.next());
        assert!((9..=11).contains(&frames.len()), "{} frames", frames.len());
        assert_eq!(frames[1].pts_ms, 100);
        assert!(frames.iter().all(|f| f.rgba.len() == 160 * 90 * 4));

        let video = VideoFrames::start(&clip, 500, 160, 90, 10.0).unwrap();
        let frames = drain(|| video.next());
        assert!((4..=6).contains(&frames.len()), "{} frames from 0.5 s", frames.len());
        assert_eq!(frames[0].pts_ms, 500);

        let audio = AudioSamples::start(&clip, 0, 48_000, 2).unwrap();
        let samples: usize = drain(|| audio.next()).iter().map(Vec::len).sum();
        assert!((90_000..=100_000).contains(&samples), "{samples} samples");

        // A file with no audio stream ends at once rather than hanging.
        let silent = dir.path().join("silent.mkv");
        assert!(tool("ffmpeg").args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=64x64:rate=5:duration=1", "-c:v", "ffv1"]).arg(&silent).status().unwrap().success());
        let audio = AudioSamples::start(&silent, 0, 48_000, 2).unwrap();
        assert!(drain(|| audio.next()).is_empty());
    }
}
