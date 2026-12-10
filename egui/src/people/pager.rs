//! Paged lists for the People page: a row count known up front, rows fetched
//! 50 at a time as they scroll into view, on background threads.
//!
//! A refresh (the people data changed) re-reads the pages already loaded and swaps
//! them in together, so the rows on screen stay put until their replacements are
//! ready instead of blanking.

use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc};

use eframe::egui;

/// Rows per fetch.
pub const PAGE: usize = 50;

pub type Fetch<T> = Arc<dyn Fn(usize, usize) -> Result<Vec<T>, String> + Send + Sync>;

struct Reply<T> {
    gen: u64,
    page: usize,
    rows: Result<Vec<T>, String>,
}

struct Refresh<T> {
    gen: u64,
    waiting: HashSet<usize>,
    got: HashMap<usize, Vec<T>>,
}

pub struct Pager<T: Send + 'static> {
    fetch: Fetch<T>,
    ctx: egui::Context,
    tx: mpsc::Sender<Reply<T>>,
    rx: mpsc::Receiver<Reply<T>>,
    pages: HashMap<usize, Vec<T>>,
    pending: HashSet<usize>,
    /// Pages whose fetch failed; not asked for again until a reset or refresh.
    failed: HashSet<usize>,
    gen: u64,
    refresh: Option<Refresh<T>>,
}

impl<T: Send + 'static> Pager<T> {
    pub fn new(ctx: &egui::Context, fetch: Fetch<T>) -> Self {
        let (tx, rx) = mpsc::channel();
        Pager { fetch, ctx: ctx.clone(), tx, rx, pages: HashMap::new(), pending: HashSet::new(), failed: HashSet::new(), gen: 0, refresh: None }
    }

    /// Forget everything, as a change of list does.
    pub fn reset(&mut self) {
        self.gen += 1;
        self.pages.clear();
        self.pending.clear();
        self.failed.clear();
        self.refresh = None;
    }

    pub fn at(&self, index: usize) -> Option<&T> {
        self.pages.get(&(index / PAGE)).and_then(|p| p.get(index % PAGE))
    }

    /// Remove one loaded row at once, for a decision the user just made. Later rows
    /// on the same page move up; the refresh that follows puts the rest right.
    pub fn remove_at(&mut self, index: usize) {
        if let Some(page) = self.pages.get_mut(&(index / PAGE)) {
            if index % PAGE < page.len() {
                page.remove(index % PAGE);
            }
        }
    }

    /// The list index of the first loaded row that satisfies `pred`.
    pub fn position(&self, pred: impl Fn(&T) -> bool) -> Option<usize> {
        let mut keys: Vec<usize> = self.pages.keys().copied().collect();
        keys.sort_unstable();
        keys.into_iter().find_map(|k| self.pages[&k].iter().position(&pred).map(|i| k * PAGE + i))
    }

    /// Every loaded row, in list order.
    pub fn loaded(&self) -> impl Iterator<Item = &T> {
        let mut keys: Vec<usize> = self.pages.keys().copied().collect();
        keys.sort_unstable();
        keys.into_iter().flat_map(|k| self.pages[&k].iter())
    }

    fn spawn(&self, page: usize) {
        let fetch = Arc::clone(&self.fetch);
        let (tx, ctx, gen) = (self.tx.clone(), self.ctx.clone(), self.gen);
        std::thread::spawn(move || {
            let rows = fetch(page * PAGE, PAGE);
            let _ = tx.send(Reply { gen, page, rows });
            ctx.request_repaint();
        });
    }

    /// Ask for the pages that rows `first..=last` fall in, out of `total` rows.
    pub fn want(&mut self, first: usize, last: usize, total: usize) {
        if total == 0 {
            return;
        }
        let last = last.min(total - 1);
        if first > last {
            return;
        }
        for page in first / PAGE..=last / PAGE {
            if self.pages.contains_key(&page) || self.pending.contains(&page) || self.failed.contains(&page) {
                continue;
            }
            self.pending.insert(page);
            self.spawn(page);
        }
    }

    /// The data changed: re-read the loaded pages and swap them in together.
    pub fn refresh(&mut self) {
        self.gen += 1;
        self.pending.clear();
        self.failed.clear();
        let loaded: HashSet<usize> = self.pages.keys().copied().collect();
        if loaded.is_empty() {
            self.refresh = None;
            return;
        }
        for &page in &loaded {
            self.spawn(page);
        }
        self.refresh = Some(Refresh { gen: self.gen, waiting: loaded, got: HashMap::new() });
    }

    pub fn poll(&mut self) {
        while let Ok(r) = self.rx.try_recv() {
            if r.gen != self.gen {
                continue;
            }
            if let Some(refresh) = self.refresh.as_mut().filter(|f| f.gen == r.gen) {
                refresh.waiting.remove(&r.page);
                match r.rows {
                    Ok(rows) => {
                        refresh.got.insert(r.page, rows);
                    }
                    Err(e) => eprintln!("[egui] people page refresh failed: {e}"),
                }
                if refresh.waiting.is_empty() {
                    if let Some(done) = self.refresh.take() {
                        self.pages = done.got;
                    }
                }
                continue;
            }
            self.pending.remove(&r.page);
            match r.rows {
                Ok(rows) => {
                    self.pages.insert(r.page, rows);
                }
                Err(e) => {
                    eprintln!("[egui] people page fetch failed: {e}");
                    self.failed.insert(r.page);
                }
            }
        }
    }

    pub fn loaded_pages(&self) -> usize {
        self.pages.len()
    }
}

