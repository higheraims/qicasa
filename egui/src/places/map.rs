//! A small slippy map: Web Mercator tiles from core, pan by drag, zoom by wheel toward the
//! pointer, +/- buttons, photo pins and clusters, and the attribution. Zoom is fractional:
//! tiles of the nearest level are scaled to fit, and a tile that has not loaded yet is
//! replaced by the matching part of a loaded parent (or its loaded children) until it does.

use std::rc::Rc;
use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, Vec2};
use qicasa_core::AppState;

use super::cluster::{self, Group, Item, Pin};
use super::spider;
use super::mercator::*;
use super::tiles;
use crate::selection::{PhotoDrag, Selection};
use crate::style::*;
use crate::thumbs::{tile_key, Job, Textures};

/// `minZoom` and `maxZoom` of the Leaflet map.
pub const MIN_ZOOM: f64 = 1.0;
pub const MAX_ZOOM: f64 = 19.0;
/// Wheel points per zoom level. A notch of a mouse wheel is a few levels' worth of fractions.
const SCROLL_PER_LEVEL: f32 = 160.0;
/// Pin icon size (`PIN_ICON`).
const PIN_W: f32 = 24.0;
const PIN_H: f32 = 32.0;
/// A tile that failed this many times at once puts up the offline notice (`tileerror` x3).
pub const OFFLINE_AFTER: usize = 3;

/// Something the user did on the map.
pub enum MapEvent {
    /// A pin was clicked.
    PinClicked(i64),
    /// A movable pin was dropped at a new place.
    Moved { id: i64, lat: f64, lon: f64 },
    /// Photos dragged from the list were dropped on the map.
    Dropped { ids: Vec<i64>, lat: f64, lon: f64 },
    /// The map itself was clicked, not a pin.
    Background,
}

/// What the page hands the map each frame.
pub struct MapIn<'a> {
    pub pins: &'a [Pin],
    /// Changes whenever `pins` does, so the clusters are rebuilt only then.
    pub pins_version: u64,
    /// The page's selection: its pins are drawn selected.
    pub selected: &'a Selection,
    pub state: &'a Arc<AppState>,
    pub attribution: &'a str,
    pub crosshair: bool,
    pub frame: u64,
    pub wanted: &'a mut Vec<Job>,
}

/// A fanned-out cluster (`_spiderfied`): where it was and where its pins went, kept while the
/// zoom and the pins stay as they were (markercluster folds it on `zoomend` and on a map click).
struct Spider {
    lat: f64,
    lon: f64,
    zoom: f64,
    pins_version: u64,
    /// Pin indexes and their offsets in pixels from the cluster's centre.
    legs: Vec<(usize, (f32, f32))>,
}

impl Spider {
    /// A fan folds when the zoom moves at all, or the pins are not the ones it was made from.
    fn folds(&self, zoom: f64, pins_version: u64) -> bool {
        self.zoom != zoom || self.pins_version != pins_version
    }
}

pub struct MapView {
    /// Centre of the view.
    pub lat: f64,
    pub lon: f64,
    pub zoom: f64,
    /// Where the map was drawn last frame.
    pub rect: Rect,
    /// A box to fit as soon as the size is known.
    pending_fit: Option<((f64, f64), (f64, f64))>,
    clusters: Option<(u64, u8, Rc<Vec<Item>>)>,
    /// The cluster fanned out by a click that zooming could not take further.
    spider: Option<Spider>,
    /// A pin being dragged, and how far.
    drag: Option<(i64, Vec2)>,
    /// Tiles drawn without their own image last frame that have failed, for the offline notice.
    pub failed_tiles: usize,
    /// Tiles on screen that are still waiting.
    pub loading_tiles: usize,
    last_retry: std::time::Instant,
}

impl Default for MapView {
    fn default() -> Self {
        // The Leaflet map opens on `[20, 0]` at zoom 2.
        MapView { lat: 20.0, lon: 0.0, zoom: 2.0, rect: Rect::NOTHING, pending_fit: None, clusters: None, spider: None, drag: None, failed_tiles: 0, loading_tiles: 0, last_retry: std::time::Instant::now() }
    }
}

fn snap(v: f32, ppp: f32) -> f32 {
    (v * ppp).round() / ppp
}

impl MapView {
    /// How many pins are fanned out, if a cluster is.
    pub fn fanned(&self) -> Option<usize> {
        self.spider.as_ref().map(|sp| sp.legs.len())
    }

