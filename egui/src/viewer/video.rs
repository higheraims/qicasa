//! Playing a video in the viewer and the slideshow.
//!
//! Core's `playback` streams decoded frames and audio samples from ffmpeg. This side
//! plays the samples through one app-wide audio output and shows each frame when the
//! audio clock reaches it, so the picture follows the sound. A clip with no audio, or a
//! machine with no output device, runs on the wall clock instead.
//!
//! A seek stops both streams and starts them again at the new time; there is no
//! scrubbing through decoded frames.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Rect, Sense, Stroke, Vec2};
use qicasa_core::playback::{fit, play_fps, AudioSamples, Frame, Next, VideoFrames};
use qicasa_core::video::{self, Probe};

// ── The audio output ────────────────────────────────────────────────────────

/// What the output callback plays from, shared with the player feeding it.
struct Feed {
    /// Which stream the samples belong to. A seek or a new video takes a new one, and
    /// samples sent for an older one are dropped.
    generation: u64,
    samples: VecDeque<f32>,
    paused: bool,
    muted: bool,
}

/// The app's one audio output: a cpal stream opened on first use and kept on a thread
/// of its own (a stream cannot move between threads on every platform).
struct Output {
    feed: Mutex<Feed>,
    /// Audio frames played for the current generation: the clock.
    played: AtomicU64,
    rate: u32,
    channels: u16,
}

impl Output {
    /// The output, opened once. `None` when there is no device or it cannot be opened;
    /// videos then play silent on the wall clock.
    fn get() -> Option<Arc<Output>> {
        static OUTPUT: OnceLock<Option<Arc<Output>>> = OnceLock::new();
        OUTPUT.get_or_init(open_output).clone()
    }

    /// Start a new stream of samples: clear what is queued and reset the clock.
    fn begin(&self, generation: u64) {
        let mut feed = self.feed.lock().unwrap();
        feed.generation = generation;
        feed.samples.clear();
        feed.paused = true;
        self.played.store(0, Ordering::Relaxed);
    }

    fn set_paused(&self, generation: u64, paused: bool) {
        let mut feed = self.feed.lock().unwrap();
        if feed.generation == generation {
            feed.paused = paused;
        }
    }

    fn set_muted(&self, muted: bool) {
        self.feed.lock().unwrap().muted = muted;
    }

    /// Samples queued for `generation`, or `None` once another stream has taken over.
    fn queued(&self, generation: u64) -> Option<usize> {
        let feed = self.feed.lock().unwrap();
        (feed.generation == generation).then_some(feed.samples.len())
    }
}

fn open_output() -> Option<Arc<Output>> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("audio-out".into())
        .spawn(move || match build_stream() {
            Ok((stream, output)) => {
                let _ = tx.send(Some(output));
                // The stream plays for as long as it exists: keep it for the life of the app.
                let _keep = stream;
                loop {
                    std::thread::park();
                }
            }
            Err(e) => {
                eprintln!("[video] no audio output, videos play silent: {e}");
                let _ = tx.send(None);
            }
        })
        .ok()?;
    rx.recv().ok().flatten()
}

fn build_stream() -> Result<(cpal::Stream, Arc<Output>), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no output device")?;
    let config = device.default_output_config().map_err(|e| e.to_string())?;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();
    let output = Arc::new(Output {
        feed: Mutex::new(Feed { generation: 0, samples: VecDeque::new(), paused: true, muted: false }),
        played: AtomicU64::new(0),
        rate: config.sample_rate,
        channels: config.channels,
    });
    let stream = match format {
        cpal::SampleFormat::F32 => build::<f32>(&device, &config, &output),
        cpal::SampleFormat::I16 => build::<i16>(&device, &config, &output),
        cpal::SampleFormat::I32 => build::<i32>(&device, &config, &output),
        cpal::SampleFormat::U16 => build::<u16>(&device, &config, &output),
        other => return Err(format!("unsupported sample format {other}")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, output))
}

fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(device: &cpal::Device, config: &cpal::StreamConfig, output: &Arc<Output>) -> Result<cpal::Stream, String> {
    use cpal::traits::DeviceTrait;
    let out = Arc::clone(output);
    let channels = config.channels as usize;
    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let silence = T::from_sample(0.0f32);
                // Never wait in the audio callback: if the player holds the lock, play silence.
                let Ok(mut feed) = out.feed.try_lock() else {
                    data.fill(silence);
                    return;
                };
                if feed.paused {
                    data.fill(silence);
                    return;
                }
                let n = data.len().min(feed.samples.len());
                let n = n - n % channels;
                let muted = feed.muted;
                for (slot, s) in data.iter_mut().zip(feed.samples.drain(..n)) {
                    *slot = T::from_sample(if muted { 0.0 } else { s });
                }
                data[n..].fill(silence);
                // Only samples actually played move the clock, so an underrun holds the picture.
                out.played.fetch_add((n / channels) as u64, Ordering::Relaxed);
            },
            |e| eprintln!("[video] audio output: {e}"),
            None,
        )
        .map_err(|e| e.to_string())
}

