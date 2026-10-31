//! The timeline: ruler, three tracks, clip moving / trimming / Ctrl-stretching (speed).

use crate::app::App;
use crate::ff::PEAKS_PER_SEC;
use crate::model::*;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Stroke};

#[derive(Default)]
pub enum Drag {
    #[default]
    None,
    Scrub,
    Move {
        id: u64,
        grab: f64,
        before: Vec<Clip>,
    },
    Trim {
        id: u64,
        left: bool,
        /// Ctrl held: change speed instead of the used source range (Vegas-style time stretch).
        stretch: bool,
        orig: Clip,
        before: Vec<Clip>,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Zone {
    Body,
    Left,
    Right,
}

#[derive(Clone, Copy)]
enum Hit {
    None,
    Ruler,
    Header(usize),
    Clip(u64, Zone),
    Lane,
}

const HEADER_W: f32 = 92.0;
const RULER_H: f32 = 22.0;
const EDGE: f32 = 8.0;
const SNAP_PX: f32 = 8.0;
use crate::theme::{self, RED};

struct Geo {
    rect: Rect,
    ruler: Rect,
    lanes: [Rect; TRACKS],
    x0: f32,
    pps: f32,
    scroll: f64,
}

impl Geo {
    fn new(rect: Rect, pps: f32, scroll: f64) -> Self {
        let ruler = Rect::from_min_size(rect.min, vec2(rect.width(), RULER_H));
        let h = (rect.height() - RULER_H).max(60.0);
        let vh = (h * 0.44).max(40.0);
        let ah = (h - vh) / 2.0;
        let heights = [vh, ah, ah];
        let mut lanes = [Rect::NOTHING; TRACKS];
        let mut y = ruler.bottom();
        for (i, l) in lanes.iter_mut().enumerate() {
            *l = Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), heights[i]));
            y += heights[i];
        }
        Geo { rect, ruler, lanes, x0: rect.left() + HEADER_W, pps, scroll }
    }
    fn x_of(&self, t: f64) -> f32 {
        self.x0 + ((t - self.scroll) * self.pps as f64) as f32
    }
    fn t_of(&self, x: f32) -> f64 {
        self.scroll + ((x - self.x0) / self.pps) as f64
    }
    fn track_at(&self, y: f32) -> Option<usize> {
        self.lanes.iter().position(|r| y >= r.top() && y < r.bottom())
    }
    fn clip_rect(&self, c: &Clip) -> Rect {
        let l = self.lanes[c.track];
        Rect::from_min_max(pos2(self.x_of(c.start), l.top() + 3.0), pos2(self.x_of(c.end()), l.bottom() - 3.0))
    }
    fn snap_tol(&self) -> f64 {
        (SNAP_PX / self.pps) as f64
    }
}

fn snap_point(t: f64, pts: &[f64], tol: f64) -> f64 {
    pts.iter()
        .copied()
        .filter(|p| (p - t).abs() <= tol)
        .min_by(|a, b| (a - t).abs().total_cmp(&(b - t).abs()))
        .unwrap_or(t)
}

/// Snaps either edge of a `[start, start+dur]` span to the nearest point.
fn snap_span(start: f64, dur: f64, pts: &[f64], tol: f64) -> f64 {
    let mut best: Option<f64> = None;
    for p in pts {
        for d in [p - start, p - (start + dur)] {
            if d.abs() <= tol && best.map_or(true, |b: f64| d.abs() < b.abs()) {
                best = Some(d);
            }
        }
    }
    start + best.unwrap_or(0.0)
}

fn ruler_step(pps: f32) -> f64 {
    const STEPS: [f64; 13] = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0];
    STEPS.iter().copied().find(|s| s * pps as f64 >= 70.0).unwrap_or(600.0)
}

