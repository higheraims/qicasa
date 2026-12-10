//! Scan pipeline benchmark — Picasa-model revision.
//!
//! Usage:
//!   bench <library_dir> [--keep]
//!
//! Creates a temp app-data dir (DB + thumbnail cache), runs the full scan
//! pipeline against <library_dir> (READ-ONLY w.r.t. the library), and prints
//! a results table covering:
//!   - stat pass:     wall time + files/sec
//!   - quick pass:    wall time + files/sec
//!   - quality pass:  wall time + files/sec + MB/s (turbojpeg-scaled decode)
//!   - warm rescan:   second stat pass wall time (should be near-instant)
//!   - list_files:    median/p95 latency over the largest folder
//!   - list_folders:  wall time for a single list_folders call
//!
//! Methodology:
//!   To isolate each pass, we run two full scans:
//!   1. First scan on a fresh DB measures the whole pipeline (stat+quick+quality).
//!      We intercept phase transitions via the timing emitter to split wall times.
//!   2. Second scan on the SAME DB (warm) where all files are already ingested.
//!      This measures warm-rescan cost (stat + zero-candidate quick + zero-candidate quality).
//!
//! SAFETY: this binary never writes to <library_dir>.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::env;

use qicasa_core::db::Db;
use qicasa_core::scanner::{self, ScanEmitter};

// ── CLI ───────────────────────────────────────────────────────────────────────

struct Args {
    library_dir: PathBuf,
    keep: bool,
}

fn parse_args() -> Args {
    let mut positional = Vec::new();
    let mut keep = false;

    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--keep" => keep = true,
            other => positional.push(PathBuf::from(other)),
        }
    }

    let library_dir = positional.into_iter().next().unwrap_or_else(|| {
        eprintln!("usage: bench <library_dir> [--keep]");
        std::process::exit(1);
    });

    if !library_dir.exists() {
        eprintln!("error: library_dir does not exist: {}", library_dir.display());
        std::process::exit(1);
    }

    Args { library_dir, keep }
}

// ── Timing emitter ────────────────────────────────────────────────────────────

/// An emitter that records wall times for each scan phase.
/// Phase "stat" starts timing on the first progress event; the next distinct phase
/// marks the boundary.  "quick" and "ingest" are similarly recorded.
#[derive(Clone)]
struct TimingEmitter {
    inner: Arc<Mutex<TimingState>>,
}

struct TimingState {
    stat_start:    Option<Instant>,
    stat_end:      Option<Instant>,
    quick_start:   Option<Instant>,
    quick_end:     Option<Instant>,
    ingest_start:  Option<Instant>,
    ingest_end:    Option<Instant>,
    last_phase:    Option<&'static str>,
}

impl TimingState {
    fn new() -> Self {
        Self {
            stat_start: None, stat_end: None,
            quick_start: None, quick_end: None,
            ingest_start: None, ingest_end: None,
            last_phase: None,
        }
    }
}

impl TimingEmitter {
    fn new() -> Self {
        Self { inner: Arc::new(Mutex::new(TimingState::new())) }
    }

    fn snapshot(&self) -> TimingState {
        let s = self.inner.lock().unwrap();
        TimingState {
            stat_start:   s.stat_start,
            stat_end:     s.stat_end,
            quick_start:  s.quick_start,
            quick_end:    s.quick_end,
            ingest_start: s.ingest_start,
            ingest_end:   s.ingest_end,
            last_phase:   s.last_phase,
        }
    }
}

