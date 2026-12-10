//! Scripted input for checking the UI without a pointing device
//! (QICASA_EGUI_SMOKE="step;step;..."). Steps run one at a time once the
//! library is listed, each followed by a few idle frames.
//!
//!   click:X,Y[,ctrl|shift]   press and release at a window position
//!   dbl:X,Y                  double click
//!   rclick:X,Y               press and release the secondary button (a context menu)
//!   key:Name[,ctrl|shift|ctrl+shift]  egui key name, e.g. ArrowRight, Space, A
//!   alt                      press and release Alt alone (focuses the menu bar)
//!   keys:Name,N              N key presses of Name in one frame
//!   text:WORDS               type text into the focused box (no ; or ,)
//!   zoom:FACTOR              a pinch or ctrl+wheel zoom at the pointer
//!   drag:X1,Y1,X2,Y2         press at one point, move to the other, release
//!   slide:X1,Y1,X2,Y2,N,F    press at one point, move to the other in N steps F frames
//!                            apart (a slider drag the preview has to keep up with), release
//!   move:X,Y                 move the pointer (for scroll)
//!   scroll:DY                wheel scroll in points (positive scrolls down)
//!   shot:PATH                save a PNG of the window
//!   wait:MS                  do nothing for a while
//!   cmd:Name[,arg]           run a command (AddFolder, FolderManager, Settings, RescanAll, ShowPlaces,
//!                            ImportPicasa[,all|ROOT_ID], ImportXmpFaces[,all|ROOT_ID])
//!   log                      print the app's summary line to stderr
//!   quit                     close the window
//!
//! Coordinates are in egui points from the window's top left.

use eframe::egui::{self, Event, Key, Modifiers, PointerButton};

#[derive(Debug)]
enum Step {
    Click(egui::Pos2, Modifiers, u8),
    RClick(egui::Pos2),
    Key(Key, Modifiers),
    Keys(Key, u32),
    Alt,
    Text(String),
    Zoom(f32),
    Drag(egui::Pos2, egui::Pos2),
    Slide(egui::Pos2, egui::Pos2, u32, u32),
    Move(egui::Pos2),
    Scroll(f32),
    Shot(String),
    Wait(u64),
    Command(String),
    Log,
    Quit,
}

pub struct Smoke {
    steps: Vec<Step>,
    next: usize,
    /// Frames to idle before the next step, and the press waiting for its release.
    idle: u32,
    release: Option<(egui::Pos2, Modifiers, u8)>,
    until: Option<std::time::Instant>,
    /// Event batches still to deliver, one per frame (a drag spans several).
    queue: std::collections::VecDeque<Vec<Event>>,
    /// A `cmd:` step waiting for the app to run it.
    command: Option<String>,
}