/// Moves decoded samples from ffmpeg into the output's queue, about half a second ahead,
/// until the stream ends or another generation takes over. `done` is set when it stops.
fn feed_audio(output: Arc<Output>, samples: AudioSamples, generation: u64, done: Arc<AtomicBool>) {
    let cap = output.rate as usize * output.channels as usize / 2;
    loop {
        match output.queued(generation) {
            None => break,
            Some(len) if len >= cap => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Some(_) => {}
        }
        match samples.next() {
            Next::Ready(chunk) => {
                let mut feed = output.feed.lock().unwrap();
                if feed.generation != generation {
                    break;
                }
                feed.samples.extend(chunk);
            }
            Next::Waiting => std::thread::sleep(Duration::from_millis(5)),
            Next::Ended => break,
        }
    }
    done.store(true, Ordering::Relaxed);
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

// ── The player ──────────────────────────────────────────────────────────────

/// What the open thread found: the file and its probe.
struct Opened {
    path: PathBuf,
    probe: Probe,
}

enum State {
    Opening(Receiver<Result<Opened, String>>),
    Ready(Box<Playing>),
    Failed(String),
}

/// One stream of the video from `base_ms` on.
struct Playing {
    path: PathBuf,
    duration_ms: Option<i64>,
    size: (u32, u32),
    fps: f64,
    has_audio: bool,
    frames: Option<VideoFrames>,
    pending: Option<Frame>,
    video_done: bool,
    output: Option<Arc<Output>>,
    generation: u64,
    audio_done: Arc<AtomicBool>,
    /// Where this stream started.
    base_ms: i64,
    /// The wall clock: time played before the last resume, and when it resumed.
    wall_played: Duration,
    wall_since: Option<Instant>,
    /// The audio ran out before the picture: carry on from here on the wall clock.
    audio_ended_at: Option<(i64, Instant)>,
}

impl Playing {
    fn uses_audio(&self) -> bool {
        self.has_audio && self.output.is_some()
    }

    /// The playback position, in ms from the start of the video.
    fn clock(&mut self) -> i64 {
        if self.uses_audio() {
            if let Some((at, since)) = self.audio_ended_at {
                return at + if self.wall_since.is_some() { since.elapsed().as_millis() as i64 } else { 0 };
            }
            let output = self.output.as_ref().expect("uses_audio");
            let played = output.played.load(Ordering::Relaxed);
            let at = self.base_ms + (played as f64 * 1000.0 / output.rate as f64) as i64;
            let drained = output.queued(self.generation).is_none_or(|n| n == 0);
            if self.audio_done.load(Ordering::Relaxed) && drained && !self.video_done {
                self.audio_ended_at = Some((at, Instant::now()));
            }
            at
        } else {
            let running = self.wall_since.map_or(Duration::ZERO, |s| s.elapsed());
            self.base_ms + (self.wall_played + running).as_millis() as i64
        }
    }

    fn audio_finished(&self) -> bool {
        !self.uses_audio() || (self.audio_done.load(Ordering::Relaxed) && self.output.as_ref().and_then(|o| o.queued(self.generation)).is_none_or(|n| n == 0))
    }
}

pub struct Player {
    pub id: i64,
    state: State,
    texture: Option<egui::TextureHandle>,
    /// The time of the frame on screen.
    position_ms: i64,
    playing: bool,
    ended: bool,
    muted: bool,
    /// Where the pointer is dragging the seek bar to, as a fraction.
    scrub: Option<f32>,
}

impl Player {
    /// Start opening `path` for file `id`; it plays once it is open if `play`.
    pub fn open(id: i64, path: PathBuf, play: bool) -> Player {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = video::probe(&path).map(|probe| Opened { path, probe }).map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
        Player { id, state: State::Opening(rx), texture: None, position_ms: 0, playing: play, ended: false, muted: false, scrub: None }
    }

    fn start(&mut self, opened: Opened, max: (u32, u32), at_ms: i64) {
        let p = &opened.probe;
        let size = fit(p.width.unwrap_or(1280) as u32, p.height.unwrap_or(720) as u32, max.0, max.1);
        let mut playing = Box::new(Playing {
            path: opened.path,
            duration_ms: p.duration_ms,
            size,
            fps: play_fps(p.fps),
            has_audio: p.has_audio,
            frames: None,
            pending: None,
            video_done: false,
            output: if p.has_audio { Output::get() } else { None },
            generation: 0,
            audio_done: Arc::new(AtomicBool::new(true)),
            base_ms: 0,
            wall_played: Duration::ZERO,
            wall_since: None,
            audio_ended_at: None,
        });
        match restart(&mut playing, at_ms) {
            Ok(()) => {
                self.state = State::Ready(playing);
                self.set_running(self.playing);
            }
            Err(e) => self.state = State::Failed(e),
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    pub fn error(&self) -> Option<&str> {
        match &self.state {
            State::Failed(e) => Some(e),
            _ => None,
        }
    }

    /// One line for the smoke script's `log` step.
    pub fn summary(&self) -> String {
        let state = match &self.state {
            State::Opening(_) => "opening",
            State::Ready(_) => "ready",
            State::Failed(_) => "failed",
        };
        format!("video={}:{state} at={} playing={} ended={} picture={}", self.id, self.position_ms, self.playing, self.ended, self.texture.is_some())
    }

    pub fn duration_ms(&self) -> Option<i64> {
        match &self.state {
            State::Ready(p) => p.duration_ms,
            _ => None,
        }
    }

    /// The decoded size, for laying the picture out.
    pub fn frame_size(&self) -> Option<Vec2> {
        self.texture.as_ref().map(|t| t.size_vec2())
    }

    pub fn texture(&self) -> Option<&egui::TextureHandle> {
        self.texture.as_ref()
    }

    pub fn set_playing(&mut self, play: bool) {
        if play && self.ended {
            // Play at the end starts again from the beginning.
            self.seek(0);
        }
        self.playing = play;
        self.set_running(play);
    }

    pub fn toggle(&mut self) {
        self.set_playing(!self.playing);
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(o) = Output::get() {
            o.set_muted(self.muted);
        }
    }

    fn set_running(&mut self, run: bool) {
        let State::Ready(p) = &mut self.state else { return };
        if let Some(o) = &p.output {
            o.set_paused(p.generation, !run);
        }
        match (run, p.wall_since) {
            (true, None) => p.wall_since = Some(Instant::now()),
            (false, Some(since)) => {
                p.wall_played += since.elapsed();
                p.wall_since = None;
                if let Some((at, s)) = p.audio_ended_at {
                    p.audio_ended_at = Some((at + s.elapsed().as_millis() as i64, Instant::now()));
                }
            }
            _ => {}
        }
    }

    /// Jump to `ms`, keeping the play or pause state.
    pub fn seek(&mut self, ms: i64) {
        let State::Ready(p) = &mut self.state else { return };
        let ms = ms.clamp(0, p.duration_ms.unwrap_or(i64::MAX).max(0));
        self.ended = false;
        self.position_ms = ms;
        if let Err(e) = restart(p, ms) {
            self.state = State::Failed(e);
            return;
        }
        let run = self.playing;
        self.set_running(run);
    }

    /// Bring the picture up to the clock. Call once a frame; it asks for the next repaint
    /// while playing.
    pub fn update(&mut self, ctx: &egui::Context, max: (u32, u32)) {
        if let State::Opening(rx) = &self.state {
            match rx.try_recv() {
                Ok(Ok(opened)) => self.start(opened, max, 0),
                Ok(Err(e)) => self.state = State::Failed(e),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(30));
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.state = State::Failed("the video could not be opened".into()),
            }
        }
        let State::Ready(p) = &mut self.state else { return };
        let now = p.clock();
        let have_picture = self.texture.is_some();
        let mut latest = None;
        loop {
            if p.pending.is_none() {
                match p.frames.as_ref().map_or(Next::Ended, |f| f.next()) {
                    Next::Ready(f) => p.pending = Some(f),
                    Next::Waiting => break,
                    Next::Ended => {
                        p.video_done = true;
                        break;
                    }
                }
            }
            // Show a frame once its time has come; with nothing on screen yet, show the
            // first one at once, so a paused video is not a black box.
            let due = p.pending.as_ref().is_some_and(|f| f.pts_ms <= now || (!have_picture && latest.is_none()));
            if !due {
                break;
            }
            latest = p.pending.take();
        }
        let finished = p.video_done && p.pending.is_none() && p.audio_finished();
        let next_pts = p.pending.as_ref().map(|f| f.pts_ms);
        if let Some(f) = latest {
            self.position_ms = f.pts_ms;
            let image = egui::ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.rgba);
            match &mut self.texture {
                Some(t) => t.set(image, egui::TextureOptions::LINEAR),
                None => self.texture = Some(ctx.load_texture("video-frame", image, egui::TextureOptions::LINEAR)),
            }
        }
        if finished && !self.ended {
            self.ended = true;
            self.playing = false;
            self.set_running(false);
        }
        if self.playing {
            let wait = next_pts.map_or(10, |pts| (pts - now).clamp(1, 16)) as u64;
            ctx.request_repaint_after(Duration::from_millis(wait));
        }
    }

    /// The seek bar and buttons along the bottom of `area`. Returns true when the pointer
    /// is over them, so a click there is not taken for a click on the picture.
    pub fn controls(&mut self, ui: &mut egui::Ui, area: Rect) -> bool {
        let Some(duration) = self.duration_ms().filter(|d| *d > 0) else { return false };
        let bar = Rect::from_min_max(egui::pos2(area.left() + 24.0, area.bottom() - 56.0), egui::pos2(area.right() - 24.0, area.bottom() - 16.0));
        let painter = ui.painter_at(area);
        painter.rect_filled(bar, CornerRadius::same(8), Color32::from_rgba_unmultiplied(30, 30, 30, 210));
        let mut hovered = ui.rect_contains_pointer(bar);

        // Play / pause.
        let button = Rect::from_center_size(egui::pos2(bar.left() + 22.0, bar.center().y), Vec2::splat(28.0));
        let resp = ui.interact(button, ui.scope_id().with("video_play"), Sense::click());
        if resp.hovered() {
            painter.rect_filled(button, CornerRadius::same(6), Color32::from_white_alpha(24));
        }
        if self.playing {
            for dx in [-4.0, 4.0] {
                painter.rect_filled(Rect::from_center_size(button.center() + Vec2::new(dx, 0.0), Vec2::new(4.0, 13.0)), CornerRadius::same(1), Color32::WHITE);
            }
        } else {
            let c = button.center();
            painter.add(egui::Shape::convex_polygon(vec![c + Vec2::new(-4.0, -7.0), c + Vec2::new(7.0, 0.0), c + Vec2::new(-4.0, 7.0)], Color32::WHITE, Stroke::NONE));
        }
        if resp.on_hover_text(if self.playing { "Pause (Space)" } else { "Play (Space)" }).clicked() {
            self.toggle();
        }

        // Mute, at the right end.
        let mute = Rect::from_center_size(egui::pos2(bar.right() - 22.0, bar.center().y), Vec2::splat(28.0));
        let resp = ui.interact(mute, ui.scope_id().with("video_mute"), Sense::click());
        if resp.hovered() {
            painter.rect_filled(mute, CornerRadius::same(6), Color32::from_white_alpha(24));
        }
        paint_speaker(&painter, mute.center(), self.muted);
        if resp.on_hover_text(if self.muted { "Unmute (M)" } else { "Mute (M)" }).clicked() {
            self.toggle_mute();
        }

        // Time, then the seek track between it and the mute button.
        let shown_ms = self.scrub.map_or(self.position_ms, |f| (f as f64 * duration as f64) as i64);
        let text = format!("{} / {}", crate::style::format_duration(shown_ms), crate::style::format_duration(duration));
        let galley = painter.layout_no_wrap(text, FontId::proportional(12.0), Color32::WHITE);
        let text_left = button.right() + 10.0;
        painter.galley(egui::pos2(text_left, bar.center().y - galley.size().y / 2.0), galley.clone(), Color32::WHITE);
        let track = Rect::from_min_max(egui::pos2(text_left + galley.size().x + 14.0, bar.center().y - 8.0), egui::pos2(mute.left() - 12.0, bar.center().y + 8.0));
        if track.width() > 20.0 {
            let resp = ui.interact(track, ui.scope_id().with("video_seek"), Sense::click_and_drag());
            let frac_at = |x: f32| ((x - track.left()) / track.width()).clamp(0.0, 1.0);
            if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.dragged() || resp.is_pointer_button_down_on()) {
                self.scrub = Some(frac_at(p.x));
            }
            if resp.drag_stopped() || resp.clicked() {
                if let Some(f) = self.scrub.take().or_else(|| resp.interact_pointer_pos().map(|p| frac_at(p.x))) {
                    self.seek((f as f64 * duration as f64) as i64);
                }
            }
            let frac = self.scrub.unwrap_or((self.position_ms as f64 / duration as f64).clamp(0.0, 1.0) as f32);
            let line = Rect::from_min_max(egui::pos2(track.left(), track.center().y - 2.0), egui::pos2(track.right(), track.center().y + 2.0));
            painter.rect_filled(line, CornerRadius::same(2), Color32::from_white_alpha(60));
            painter.rect_filled(Rect::from_min_max(line.min, egui::pos2(line.left() + line.width() * frac, line.bottom())), CornerRadius::same(2), crate::style::ACCENT_LIGHT);
            painter.circle_filled(egui::pos2(track.left() + track.width() * frac, track.center().y), if resp.hovered() || self.scrub.is_some() { 7.0 } else { 5.0 }, Color32::WHITE);
            hovered |= resp.hovered();
        }
        hovered
    }

    /// The message and the dim frame shown while the video opens or when it cannot play.
    pub fn status_text(&self) -> Option<String> {
        match &self.state {
            State::Opening(_) => None,
            State::Failed(e) => Some(format!("This video cannot be played.\n{e}")),
            State::Ready(_) if self.texture.is_none() && self.ended => Some("This video has no picture qicasa can decode.".to_owned()),
            State::Ready(_) => None,
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Silence anything still queued; dropping the streams stops ffmpeg.
        if let State::Ready(p) = &self.state {
            if let Some(o) = &p.output {
                if o.queued(p.generation).is_some() {
                    o.begin(GENERATION.fetch_add(1, Ordering::Relaxed));
                }
            }
        }
    }
}

/// Stop the streams of `p` and start new ones at `at_ms`, paused.
fn restart(p: &mut Playing, at_ms: i64) -> Result<(), String> {
    p.frames = None;
    p.pending = None;
    p.video_done = false;
    p.base_ms = at_ms;
    p.wall_played = Duration::ZERO;
    p.wall_since = None;
    p.audio_ended_at = None;
    p.generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    p.frames = Some(VideoFrames::start(&p.path, at_ms, p.size.0, p.size.1, p.fps).map_err(|e| e.to_string())?);
    p.audio_done = Arc::new(AtomicBool::new(true));
    if let (true, Some(output)) = (p.has_audio, p.output.clone()) {
        output.begin(p.generation);
        match AudioSamples::start(&p.path, at_ms, output.rate, output.channels) {
            Ok(samples) => {
                let done = Arc::new(AtomicBool::new(false));
                p.audio_done = Arc::clone(&done);
                let generation = p.generation;
                std::thread::Builder::new().name("audio-feed".into()).spawn(move || feed_audio(output, samples, generation, done)).map_err(|e| e.to_string())?;
            }
            Err(e) => {
                eprintln!("[video] no sound for {}: {e}", p.path.display());
                p.has_audio = false;
            }
        }
    }
    Ok(())
}

/// A speaker, with a slash when muted.
fn paint_speaker(painter: &egui::Painter, c: egui::Pos2, muted: bool) {
    let body = vec![c + Vec2::new(-7.0, -3.0), c + Vec2::new(-3.0, -3.0), c + Vec2::new(2.0, -8.0), c + Vec2::new(2.0, 8.0), c + Vec2::new(-3.0, 3.0), c + Vec2::new(-7.0, 3.0)];
    painter.add(egui::Shape::convex_polygon(body, Color32::WHITE, Stroke::NONE));
    let stroke = Stroke::new(1.6, Color32::WHITE);
    if muted {
        painter.line_segment([c + Vec2::new(5.0, -4.0), c + Vec2::new(11.0, 4.0)], stroke);
        painter.line_segment([c + Vec2::new(11.0, -4.0), c + Vec2::new(5.0, 4.0)], stroke);
    } else {
        painter.add(egui::Shape::Path(egui::epaint::PathShape::line((0..=8).map(|i| {
            let a = (i as f32 / 8.0 - 0.5) * 1.6;
            c + Vec2::new(4.0 + 5.0 * a.cos(), 5.0 * a.sin())
        }).collect(), stroke)));
    }
}

/// A message centred in `area`, over the dark frame a video without a picture gets.
pub fn paint_status(painter: &egui::Painter, area: Rect, text: &str) {
    painter.text(area.center(), Align2::CENTER_CENTER, text, FontId::proportional(14.0), crate::style::TEXT_DIM);
}