impl ScanEmitter for TimingEmitter {
    fn emit_progress(&self, _root_id: i64, phase: &'static str, done: usize, total: usize) {
        let now = Instant::now();
        let mut s = self.inner.lock().unwrap();

        if s.last_phase != Some(phase) {
            // Transition: mark end of previous phase, start of this one.
            if let Some(prev) = s.last_phase {
                match prev {
                    "stat"   => s.stat_end   = Some(now),
                    "quick"  => s.quick_end  = Some(now),
                    "ingest" => s.ingest_end = Some(now),
                    _ => {}
                }
            }
            match phase {
                "stat"   => { if s.stat_start.is_none()   { s.stat_start   = Some(now); } }
                "quick"  => { if s.quick_start.is_none()  { s.quick_start  = Some(now); } }
                "ingest" if s.ingest_start.is_none() => { s.ingest_start = Some(now); }
                _ => {}
            }
            s.last_phase = Some(phase);
        }

        // Mark "done" (final event) for this phase.
        if done == total && total > 0 {
            match phase {
                "stat"   => s.stat_end   = Some(now),
                "quick"  => s.quick_end  = Some(now),
                "ingest" => s.ingest_end = Some(now),
                _ => {}
            }
        }
    }

    fn emit_folder_changed(&self, _folder_id: i64) {}
}

// ── Stat helpers ──────────────────────────────────────────────────────────────

/// Collect all files under `dir` recursively (non-hidden, media extensions only).
fn count_media_files(dir: &Path) -> usize {
    use walkdir::WalkDir;
    let supported: &[&str] = &[
        "jpg","jpeg","png","gif","webp","tif","tiff","bmp",
        "heic","heif","raw","cr2","nef","arw","dng","orf","sr2","rw2","pef",
        "mp4","mov","avi","mkv","m4v",
    ];
    WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .flatten()
        .filter(|e| {
            if e.file_type().is_dir() { return false; }
            let name = e.file_name().to_string_lossy();
            if name.starts_with('.') { return false; }
            let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            supported.contains(&ext.as_str())
        })
        .count()
}

/// Return total size (bytes) of all media files.
fn total_media_bytes(dir: &Path) -> u64 {
    use walkdir::WalkDir;
    let supported: &[&str] = &[
        "jpg","jpeg","png","gif","webp","tif","tiff","bmp",
        "heic","heif","raw","cr2","nef","arw","dng","orf","sr2","rw2","pef",
        "mp4","mov","avi","mkv","m4v",
    ];
    WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .flatten()
        .filter(|e| {
            if e.file_type().is_dir() { return false; }
            let name = e.file_name().to_string_lossy();
            if name.starts_with('.') { return false; }
            let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            supported.contains(&ext.as_str())
        })
        .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
        .sum()
}

/// Compute median and p95 from a sorted Vec<Duration>.
fn percentiles(mut samples: Vec<Duration>) -> (Duration, Duration) {
    if samples.is_empty() {
        return (Duration::ZERO, Duration::ZERO);
    }
    samples.sort_unstable();
    let median = samples[samples.len() / 2];
    let p95 = samples[(samples.len() as f64 * 0.95) as usize];
    (median, p95)
}

fn dur_or(opt_start: Option<Instant>, opt_end: Option<Instant>, fallback: Duration) -> Duration {
    match (opt_start, opt_end) {
        (Some(s), Some(e)) => e.duration_since(s),
        _ => fallback,
    }
}

// ── Main ──────────────────────────────────────────────────────────────────────

