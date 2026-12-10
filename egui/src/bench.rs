//! Scroll benchmark (QICASA_EGUI_BENCH=scroll): scrolls the grid top to
//! bottom once the library is listed and reports frame-time percentiles.

use std::time::Instant;

pub struct Bench {
    speed: f32,
    start: Option<Instant>,
    samples: Vec<f32>,
    /// Wall time between consecutive frames (ms); covers paint and compositor waits that `samples` miss.
    gaps: Vec<f32>,
    last_frame: Option<Instant>,
    /// Slowest `ui` frame and longest gap so far, as (ms, seconds into the run).
    worst_ui: (f32, f32),
    worst_gap: (f32, f32),
    blanks: usize,
    finished: bool,
}

impl Bench {
    pub fn from_env() -> Option<Bench> {
        if std::env::var("QICASA_EGUI_BENCH").ok().as_deref() != Some("scroll") {
            return None;
        }
        let speed = std::env::var("QICASA_EGUI_BENCH_SPEED").ok().and_then(|v| v.parse().ok()).filter(|s: &f32| *s > 0.0).unwrap_or(3.0);
        Some(Bench { speed, start: None, samples: Vec::new(), gaps: Vec::new(), last_frame: None, worst_ui: (0.0, 0.0), worst_gap: (0.0, 0.0), blanks: 0, finished: false })
    }

    pub fn running(&self) -> bool {
        self.start.is_some()
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Count a cell drawn without a thumbnail, once the scroll has started.
    pub fn blank(&mut self) {
        if self.start.is_some() {
            self.blanks += 1;
        }
    }

    /// Advance the scroll by elapsed time. `ready` is true once the library is
    /// fully listed and the layout was built from it, not a stale one. Returns
    /// the scroll offset to apply.
    pub fn step(&mut self, ready: bool, total_h: f32, grid_h: f32) -> Option<f32> {
        if !ready || grid_h <= 0.0 || self.finished {
            return None;
        }
        let start = *self.start.get_or_insert_with(Instant::now);
        let max = (total_h - grid_h).max(0.0);
        let y = start.elapsed().as_secs_f32() * self.speed * grid_h;
        if y >= max {
            self.finished = true;
        }
        Some(y.min(max))
    }

    /// Record one frame: `ms` spent inside `ui`, started at `t0`.
    pub fn record(&mut self, ms: f32, t0: Instant) {
        if self.start.is_none() {
            return;
        }
        let at = self.start.map_or(0.0, |s| s.elapsed().as_secs_f32());
        if ms > self.worst_ui.0 {
            self.worst_ui = (ms, at);
        }
        self.samples.push(ms);
        if let Some(last) = self.last_frame {
            let gap = t0.duration_since(last).as_secs_f32() * 1000.0;
            if gap > self.worst_gap.0 {
                self.worst_gap = (gap, at);
            }
            self.gaps.push(gap);
        }
        self.last_frame = Some(t0);
    }

    pub fn report(&mut self, decoded_total: usize) {
        let b = self;
        let wall = b.start.map_or(0.0, |s| s.elapsed().as_secs_f32());
        b.samples.sort_by(f32::total_cmp);
        let n = b.samples.len();
        let pct = |p: f32| b.samples.get(((n.max(1) - 1) as f32 * p).round() as usize).copied().unwrap_or(0.0);
        let over = b.samples.iter().filter(|&&m| m > 16.7).count();
        b.gaps.sort_by(f32::total_cmp);
        let g = |p: f32| b.gaps.get(((b.gaps.len().max(1) - 1) as f32 * p).round() as usize).copied().unwrap_or(0.0);
        let late = b.gaps.iter().filter(|&&m| m > 25.0).count();
        eprintln!(
            "[egui] scroll bench: {n} frames, ui ms p50 {:.2} p95 {:.2} p99 {:.2} max {:.2}, {over} over 16.7 ms, {wall:.2} s wall, {decoded_total} decoded, {} blank cells drawn ({} screens/s)",
            pct(0.5),
            pct(0.95),
            pct(0.99),
            b.samples.last().copied().unwrap_or(0.0),
            b.blanks,
            b.speed
        );
        eprintln!(
            "[egui] frame gaps ms p50 {:.2} p95 {:.2} p99 {:.2} max {:.2}, {late} over 25 ms; worst ui at {:.1} s, longest gap at {:.1} s",
            g(0.5),
            g(0.95),
            g(0.99),
            b.gaps.last().copied().unwrap_or(0.0),
            b.worst_ui.1,
            b.worst_gap.1
        );
    }
}