    pub fn set_view(&mut self, lat: f64, lon: f64, zoom: f64) {
        self.lat = lat.clamp(-MAX_LAT, MAX_LAT);
        self.lon = wrap_lon(lon);
        self.zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.pending_fit = None;
    }

    /// `fitBounds` with 40 px of padding and a zoom of at most 14, once the size is known.
    pub fn fit(&mut self, south_west: (f64, f64), north_east: (f64, f64)) {
        self.pending_fit = Some((south_west, north_east));
    }

    fn do_fit(&mut self, sw: (f64, f64), ne: (f64, f64), max: f64, pad: f64) {
        let view = ((self.rect.width() as f64 - 2.0 * pad).max(50.0), (self.rect.height() as f64 - 2.0 * pad).max(50.0));
        self.zoom = fit_zoom(sw, ne, view, MIN_ZOOM, max);
        self.lat = (sw.0 + ne.0) / 2.0;
        self.lon = (sw.1 + ne.1) / 2.0;
    }

    /// Screen position of a place, for a popup. The copy of the world nearest the centre.
    pub fn screen_of(&self, lat: f64, lon: f64) -> Pos2 {
        let (cx, cy) = project(self.lat, self.lon, self.zoom);
        let (px, py) = project(lat, lon, self.zoom);
        let size = world_size(self.zoom);
        let mut dx = px - cx;
        if dx > size / 2.0 {
            dx -= size;
        } else if dx < -size / 2.0 {
            dx += size;
        }
        self.rect.center() + Vec2::new(dx as f32, (py - cy) as f32)
    }

    /// The place under a screen position.
    pub fn latlon_at(&self, p: Pos2) -> (f64, f64) {
        let (cx, cy) = project(self.lat, self.lon, self.zoom);
        let d = p - self.rect.center();
        unproject(cx + d.x as f64, cy + d.y as f64, self.zoom)
    }