fn main() {
    let args = parse_args();

    // ── Setup temp directories ────────────────────────────────────────────────
    let tmp_root = std::env::temp_dir().join(format!(
        "qicasa-bench-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    ));
    let db_dir = tmp_root.join("data").join("cache");
    let cache_dir = tmp_root.join("cache");

    std::fs::create_dir_all(&db_dir).expect("create db dir");
    std::fs::create_dir_all(&cache_dir).expect("create cache dir");

    let db_path = db_dir.join("library.db");

    eprintln!("[bench] temp dir: {}", tmp_root.display());
    eprintln!("[bench] library:  {}", args.library_dir.display());

    // ── Count media files ─────────────────────────────────────────────────────
    eprint!("[bench] counting media files...");
    let t_count = Instant::now();
    let file_count = count_media_files(&args.library_dir);
    let total_bytes = total_media_bytes(&args.library_dir);
    eprintln!(
        " {} files, {:.1} MB ({:.1}ms)",
        file_count,
        total_bytes as f64 / 1_048_576.0,
        t_count.elapsed().as_secs_f32() * 1000.0
    );

    if file_count == 0 {
        eprintln!("[bench] no media files found — aborting");
        std::process::exit(1);
    }

    // ── Open DB + register root ───────────────────────────────────────────────
    let db = Db::open(&db_path).expect("open db");

    let marker = std::fs::read_dir(&args.library_dir)
        .ok()
        .and_then(|mut rd| rd.next())
        .and_then(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned());

    let root_id = db.add_root(&args.library_dir, marker).expect("add_root");

    // ── Full pipeline (stat + quick + quality) on fresh DB ───────────────────
    eprintln!("[bench] running full pipeline (stat + quick + quality)...");
    let timing_emitter = TimingEmitter::new();
    let t_full_start = Instant::now();
    scanner::run_scan(
        db.clone(),
        timing_emitter.clone(),
        root_id,
        args.library_dir.clone(),
        cache_dir.clone(),
        None, // no queue slot for bench
        None, // no scan lock — bench runs scans sequentially anyway
        std::collections::HashSet::new(), // nothing ignored
    );
    let full_duration = t_full_start.elapsed();
    eprintln!("[bench] full pipeline complete in {:.2}s", full_duration.as_secs_f32());

    let ts = timing_emitter.snapshot();

    // If timing events weren't fired (e.g. 0 quick candidates), fall back.
    let stat_duration   = dur_or(ts.stat_start,   ts.stat_end,   Duration::ZERO);
    let quick_duration  = dur_or(ts.quick_start,  ts.quick_end,  Duration::ZERO);

    // Scans no longer auto-run the quality pass, so the bench drives it explicitly
    // over every unhashed file — the "pre-generate everything" maintenance path.
    // This is also what keeps the quality f/s metric comparable with earlier
    // baselines.
    eprintln!("[bench] running explicit full quality pass (all unhashed files)...");
    let candidates = db.list_files_needing_ingest(root_id).expect("candidates");
    let quality_total = candidates.len();
    let t_quality = Instant::now();
    if !candidates.is_empty() {
        let q = scanner::IngestQueue::new(candidates);
        q.close();
        scanner::run_ingest_pass(
            db.clone(),
            scanner::NoopEmitter,
            root_id,
            cache_dir.clone(),
            Some(q),
            std::collections::HashSet::new(),
        );
    }
    let quality_duration = t_quality.elapsed();
    eprintln!(
        "[bench] quality pass: {} files in {:.2}s",
        quality_total,
        quality_duration.as_secs_f32()
    );

    // ── Warm rescan ───────────────────────────────────────────────────────────
    eprintln!("[bench] timing warm rescan (unchanged tree, all files fully ingested)...");
    let t_warm = Instant::now();
    scanner::run_scan(
        db.clone(),
        scanner::NoopEmitter,
        root_id,
        args.library_dir.clone(),
        cache_dir.clone(),
        None, // no queue slot
        None, // no scan lock
        std::collections::HashSet::new(), // nothing ignored
    );
    let warm_duration = t_warm.elapsed();
    eprintln!("[bench] warm rescan: {:.3}s", warm_duration.as_secs_f32());

    // ── list_folders latency ──────────────────────────────────────────────────
    eprintln!("[bench] measuring list_folders latency...");
    let mut lf_samples = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let folders = db.list_folders().expect("list_folders");
        lf_samples.push(t0.elapsed());
        let _ = folders;
    }
    let (lf_median, lf_p95) = percentiles(lf_samples);

    // ── list_files latency over largest folder ────────────────────────────────
    eprintln!("[bench] measuring list_files latency on largest folder...");
    let folders = db.list_folders().expect("list_folders");
    let largest_folder_id = if folders.is_empty() {
        None
    } else {
        let mut best_id = folders[0].id;
        let mut best_count = 0usize;
        for f in &folders {
            let count = db.list_files(f.id).map(|v| v.len()).unwrap_or(0);
            if count > best_count {
                best_count = count;
                best_id = f.id;
            }
        }
        eprintln!("[bench] largest folder: id={} with {} files", best_id, best_count);
        Some(best_id)
    };

    let (lfiles_median, lfiles_p95) = if let Some(fid) = largest_folder_id {
        let mut samples = Vec::with_capacity(20);
        for _ in 0..20 {
            let t0 = Instant::now();
            let files = db.list_files(fid).expect("list_files");
            samples.push(t0.elapsed());
            let _ = files;
        }
        percentiles(samples)
    } else {
        (Duration::ZERO, Duration::ZERO)
    };

    // ── Compute per-pass rates ────────────────────────────────────────────────
    let stat_fps   = file_count as f64 / stat_duration.as_secs_f64().max(0.001);
    let quick_fps  = file_count as f64 / quick_duration.as_secs_f64().max(0.001);
    let quality_fps = file_count as f64 / quality_duration.as_secs_f64().max(0.001);
    let quality_mbs = (total_bytes as f64 / 1_048_576.0)
        / quality_duration.as_secs_f64().max(0.001);

    // ── Print results table ───────────────────────────────────────────────────
    println!();
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║  qicasa Picasa-model benchmark — {:<32} ║", args.library_dir.display());
    println!("╠══════════════════════════════════════════════════════════════════╣");
    println!(
        "║  Library           {:>8} files   {:>8.1} MB                 ║",
        file_count,
        total_bytes as f64 / 1_048_576.0
    );
    println!("╠══════════════════════════════════════════════════════════════════╣");
    println!(
        "║  Stat pass         {:>8.2}s      {:>10.0} files/s               ║",
        stat_duration.as_secs_f64(),
        stat_fps,
    );
    println!(
        "║  Quick pass        {:>8.2}s      {:>10.0} files/s  (target≥500) ║",
        quick_duration.as_secs_f64(),
        quick_fps,
    );
    println!(
        "║  Quality pass      {:>8.2}s      {:>10.0} files/s  {:>6.1} MB/s  ║",
        quality_duration.as_secs_f64(),
        quality_fps,
        quality_mbs,
    );
    println!(
        "║  Warm rescan       {:>8.3}s                                     ║",
        warm_duration.as_secs_f64()
    );
    println!("╠══════════════════════════════════════════════════════════════════╣");
    println!(
        "║  list_folders      {:>8.3}ms (median)  {:>7.3}ms (p95)          ║",
        lf_median.as_secs_f64() * 1000.0,
        lf_p95.as_secs_f64() * 1000.0,
    );
    println!(
        "║  list_files(max)   {:>8.3}ms (median)  {:>7.3}ms (p95)          ║",
        lfiles_median.as_secs_f64() * 1000.0,
        lfiles_p95.as_secs_f64() * 1000.0,
    );
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();
    println!("Pass notes:");
    println!("  Stat:    walk tree + upsert rows (name/size/mtime/kind); no file content read.");
    println!("  Quick:   128 KiB prefix read per file; EXIF parse + embedded thumb extraction.");
    println!("  Quality: full file read; SHA-1 + turbojpeg DCT-scaled decode + Lanczos3 resize.");
    println!("  Warm:    rescan of unchanged tree; all passes have zero-candidate fast exits.");
    println!("  Timings derived from scan-progress phase transitions (stat→quick→ingest).");
    println!();

    // ── Cleanup ───────────────────────────────────────────────────────────────
    if args.keep {
        println!("Temp dir kept at: {}", tmp_root.display());
    } else {
        let _ = std::fs::remove_dir_all(&tmp_root);
        eprintln!("[bench] temp dir cleaned up");
    }
}