/// Open file descriptors and inotify watches of this process, for the leak check
/// (`/proc/self/fd`, `/proc/self/fdinfo`).
#[cfg(target_os = "linux")]
pub fn process_counts() -> String {
    let Ok(dir) = std::fs::read_dir("/proc/self/fd") else { return String::new() };
    let (mut fds, mut instances, mut watches) = (0, 0, 0);
    for entry in dir.flatten() {
        fds += 1;
        let target = std::fs::read_link(entry.path()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        if target.contains("inotify") {
            instances += 1;
            let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", entry.file_name().to_string_lossy())).unwrap_or_default();
            watches += info.lines().filter(|l| l.starts_with("inotify ")).count();
        }
    }
    format!("fds={fds} inotify_instances={instances} inotify_watches={watches}")
}

/// No `/proc` here, so there is nothing to count.
#[cfg(not(target_os = "linux"))]
pub fn process_counts() -> String {
    String::new()
}

fn mods(word: Option<&str>) -> Modifiers {
    let mut m = Modifiers::NONE;
    for part in word.unwrap_or("").split('+') {
        match part {
            "ctrl" => m |= Modifiers::CTRL | Modifiers::COMMAND,
            "shift" => m |= Modifiers::SHIFT,
            "alt" => m |= Modifiers::ALT,
            _ => {}
        }
    }
    m
}

impl Smoke {
    pub fn from_env() -> Option<Smoke> {
        let script = std::env::var("QICASA_EGUI_SMOKE").ok()?;
        let mut steps = Vec::new();
        for raw in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let (verb, arg) = raw.split_once(':').unwrap_or((raw, ""));
            let mut parts = arg.split(',');
            let step = match verb {
                "click" | "dbl" => {
                    let x: f32 = parts.next()?.parse().ok()?;
                    let y: f32 = parts.next()?.parse().ok()?;
                    Step::Click(egui::pos2(x, y), mods(parts.next()), if verb == "dbl" { 2 } else { 1 })
                }
                "rclick" => Step::RClick(egui::pos2(parts.next()?.parse().ok()?, parts.next()?.parse().ok()?)),
                "key" => Step::Key(Key::from_name(parts.next()?)?, mods(parts.next())),
                "keys" => Step::Keys(Key::from_name(parts.next()?)?, parts.next()?.parse().ok()?),
                "alt" => Step::Alt,
                "text" => Step::Text(arg.to_owned()),
                "zoom" => Step::Zoom(parts.next()?.parse().ok()?),
                "drag" => {
                    let mut n = || parts.next()?.parse::<f32>().ok();
                    Step::Drag(egui::pos2(n()?, n()?), egui::pos2(n()?, n()?))
                }
                "slide" => {
                    let mut n = || parts.next()?.parse::<f32>().ok();
                    Step::Slide(egui::pos2(n()?, n()?), egui::pos2(n()?, n()?), n()? as u32, n()? as u32)
                }
                "move" => Step::Move(egui::pos2(parts.next()?.parse().ok()?, parts.next()?.parse().ok()?)),
                "scroll" => Step::Scroll(parts.next()?.parse().ok()?),
                "wait" => Step::Wait(parts.next()?.parse().ok()?),
                "cmd" => Step::Command(arg.to_owned()),
                "shot" => Step::Shot(arg.to_owned()),
                "log" => Step::Log,
                "quit" => Step::Quit,
                other => {
                    eprintln!("[smoke] unknown step {other}");
                    return None;
                }
            };
            steps.push(step);
        }
        Some(Smoke { steps, next: 0, idle: 0, release: None, until: None, queue: Default::default(), command: None })
    }

    /// The command a `cmd:` step asked for, once.
    pub fn take_command(&mut self) -> Option<String> {
        self.command.take()
    }

    /// Feed the next step into this frame's input. `ready` is false until the
    /// library is listed and the first screen is drawn; `summary` describes the app state.
    pub fn drive(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput, ready: bool, summary: impl FnOnce() -> String) {
        if !ready || self.next > self.steps.len() {
            return;
        }
        ctx.request_repaint();
        if let Some(batch) = self.queue.pop_front() {
            raw.events.extend(batch);
            return;
        }
        if let Some((pos, m, clicks)) = self.release.take() {
            raw.events.push(Event::ModifiersChanged(m));
            raw.events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: m });
            if clicks > 1 {
                raw.events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: m });
                raw.events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: m });
            }
            return;
        }
        if let Some(t) = self.until {
            if std::time::Instant::now() < t {
                return;
            }
            self.until = None;
        }
        if self.idle > 0 {
            self.idle -= 1;
            return;
        }
        let Some(step) = self.steps.get(self.next) else {
            self.next += 1;
            return;
        };
        self.next += 1;
        self.idle = 12;
        match step {
            Step::Click(pos, m, clicks) => {
                raw.events.push(Event::ModifiersChanged(*m));
                raw.events.push(Event::PointerMoved(*pos));
                raw.events.push(Event::PointerButton { pos: *pos, button: PointerButton::Primary, pressed: true, modifiers: *m });
                self.release = Some((*pos, *m, *clicks));
            }
            Step::RClick(pos) => {
                let button = |pressed| Event::PointerButton { pos: *pos, button: PointerButton::Secondary, pressed, modifiers: Modifiers::NONE };
                raw.events.push(Event::PointerMoved(*pos));
                raw.events.push(button(true));
                self.queue.push_back(vec![button(false)]);
            }
            Step::Key(key, m) => {
                raw.events.push(Event::ModifiersChanged(*m));
                for pressed in [true, false] {
                    raw.events.push(Event::Key { key: *key, physical_key: Some(*key), pressed, repeat: false, modifiers: *m });
                }
                if m.alt {
                    // egui keeps Alt held until told otherwise; release it so a later lone Alt is a fresh press.
                    self.queue.push_back(vec![Event::ModifiersChanged(Modifiers::NONE)]);
                }
                if *key == Key::Space {
                    raw.events.push(Event::Text(" ".to_owned()));
                }
            }
            Step::Keys(key, n) => {
                for _ in 0..*n {
                    for pressed in [true, false] {
                        raw.events.push(Event::Key { key: *key, physical_key: Some(*key), pressed, repeat: false, modifiers: Modifiers::NONE });
                    }
                }
            }
            Step::Alt => {
                raw.events.push(Event::ModifiersChanged(Modifiers::ALT));
                self.queue.push_back(vec![Event::ModifiersChanged(Modifiers::NONE)]);
            }
            Step::Text(text) => raw.events.push(Event::Text(text.clone())),
            Step::Zoom(f) => raw.events.push(Event::Zoom(*f)),
            Step::Drag(from, to) => {
                let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
                raw.events.push(Event::PointerMoved(*from));
                raw.events.push(button(*from, true));
                let mid = *from + (*to - *from) * 0.5;
                self.queue.push_back(vec![Event::PointerMoved(mid)]);
                self.queue.push_back(vec![Event::PointerMoved(*to)]);
                self.queue.push_back(vec![button(*to, false)]);
            }
            Step::Slide(from, to, n, frames) => {
                let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
                raw.events.push(Event::PointerMoved(*from));
                raw.events.push(button(*from, true));
                for i in 1..=*n {
                    for _ in 1..*frames {
                        self.queue.push_back(Vec::new());
                    }
                    self.queue.push_back(vec![Event::PointerMoved(*from + (*to - *from) * (i as f32 / *n as f32))]);
                }
                self.queue.push_back(vec![button(*to, false)]);
            }
            Step::Move(pos) => raw.events.push(Event::PointerMoved(*pos)),
            Step::Scroll(dy) => {
                raw.events.push(Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -dy), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown, modifiers: Modifiers::NONE });
            }
            Step::Shot(path) => {
                let path = path.clone();
                ctx.request_screenshot(move |image| {
                    let rgba = image::RgbaImage::from_raw(image.width() as u32, image.height() as u32, image.as_raw().to_vec());
                    match rgba.map(|i| i.save(&path)) {
                        Some(Ok(())) => eprintln!("[smoke] saved {path}"),
                        _ => eprintln!("[smoke] could not save {path}"),
                    }
                });
                self.idle = 20;
            }
            Step::Wait(ms) => self.until = Some(std::time::Instant::now() + std::time::Duration::from_millis(*ms)),
            Step::Command(name) => self.command = Some(name.clone()),
            Step::Log => eprintln!("[smoke] ppp={} screen={:?} {}", ctx.pixels_per_point(), ctx.content_rect(), summary()),
            Step::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }
}