    /// Zoom to `zoom` keeping the place under `anchor` where it is.
    fn zoom_at(&mut self, anchor: Pos2, zoom: f64) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let (lat, lon) = self.latlon_at(anchor);
        self.zoom = zoom;
        let (ax, ay) = project(lat, lon, zoom);
        let d = anchor - self.rect.center();
        let (la, lo) = unproject(ax - d.x as f64, ay - d.y as f64, zoom);
        self.lat = la;
        self.lon = lo;
    }

    fn pan(&mut self, by: Vec2) {
        let (cx, cy) = project(self.lat, self.lon, self.zoom);
        let size = world_size(self.zoom);
        // Past the poles the view stops, as a Leaflet map with `maxBounds` of the world would.
        let half = self.rect.height() as f64 / 2.0;
        let y = (cy - by.y as f64).clamp(half.min(size / 2.0), (size - half).max(size / 2.0));
        let (la, lo) = unproject(cx - by.x as f64, y, self.zoom);
        self.lat = la;
        self.lon = lo;
    }

    pub fn show(&mut self, ui: &mut Ui, inp: &mut MapIn, tex: &mut Textures) -> Vec<MapEvent> {
        let mut events = Vec::new();
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        if rect != self.rect {
            self.rect = rect;
        }
        if let Some((sw, ne)) = self.pending_fit.take() {
            if rect.width() > 10.0 {
                self.do_fit(sw, ne, 14.0, 40.0);
            } else {
                self.pending_fit = Some((sw, ne));
            }
        }
        let ctx = ui.ctx().clone();
        let ppp = ctx.pixels_per_point();
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, BG_MAIN);

        if resp.clicked() {
            events.push(MapEvent::Background);
        }
        // Input: drag pans (unless a pin is being dragged), wheel and pinch zoom toward the pointer.
        if resp.dragged() && self.drag.is_none() {
            self.pan(resp.drag_delta());
        }
        if resp.hovered() {
            let pointer = ctx.pointer_hover_pos().unwrap_or(rect.center());
            let (scroll, pinch) = ctx.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let mut dz = scroll as f64 / SCROLL_PER_LEVEL as f64;
            if pinch != 1.0 {
                dz += (pinch as f64).log2();
            }
            if dz != 0.0 {
                self.zoom_at(pointer, self.zoom + dz);
            }
            if resp.double_clicked() {
                self.zoom_at(pointer, (self.zoom + 1.0).floor());
            }
        }

        let (cx, cy) = project(self.lat, self.lon, self.zoom);
        let top_left = (cx - rect.width() as f64 / 2.0, cy - rect.height() as f64 / 2.0);
        self.draw_tiles(&painter, inp, tex, top_left, ppp);

        // Pins and clusters.
        let level = self.zoom.round().clamp(MIN_ZOOM, MAX_ZOOM) as u8;
        if self.clusters.as_ref().is_none_or(|(v, z, _)| *v != inp.pins_version || *z != level) {
            self.clusters = Some((inp.pins_version, level, Rc::new(cluster::cluster(inp.pins, level))));
        }
        // A fan folds when the zoom or the pins change, as markercluster's does on `zoomend`.
        if self.spider.as_ref().is_some_and(|sp| sp.folds(self.zoom, inp.pins_version)) {
            self.spider = None;
        }
        // A click on the map itself folds it too.
        if resp.clicked() {
            self.spider = None;
        }
        let items = self.clusters.as_ref().map(|c| Rc::clone(&c.2)).unwrap_or_default();
        let mut clicked_cluster: Option<Group> = None;
        for (n, item) in items.iter().enumerate() {
            let (lat, lon) = match item {
                Item::Pin(i) => (inp.pins[*i].lat, inp.pins[*i].lon),
                Item::Cluster(g) => (g.lat, g.lon),
            };
            let at = self.screen_of(lat, lon);
            if !rect.expand(40.0).contains(at) {
                continue;
            }
            match item {
                Item::Cluster(g) => {
                    let r = Rect::from_center_size(at, Vec2::splat(40.0));
                    let r_resp = ui.interact(r, ui.scope_id().with(("places-cluster", n)), Sense::click());
                    // The fanned cluster's bubble fades and does nothing more.
                    let fanned = self.spider.as_ref().is_some_and(|sp| sp.lat == g.lat && sp.lon == g.lon);
                    let mut p = painter.clone();
                    if fanned {
                        p.set_opacity(0.3);
                    }
                    paint_cluster(&p, at, g.count, r_resp.hovered() && !fanned);
                    if r_resp.clicked() && !fanned {
                        clicked_cluster = Some(g.clone());
                    }
                }
                Item::Pin(i) => self.pin_widget(ui, &painter, inp, *i, at, &mut events),
            }
        }
        // The fanned pins, over everything: a leader line each, then the pin, which clicks as any pin does.
        let fan = self.spider.as_ref().map(|sp| (self.screen_of(sp.lat, sp.lon), sp.legs.clone()));
        if let Some((centre, legs)) = fan {
            for (_, off) in &legs {
                painter.line_segment([centre, centre + Vec2::new(off.0, off.1)], Stroke::new(1.5, Color32::from_rgba_unmultiplied(0x22, 0x22, 0x22, 128)));
            }
            for (i, off) in legs {
                self.pin_widget(ui, &painter, inp, i, centre + Vec2::new(off.0, off.1), &mut events);
            }
        }
        if let Some(g) = clicked_cluster {
            if cluster::unsplittable(inp.pins, &g.members, MAX_ZOOM as u8) {
                // Zooming would only show the same cluster: fan the pins out (`spiderfyOnMaxZoom`).
                let offsets = spider::offsets(g.members.len());
                let legs = g.members.iter().copied().zip(offsets).collect();
                self.spider = Some(Spider { lat: g.lat, lon: g.lon, zoom: self.zoom, pins_version: inp.pins_version, legs });
            } else {
                // markercluster zooms to the cluster's bounds; one place stacked on itself goes a step deeper.
                let z = fit_zoom(g.south_west, g.north_east, (rect.width() as f64 - 60.0, rect.height() as f64 - 60.0), MIN_ZOOM, MAX_ZOOM);
                self.lat = (g.south_west.0 + g.north_east.0) / 2.0;
                self.lon = (g.south_west.1 + g.north_east.1) / 2.0;
                self.zoom = z.max(self.zoom.floor() + 1.0).min(MAX_ZOOM);
            }
        }

        // Photos dragged in from the list.
        if resp.dnd_hover_payload::<PhotoDrag>().is_some() {
            painter.rect_stroke(rect.shrink(1.0), CornerRadius::ZERO, Stroke::new(2.0, ACCENT), StrokeKind::Inside);
        }
        if let Some(drag) = resp.dnd_release_payload::<PhotoDrag>() {
            if let Some(p) = ctx.pointer_interact_pos() {
                let (lat, lon) = self.latlon_at(p);
                events.push(MapEvent::Dropped { ids: drag.0.clone(), lat, lon });
            }
        }

        if inp.crosshair {
            paint_crosshair(&painter, rect.center());
        }
        self.zoom_buttons(ui, &painter, rect);
        self.attribution(ui, &painter, rect, inp.attribution);
        events
    }

    /// One pin with its tip at `at` (a plain pin, or one of a fanned cluster): selected look,
    /// hover title, click, and for a user-set location a drag that moves it.
    fn pin_widget(&mut self, ui: &mut Ui, painter: &egui::Painter, inp: &MapIn, i: usize, at: Pos2, events: &mut Vec<MapEvent>) {
        let pin = &inp.pins[i];
        let mut tip = at;
        if let Some((_, d)) = self.drag.filter(|(id, _)| *id == pin.id) {
            tip += d;
        }
        let r = Rect::from_min_size(tip - Vec2::new(PIN_W / 2.0, PIN_H - 1.0), Vec2::new(PIN_W, PIN_H));
        let sense = if pin.movable { Sense::click_and_drag() } else { Sense::click() };
        let p_resp = ui.interact(r, ui.scope_id().with(("places-pin", pin.id)), sense);
        paint_pin(painter, tip, inp.selected.contains(pin.id), 1.0);
        if p_resp.clone().on_hover_text_at_pointer(pin_title(pin)).clicked() {
            events.push(MapEvent::PinClicked(pin.id));
        }
        if pin.movable {
            if p_resp.drag_started() {
                self.drag = Some((pin.id, Vec2::ZERO));
            }
            if p_resp.dragged() {
                if let Some((_, d)) = self.drag.as_mut().filter(|(id, _)| *id == pin.id) {
                    *d += p_resp.drag_delta();
                }
            }
            if p_resp.drag_stopped() {
                if let Some((id, d)) = self.drag.take() {
                    let (lat, lon) = self.latlon_at(at + d);
                    events.push(MapEvent::Moved { id, lat, lon });
                }
            }
        }
    }

    fn draw_tiles(&mut self, painter: &egui::Painter, inp: &mut MapIn, tex: &mut Textures, top_left: (f64, f64), ppp: f32) {
        let rect = self.rect;
        let level = (self.zoom.round() as i32).clamp(0, 19) as u8;
        let scale = 2f64.powf(self.zoom - level as f64);
        let tile_px = TILE * scale;
        let n = 1i64 << level;
        // The level's tile grid in the zoom's world pixels.
        let (x0, x1) = (tile_index(top_left.0 / scale), tile_index((top_left.0 + rect.width() as f64) / scale));
        let (y0, y1) = (tile_index(top_left.1 / scale).max(0), tile_index((top_left.1 + rect.height() as f64) / scale).min(n - 1));
        let centre = (tile_index((top_left.0 + rect.width() as f64 / 2.0) / scale), tile_index((top_left.1 + rect.height() as f64 / 2.0) / scale));
        let mut missing: Vec<(f64, Job)> = Vec::new();
        let (mut failed, mut loading) = (0, 0);
        let edge = |world: f64, origin: f64, min: f32| snap(min + (world - origin) as f32, ppp);
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                let wx = tx.rem_euclid(n) as u32;
                let key = tile_key(level, wx, ty as u32);
                let r = Rect::from_min_max(
                    Pos2::new(edge(tx as f64 * tile_px, top_left.0, rect.left()), edge(ty as f64 * tile_px, top_left.1, rect.top())),
                    Pos2::new(edge((tx + 1) as f64 * tile_px, top_left.0, rect.left()), edge((ty + 1) as f64 * tile_px, top_left.1, rect.top())),
                );
                if let Some(t) = tex.get_mut(key) {
                    t.last_drawn = inp.frame;
                    painter.image(t.texture.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                    continue;
                }
                if tex.failed(key) {
                    failed += 1;
                } else {
                    loading += 1;
                    let d = ((tx - centre.0).pow(2) + (ty - centre.1).pow(2)) as f64;
                    missing.push((d, tiles::job(inp.state, level, wx, ty as u32)));
                }
                self.stand_in(painter, tex, inp.frame, level, wx, ty as u32, r);
            }
        }
        self.failed_tiles = failed;
        self.loading_tiles = loading;
        // Farthest first: the decode queue pops the last job first.
        missing.sort_by(|a, b| b.0.total_cmp(&a.0));
        inp.wanted.extend(missing.into_iter().map(|m| m.1));
        if failed > 0 && self.last_retry.elapsed() > std::time::Duration::from_secs(10) {
            self.last_retry = std::time::Instant::now();
            tex.retry_tiles();
        }
        if failed > 0 {
            painter.ctx().request_repaint_after(std::time::Duration::from_secs(10));
        }
    }

    /// Fill `r` from what is loaded of tile (`z`, `x`, `y`) at other levels: the nearest loaded
    /// parent, else its loaded children. Leaves the background where neither is there.
    #[allow(clippy::too_many_arguments)]
    fn stand_in(&self, painter: &egui::Painter, tex: &mut Textures, frame: u64, z: u8, x: u32, y: u32, r: Rect) {
        let full = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        for k in 1..=z.min(6) {
            let key = tile_key(z - k, x >> k, y >> k);
            if let Some(t) = tex.get_mut(key) {
                t.last_drawn = frame;
                let span = 1.0 / (1u32 << k) as f32;
                let (ox, oy) = ((x & ((1 << k) - 1)) as f32 * span, (y & ((1 << k) - 1)) as f32 * span);
                painter.image(t.texture.id(), r, Rect::from_min_size(Pos2::new(ox, oy), Vec2::splat(span)), Color32::WHITE);
                return;
            }
        }
        if z < 19 {
            for (dx, dy) in [(0u32, 0u32), (1, 0), (0, 1), (1, 1)] {
                let key = tile_key(z + 1, x * 2 + dx, y * 2 + dy);
                if let Some(t) = tex.get_mut(key) {
                    t.last_drawn = frame;
                    let q = Rect::from_min_max(
                        Pos2::new(r.left() + r.width() * dx as f32 / 2.0, r.top() + r.height() * dy as f32 / 2.0),
                        Pos2::new(r.left() + r.width() * (dx + 1) as f32 / 2.0, r.top() + r.height() * (dy + 1) as f32 / 2.0),
                    );
                    painter.image(t.texture.id(), q, full, Color32::WHITE);
                }
            }
        }
    }

    /// Leaflet's zoom control: two stacked 30 px squares at the top left.
    fn zoom_buttons(&mut self, ui: &mut Ui, painter: &egui::Painter, rect: Rect) {
        let origin = rect.left_top() + Vec2::new(10.0, 10.0);
        for (i, (glyph, step)) in [("+", 1.0), ("\u{2212}", -1.0)].into_iter().enumerate() {
            let r = Rect::from_min_size(origin + Vec2::new(0.0, i as f32 * 30.0), Vec2::splat(30.0));
            let resp = ui.interact(r, ui.scope_id().with(("places-zoom", i)), Sense::click());
            let fill = if resp.hovered() { Color32::from_rgb(0xf4, 0xf4, 0xf4) } else { Color32::WHITE };
            let round = if i == 0 { CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 } } else { CornerRadius { nw: 0, ne: 0, sw: 4, se: 4 } };
            painter.rect_filled(r, round, fill);
            painter.rect_stroke(r, round, Stroke::new(1.0, Color32::from_black_alpha(60)), StrokeKind::Inside);
            painter.text(r.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(20.0), Color32::BLACK);
            if resp.clicked() {
                let to = (self.zoom.round() + step).clamp(MIN_ZOOM, MAX_ZOOM);
                self.zoom_at(rect.center(), to);
            }
        }
    }

    /// Leaflet control attribution: bottom right, the "OpenStreetMap" part a link to its copyright page.
    fn attribution(&self, ui: &mut Ui, painter: &egui::Painter, rect: Rect, text: &str) {
        let font = FontId::proportional(11.0);
        let colour = Color32::from_rgb(0x33, 0x33, 0x33);
        let link = Color32::from_rgb(0x00, 0x78, 0xa8);
        let (before, after) = text.split_once("OpenStreetMap").map(|(a, b)| (a, Some(b))).unwrap_or((text, None));
        let mut parts = vec![(before.to_owned(), colour)];
        if let Some(after) = after {
            parts.push(("OpenStreetMap".to_owned(), link));
            parts.push((after.to_owned(), colour));
        }
        let galleys: Vec<_> = parts.iter().map(|(t, c)| painter.layout_no_wrap(t.clone(), font.clone(), *c)).collect();
        let width: f32 = galleys.iter().map(|g| g.size().x).sum::<f32>() + 10.0;
        let height = 16.0;
        let bg = Rect::from_min_size(rect.right_bottom() - Vec2::new(width, height), Vec2::new(width, height));
        painter.rect_filled(bg, CornerRadius { nw: 4, ne: 0, sw: 0, se: 0 }, Color32::from_white_alpha(204));
        let mut x = bg.left() + 5.0;
        for (i, g) in galleys.into_iter().enumerate() {
            let w = g.size().x;
            let at = Pos2::new(x, bg.center().y - g.size().y / 2.0);
            if parts[i].0 == "OpenStreetMap" && parts[i].1 == link {
                let r = Rect::from_min_size(at, g.size());
                let resp = ui.interact(r, ui.scope_id().with("places-attribution-link"), Sense::click());
                if resp.hovered() {
                    painter.hline(r.x_range(), r.bottom(), Stroke::new(1.0, link));
                }
                if resp.on_hover_text("https://www.openstreetmap.org/copyright").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab("https://www.openstreetmap.org/copyright"));
                }
            }
            painter.galley(at, g, colour);
            x += w;
        }
    }
}