/// One list of faces (`person_faces`) for a person or a cluster, with the answer kept
/// until a newer one arrives so a refresh does not blank the grid.
pub struct FaceFetch {
    state: Arc<qicasa_core::AppState>,
    ctx: egui::Context,
    tx: mpsc::Sender<(u64, i64, Vec<qicasa_core::faces::db::FaceRow>)>,
    rx: mpsc::Receiver<(u64, i64, Vec<qicasa_core::faces::db::FaceRow>)>,
    seq: u64,
    want: Option<i64>,
    have: Option<(i64, Vec<qicasa_core::faces::db::FaceRow>)>,
}

impl FaceFetch {
    pub fn new(ctx: &egui::Context, state: Arc<qicasa_core::AppState>) -> Self {
        let (tx, rx) = mpsc::channel();
        FaceFetch { state, ctx: ctx.clone(), tx, rx, seq: 0, want: None, have: None }
    }

    /// Show person (or cluster) `id`; nothing is shown until its answer arrives.
    pub fn select(&mut self, id: i64) {
        self.want = Some(id);
        if self.have.as_ref().is_some_and(|(have, _)| *have != id) {
            self.have = None;
        }
        self.refresh();
    }

    pub fn clear(&mut self) {
        self.want = None;
        self.have = None;
        self.seq += 1;
    }

    /// Read the faces again; the old list stays until the new one lands.
    pub fn refresh(&mut self) {
        let Some(id) = self.want else { return };
        self.seq += 1;
        let (seq, state, tx, ctx) = (self.seq, Arc::clone(&self.state), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            match qicasa_core::api::faces::person_faces(&state, id) {
                Ok(faces) => {
                    let ids: Vec<i64> = faces.iter().map(|f| f.id).collect();
                    let _ = tx.send((seq, id, faces));
                    ctx.request_repaint();
                    // The faces on screen are what the user is about to open, so their
                    // photos go to the front of the pass.
                    if !ids.is_empty() {
                        if let Err(e) = qicasa_core::api::faces::faces_prioritise(&state, ids) {
                            eprintln!("[egui] faces_prioritise failed: {e}");
                        }
                    }
                }
                Err(e) => eprintln!("[egui] person_faces failed: {e}"),
            }
        });
    }

    pub fn poll(&mut self) {
        while let Ok((seq, id, faces)) = self.rx.try_recv() {
            if seq == self.seq && Some(id) == self.want {
                self.have = Some((id, faces));
            }
        }
    }

    /// The faces of the selected id, once they have arrived.
    pub fn faces(&self) -> Option<&[qicasa_core::faces::db::FaceRow]> {
        self.have.as_ref().filter(|(id, _)| Some(*id) == self.want).map(|(_, f)| f.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// 120 rows; each fetch is counted so a test can see what was asked for.
    fn counted(calls: Arc<AtomicUsize>) -> Fetch<usize> {
        Arc::new(move |offset, limit| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok((offset..(offset + limit).min(120)).collect())
        })
    }

    fn settle(p: &mut Pager<usize>, until: impl Fn(&Pager<usize>) -> bool) {
        let start = Instant::now();
        while !until(p) && start.elapsed() < Duration::from_secs(5) {
            p.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(until(p), "the pager did not settle");
    }

    #[test]
    fn rows_arrive_by_page_and_each_page_is_fetched_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut p = Pager::new(&egui::Context::default(), counted(calls.clone()));
        p.want(0, 10, 120);
        p.want(0, 10, 120);
        settle(&mut p, |p| p.at(10).is_some());
        assert_eq!(p.at(10), Some(&10));
        assert_eq!(p.at(60), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        p.want(55, 70, 120);
        settle(&mut p, |p| p.at(60).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_range_past_the_end_asks_only_for_real_rows() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut p = Pager::new(&egui::Context::default(), counted(calls.clone()));
        p.want(100, 5000, 120);
        settle(&mut p, |p| p.at(119).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        p.want(200, 300, 120);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_decided_row_leaves_at_once_and_a_refresh_swaps_the_pages_in_whole() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut p = Pager::new(&egui::Context::default(), counted(calls.clone()));
        p.want(0, 0, 120);
        settle(&mut p, |p| p.at(0).is_some());
        p.remove_at(0);
        assert_eq!(p.at(0), Some(&1));
        assert_eq!(p.position(|r| *r == 5), Some(4));
        p.refresh();
        // Until the answer lands the old page stays on screen.
        assert_eq!(p.at(0), Some(&1));
        settle(&mut p, |p| p.at(0) == Some(&0));
        assert_eq!(p.loaded().count(), PAGE);
    }

    #[test]
    fn a_reset_forgets_the_pages() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut p = Pager::new(&egui::Context::default(), counted(calls));
        p.want(0, 0, 120);
        settle(&mut p, |p| p.at(0).is_some());
        p.reset();
        assert_eq!(p.at(0), None);
    }
}