impl App {
    pub fn timeline_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button(if self.playing { "⏸" } else { "▶" }).on_hover_text("Oynat / duraklat (Space)").clicked() {
                self.toggle_play();
            }
            if ui.button("⏮").on_hover_text("Başa dön (Home)").clicked() {
                self.seek(0.0);
            }
            ui.label(RichText::new(format!("{} / {}", fmt_time(self.playhead), fmt_time(self.project.duration()))).monospace());
            ui.separator();
            if ui.button("✂ Böl").on_hover_text("Playhead'den böl (S)").clicked() {
                self.split();
            }
            if ui.add_enabled(self.selected.is_some(), egui::Button::new("🗑 Sil")).on_hover_text("Delete").clicked() {
                self.delete_selected();
            }
            ui.checkbox(&mut self.snap, "Yapış");
            ui.separator();
            ui.label("🔍");
            ui.add(egui::Slider::new(&mut self.pps, 2.0..=800.0).logarithmic(true).show_value(false));
            if ui.button("Sığdır").clicked() {
                let d = self.project.duration().max(1.0);
                self.pps = ((self.lane_width as f64 * 0.95) / d).clamp(2.0, 800.0) as f32;
                self.scroll = 0.0;
            }
            ui.separator();
            ui.weak("Kenar: kırp · Ctrl+kenar: hız · Ctrl+tekerlek: zoom");
        });

        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        self.lane_width = rect.width() - HEADER_W;
        let ctrl = ui.input(|i| i.modifiers.command);

        // Zoom (Ctrl+wheel arrives as zoom_delta) and pan.
        if resp.hovered() {
            let (wheel, zoom, hover) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.pointer.hover_pos()));
            let g = Geo::new(rect, self.pps, self.scroll);
            if zoom != 1.0 {
                let ax = hover.map(|p| p.x).unwrap_or(g.x_of(self.playhead)).max(g.x0);
                let at = g.t_of(ax);
                self.pps = (self.pps * zoom).clamp(2.0, 800.0);
                self.scroll = (at - ((ax - g.x0) / self.pps) as f64).max(0.0);
            }
            let d = if wheel.x.abs() > wheel.y.abs() { wheel.x } else { wheel.y };
            if d != 0.0 {
                self.scroll = (self.scroll - (d / self.pps) as f64).max(0.0);
            }
        }
        // Keep the playhead in view while playing.
        if self.playing {
            let g = Geo::new(rect, self.pps, self.scroll);
            let x = g.x_of(self.playhead);
            if x > rect.right() - 30.0 || x < g.x0 {
                self.scroll = (self.playhead - 0.1 * self.lane_width as f64 / self.pps as f64).max(0.0);
            }
        }

        let g = Geo::new(rect, self.pps, self.scroll);
        if let Some(p) = resp.hover_pos() {
            if matches!(self.drag, Drag::None) {
                match self.hit(&g, p) {
                    Hit::Clip(_, Zone::Left | Zone::Right) => {
                        ui.ctx().set_cursor_icon(if ctrl { CursorIcon::ResizeColumn } else { CursorIcon::ResizeHorizontal })
                    }
                    Hit::Clip(_, Zone::Body) => ui.ctx().set_cursor_icon(CursorIcon::Grab),
                    _ => {}
                }
            }
        }
        if resp.drag_started() {
            if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
                self.begin_drag(&g, p, ctrl);
            }
        }
        if resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                self.update_drag(&g, p);
            }
        }
        if resp.drag_stopped() {
            self.end_drag();
        }
        if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                match self.hit(&g, p) {
                    Hit::Clip(id, _) => {
                        self.selected = Some(id);
                        self.seek(g.t_of(p.x));
                    }
                    Hit::Header(tr) => self.project.mute[tr] = !self.project.mute[tr],
                    Hit::Ruler => self.seek(g.t_of(p.x)),
                    Hit::Lane | Hit::None => {
                        self.selected = None;
                        self.seek(g.t_of(p.x));
                    }
                }
            }
        }

        self.paint(ui, &g);

        // Live speed readout while Ctrl-stretching.
        if let Drag::Trim { id, stretch: true, .. } = &self.drag {
            if let (Some(c), Some(p)) = (self.project.clip(*id), resp.interact_pointer_pos()) {
                let txt = format!("{:.2}x", c.speed);
                let r = Rect::from_min_size(p + vec2(12.0, -26.0), vec2(56.0, 20.0));
                ui.painter().rect_filled(r, 4.0, Color32::from_black_alpha(220));
                ui.painter().text(r.center(), Align2::CENTER_CENTER, txt, FontId::monospace(13.0), RED);
            }
        }
    }

    fn hit(&self, g: &Geo, p: Pos2) -> Hit {
        if g.ruler.contains(p) {
            return Hit::Ruler;
        }
        let Some(tr) = g.track_at(p.y) else { return Hit::None };
        if p.x < g.x0 {
            return Hit::Header(tr);
        }
        let mut best = None;
        for c in self.project.clips.iter().filter(|c| c.track == tr) {
            let r = g.clip_rect(c);
            if !r.expand2(vec2(EDGE * 0.5, 0.0)).contains(p) {
                continue;
            }
            let edge = EDGE.min(r.width() / 3.0);
            let zone = if (p.x - r.left()).abs() <= edge {
                Zone::Left
            } else if (r.right() - p.x).abs() <= edge {
                Zone::Right
            } else {
                Zone::Body
            };
            best = Some(Hit::Clip(c.id, zone));
            if r.contains(p) && zone == Zone::Body {
                break;
            }
        }
        best.unwrap_or(Hit::Lane)
    }

    fn begin_drag(&mut self, g: &Geo, p: Pos2, ctrl: bool) {
        match self.hit(g, p) {
            Hit::Clip(id, zone) => {
                let Some(c) = self.project.clip(id).cloned() else { return };
                self.selected = Some(id);
                let before = self.project.clips.clone();
                self.drag = match zone {
                    Zone::Body => Drag::Move { id, grab: g.t_of(p.x) - c.start, before },
                    Zone::Left | Zone::Right => Drag::Trim { id, left: zone == Zone::Left, stretch: ctrl, orig: c, before },
                };
            }
            Hit::Ruler | Hit::Lane | Hit::None => {
                if self.playing {
                    self.stop_play();
                }
                self.drag = Drag::Scrub;
                self.seek(g.t_of(p.x));
            }
            Hit::Header(_) => {}
        }
    }

    fn update_drag(&mut self, g: &Geo, p: Pos2) {
        match &self.drag {
            Drag::None => {}
            Drag::Scrub => self.seek(g.t_of(p.x)),
            Drag::Move { id, grab, .. } => {
                let (id, grab) = (*id, *grab);
                self.drag_move(g, p, id, grab);
            }
            Drag::Trim { id, left, stretch, orig, .. } => {
                let (id, left, stretch, orig) = (*id, *left, *stretch, orig.clone());
                self.drag_trim(g, p, id, left, stretch, &orig);
            }
        }
    }

    fn end_drag(&mut self) {
        match std::mem::take(&mut self.drag) {
            Drag::Move { before, .. } | Drag::Trim { before, .. } if before != self.project.clips => {
                self.undo.push(before);
                self.redo.clear();
            }
            _ => {}
        }
    }

    fn drag_move(&mut self, g: &Geo, p: Pos2, id: u64, grab: f64) {
        let Some(c) = self.project.clip(id).cloned() else { return };
        let media = &self.project.media[c.media];
        let track = g.track_at(p.y).filter(|tr| accepts(*tr, media)).unwrap_or(c.track);
        let dur = c.dur();
        let mut start = (g.t_of(p.x) - grab).max(0.0);
        if self.snap {
            start = snap_span(start, dur, &self.project.snap_points(id), g.snap_tol()).max(0.0);
        }
        let placed = self
            .project
            .free_position(track, start, dur, id)
            .map(|s| (s, track))
            .or_else(|| self.project.free_position(c.track, start, dur, id).map(|s| (s, c.track)));
        if let (Some((s, tr)), Some(cm)) = (placed, self.project.clip_mut(id)) {
            cm.start = s;
            cm.track = tr;
        }
    }

    fn drag_trim(&mut self, g: &Geo, p: Pos2, id: u64, left: bool, stretch: bool, orig: &Clip) {
        let media_dur = self.project.media[orig.media].duration;
        let (prev_end, next_start) = self.project.neighbors(orig.track, id, orig.start);
        let mut t = g.t_of(p.x);
        if self.snap {
            t = snap_point(t, &self.project.snap_points(id), g.snap_tol());
        }
        let c = drag_edge(orig, media_dur, prev_end, next_start, t, left, stretch);
        if let Some(cm) = self.project.clip_mut(id) {
            *cm = c;
        }
    }

    fn paint(&self, ui: &egui::Ui, g: &Geo) {
        let rect = g.rect;
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, theme::BG_DEEP);

        // Ruler and grid.
        painter.rect_filled(g.ruler, 0.0, theme::SURFACE);
        let step = ruler_step(g.pps);
        let mut t = (g.scroll / step).floor() * step;
        while g.x_of(t) < rect.right() {
            let x = g.x_of(t);
            if x >= g.x0 {
                painter.line_segment([pos2(x, g.ruler.bottom() - 7.0), pos2(x, g.ruler.bottom())], Stroke::new(1.0_f32,Color32::from_gray(130)));
                painter.line_segment([pos2(x, g.ruler.bottom()), pos2(x, rect.bottom())], Stroke::new(1.0_f32,Color32::from_gray(30)));
                let label = if step < 1.0 { fmt_time(t) } else { fmt_time(t).trim_end_matches(".00").to_string() };
                painter.text(pos2(x + 3.0, g.ruler.top() + 3.0), Align2::LEFT_TOP, label, FontId::proportional(11.0), Color32::from_gray(170));
            }
            t += step;
        }

        // Track lanes and headers.
        for (tr, lane) in g.lanes.iter().enumerate() {
            let bg = if tr % 2 == 0 { Color32::from_rgb(24, 23, 25) } else { Color32::from_rgb(28, 27, 29) };
            painter.rect_filled(Rect::from_min_max(pos2(g.x0, lane.top()), lane.max), 0.0, bg);
            let head = Rect::from_min_size(lane.min, vec2(HEADER_W, lane.height()));
            painter.rect_filled(head, 0.0, theme::SURFACE_HI);
            painter.line_segment([head.left_top(), head.left_bottom()], Stroke::new(3.0_f32, if tr == VIDEO { RED } else { theme::LINE }));
            painter.line_segment([pos2(rect.left(), lane.bottom()), pos2(rect.right(), lane.bottom())], Stroke::new(1.0_f32,Color32::from_gray(16)));
            let muted = self.project.mute[tr];
            let icon = if tr == VIDEO { "🎬" } else { "🎵" };
            painter.text(head.left_center() + vec2(8.0, -8.0), Align2::LEFT_CENTER, format!("{icon} {}", TRACK_NAMES[tr]), FontId::proportional(13.0), Color32::from_gray(220));
            painter.text(
                head.left_center() + vec2(8.0, 10.0),
                Align2::LEFT_CENTER,
                if muted { "🔇 kapalı" } else { "🔊 açık" },
                FontId::proportional(11.0),
                if muted { Color32::LIGHT_RED } else { Color32::from_gray(120) },
            );
        }

        // Clips.
        let lanes_area = Rect::from_min_max(pos2(g.x0, g.ruler.bottom()), rect.max);
        let lp = painter.with_clip_rect(lanes_area);
        for c in &self.project.clips {
            let r = g.clip_rect(c);
            if r.right() < g.x0 || r.left() > rect.right() {
                continue;
            }
            let m = &self.project.media[c.media];
            let muted = self.project.mute[c.track];
            let base = if c.track == VIDEO { theme::RED_DARK } else { Color32::from_rgb(58, 55, 61) };
            lp.rect_filled(r, 5.0, if muted { base.gamma_multiply(0.5) } else { base });
            let body = Rect::from_min_max(pos2(r.left() + 1.0, r.top() + 16.0), pos2(r.right() - 1.0, r.bottom() - 1.0));
            let bp = lp.with_clip_rect(body.intersect(lanes_area));

            if c.track == VIDEO {
                if let Some(th) = self.thumbs.get(&c.media).filter(|t| !t.is_empty()) {
                    let s = th[0].1.size_vec2();
                    let tw = (body.height() * s.x / s.y).max(12.0);
                    let mut x = body.left();
                    if x + tw < g.x0 {
                        x += ((g.x0 - x) / tw).floor() * tw;
                    }
                    while x < body.right().min(rect.right()) {
                        let mid = g.t_of(x + tw / 2.0).clamp(c.start, c.end());
                        let src = c.src_at(mid);
                        let tex = th.iter().min_by(|a, b| (a.0 - src).abs().total_cmp(&(b.0 - src).abs())).map(|t| &t.1).unwrap();
                        let tint = if muted { Color32::from_gray(110) } else { Color32::WHITE };
                        bp.image(tex.id(), Rect::from_min_size(pos2(x, body.top()), vec2(tw, body.height())), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), tint);
                        x += tw;
                    }
                }
            } else if let Some(pk) = self.peaks.get(&c.media) {
                let mid = body.center().y;
                let half = body.height() / 2.0 - 1.0;
                let col = Color32::from_rgba_unmultiplied(240, 238, 242, 200);
                let mut x = body.left().max(g.x0);
                let x_end = body.right().min(rect.right());
                while x < x_end {
                    let s0 = c.src_at(g.t_of(x));
                    let s1 = c.src_at(g.t_of(x + 2.0));
                    let i0 = (s0.max(0.0) * PEAKS_PER_SEC) as usize;
                    let i1 = ((s1.max(0.0) * PEAKS_PER_SEC) as usize).max(i0 + 1).min(pk.len());
                    let peak = pk.get(i0..i1).map(|s| s.iter().copied().fold(0.0f32, f32::max)).unwrap_or(0.0);
                    let a = (peak * c.volume).min(1.0) * half;
                    bp.line_segment([pos2(x, mid - a), pos2(x, mid + a.max(0.5))], Stroke::new(2.0_f32,col));
                    x += 2.0;
                }
            }

            // Label strip.
            let mut label = m.name.clone();
            if (c.speed - 1.0).abs() > 1e-3 {
                label = format!("{:.2}x · {label}", c.speed);
            }
            if c.blur > 0.0 {
                label = format!("💨 {label}");
            }
            if c.has_color() {
                label = format!("🎨 {label}");
            }
            if m.has_audio && (c.volume - 1.0).abs() > 0.01 {
                label = format!("{label} · 🔊{:.0}%", c.volume * 100.0);
            }
            let strip = Rect::from_min_max(r.min, pos2(r.right(), r.top() + 16.0));
            let sp = lp.with_clip_rect(strip.shrink2(vec2(4.0, 0.0)).intersect(lanes_area));
            sp.text(pos2(r.left().max(g.x0) + 6.0, strip.center().y), Align2::LEFT_CENTER, label, FontId::proportional(11.5), Color32::WHITE);

            // Selection: frame with grab handles, like the iPhone Photos trimmer.
            if self.selected == Some(c.id) {
                lp.rect_stroke(r, 5.0, Stroke::new(2.5_f32, Color32::WHITE));
                for (x, glyph) in [(r.left(), "‹"), (r.right() - EDGE, "›")] {
                    let h = Rect::from_min_size(pos2(x, r.top()), vec2(EDGE, r.height()));
                    lp.rect_filled(h, 3.0, RED);
                    lp.text(h.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(14.0), Color32::WHITE);
                }
            } else {
                lp.rect_stroke(r, 5.0, Stroke::new(1.0_f32,Color32::from_black_alpha(160)));
            }
        }

        // Playhead.
        let x = g.x_of(self.playhead);
        if x >= g.x0 && x <= rect.right() {
            painter.line_segment([pos2(x, g.ruler.top()), pos2(x, rect.bottom())], Stroke::new(1.5_f32, Color32::WHITE));
            painter.add(egui::Shape::convex_polygon(
                vec![pos2(x - 6.0, g.ruler.top()), pos2(x + 6.0, g.ruler.top()), pos2(x, g.ruler.top() + 9.0)],
                RED,
                Stroke::NONE,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapping() {
        let pts = [0.0, 5.0, 10.0];
        assert_eq!(snap_point(4.9, &pts, 0.2), 5.0);
        assert_eq!(snap_point(4.0, &pts, 0.2), 4.0);
        // a 3 s clip whose end lands near 10 s snaps by its end
        assert!((snap_span(6.95, 3.0, &pts, 0.2) - 7.0).abs() < 1e-9);
    }

    #[test]
    fn ruler_steps_are_readable() {
        assert_eq!(ruler_step(60.0), 2.0);
        assert_eq!(ruler_step(800.0), 0.1);
        assert_eq!(ruler_step(2.0), 60.0);
    }
}