fn pin_title(pin: &Pin) -> String {
    format!("{:.5}, {:.5}", pin.lat, pin.lon)
}

/// The red balloon of `PIN_ICON`, its tip at `tip`; blue when selected.
pub fn paint_pin(painter: &egui::Painter, tip: Pos2, selected: bool, s: f32) {
    let (fill, line) = if selected { (Color32::from_rgb(0x1a, 0x73, 0xe8), Color32::from_rgb(0x0b, 0x3d, 0x91)) } else { (Color32::from_rgb(0xd9, 0x30, 0x25), Color32::from_rgb(0x7a, 0x1a, 0x12)) };
    // The icon is drawn in a 24 x 32 box; (12, 31) is the tip.
    let origin = tip - Vec2::new(12.0, 31.0) * s;
    let at = |x: f32, y: f32| origin + Vec2::new(x, y) * s;
    let (c, r) = (at(12.0, 11.3), 10.5f32 * s);
    // Tangent points from the tip to the head circle, then the arc over the top between them.
    let d = 31.0 - 11.3;
    let half = (r / d).acos();
    let down = std::f32::consts::FRAC_PI_2;
    let (from, to) = (down + half, down - half + std::f32::consts::TAU);
    let mut pts = vec![at(12.0, 31.0)];
    let steps = 24;
    for i in 0..=steps {
        let a = from + (to - from) * i as f32 / steps as f32;
        pts.push(c + Vec2::new(a.cos(), a.sin()) * r);
    }
    painter.add(Shape::convex_polygon(pts, fill, Stroke::new((1.5 * s).max(0.75), line)));
    painter.circle_filled(at(12.0, 11.0), 4.0 * s, Color32::WHITE);
}

/// A markercluster bubble: a translucent outer disc, a stronger inner one, the count.
pub fn paint_cluster(painter: &egui::Painter, at: Pos2, count: usize, hovered: bool) {
    let (outer, inner) = cluster::tier(count);
    let c = |v: [u8; 4]| Color32::from_rgba_unmultiplied(v[0], v[1], v[2], v[3]);
    painter.circle_filled(at, 20.0, c(outer));
    painter.circle_filled(at, 15.0, c(inner));
    if hovered {
        painter.circle_stroke(at, 20.0, Stroke::new(1.0, Color32::from_black_alpha(90)));
    }
    painter.text(at, Align2::CENTER_CENTER, count.to_string(), FontId::proportional(12.0), Color32::BLACK);
}

/// Places crosshair: a green cross with a white edge, where "Place selected photos here" tags.
fn paint_crosshair(painter: &egui::Painter, c: Pos2) {
    let green = Color32::from_rgb(0x2e, 0x9d, 0x44);
    let edge = Color32::from_white_alpha(180);
    for (a, b) in [(Vec2::new(0.0, -11.0), Vec2::new(0.0, 11.0)), (Vec2::new(-11.0, 0.0), Vec2::new(11.0, 0.0))] {
        painter.line_segment([c + a, c + b], Stroke::new(4.0, edge));
        painter.line_segment([c + a, c + b], Stroke::new(2.0, green));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fan() -> Spider {
        Spider { lat: 1.0, lon: 2.0, zoom: 19.0, pins_version: 4, legs: vec![(0, (35.0, 10.0)), (1, (-35.0, 10.0))] }
    }

    #[test]
    fn a_fan_stays_while_the_view_only_pans_and_folds_on_any_zoom_or_pin_change() {
        let f = fan();
        assert!(!f.folds(19.0, 4));
        assert!(f.folds(18.0, 4));
        assert!(f.folds(18.99, 4));
        assert!(f.folds(19.0, 5));
    }
}
