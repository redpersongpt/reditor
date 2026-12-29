//! The timeline: ruler, video and audio layers, clip moving / trimming / Ctrl-stretching (speed).

use crate::app::{App, Snap};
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
        before: Snap,
    },
    Trim {
        id: u64,
        left: bool,
        /// Ctrl held: change speed instead of the used source range (Vegas-style time stretch).
        stretch: bool,
        orig: Clip,
        /// Distance from the pointer to the edge it took hold of, so the edge doesn't jump.
        grab: f64,
        before: Snap,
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
    lanes: Vec<Rect>,
    x0: f32,
    pps: f32,
    scroll: f64,
}

impl Geo {
    fn new(rect: Rect, tracks: usize, pps: f32, scroll: f64) -> Self {
        let ruler = Rect::from_min_size(rect.min, vec2(rect.width(), RULER_H));
        let h = (rect.height() - RULER_H).max(60.0);
        // The video layer is a bit taller than the audio layers.
        let ah = h / (tracks as f32 - 1.0 + 1.6);
        let vh = h - ah * (tracks as f32 - 1.0);
        let lanes = (0..tracks)
            .map(|i| {
                let top = ruler.bottom() + if i == VIDEO { 0.0 } else { vh + ah * (i as f32 - 1.0) };
                Rect::from_min_size(pos2(rect.left(), top), vec2(rect.width(), if i == VIDEO { vh } else { ah }))
            })
            .collect();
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
        let l = self.lanes[c.track.min(self.lanes.len() - 1)];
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
            if ui.button(if self.playing { "⏸" } else { "▶" }).on_hover_text("Play / pause (Space)").clicked() {
                self.toggle_play();
            }
            if ui.button("⏮").on_hover_text("Back to the start (Home)").clicked() {
                self.seek(0.0);
            }
            ui.label(RichText::new(format!("{} / {}", fmt_time(self.playhead), fmt_time(self.project.duration()))).monospace());
            ui.separator();
            if ui.button("✂ Split").on_hover_text("Cuts the clip at the playhead (S)").clicked() {
                self.split();
            }
            if ui.add_enabled(self.selected.is_some(), egui::Button::new("🗑 Delete")).on_hover_text("Deletes the selected clip (Del)").clicked() {
                self.delete_selected(false);
            }
            if ui.button("➕ Audio track").on_hover_text("Adds an empty audio track. Right-click a track's name to delete it.").clicked() {
                self.add_track();
            }
            ui.checkbox(&mut self.snap, "Snap").on_hover_text("Clips stick to each other and to the playhead");
            ui.separator();
            ui.label("🔍");
            let was = self.pps;
            if ui.add(egui::Slider::new(&mut self.pps, 2.0..=800.0).logarithmic(true).show_value(false)).changed() {
                // Zoom around the playhead when it is on screen, else around the left edge.
                let x = (self.playhead - self.scroll) * was as f64;
                if (0.0..self.lane_width as f64).contains(&x) {
                    self.scroll = (self.playhead - x / self.pps as f64).max(0.0);
                }
            }
            if ui.button("Fit").on_hover_text("Shows the whole project").clicked() {
                let d = self.project.duration().max(1.0);
                self.pps = ((self.lane_width as f64 * 0.95) / d).clamp(2.0, 800.0) as f32;
                self.scroll = 0.0;
            }
            ui.separator();
            ui.weak("Drag an edge: trim · Ctrl + edge: speed · Ctrl + wheel: zoom");
        });

        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        self.lane_width = rect.width() - HEADER_W;
        self.lanes_rect = rect;
        let tracks = self.project.tracks();
        let ctrl = ui.input(|i| i.modifiers.command);

        // Zoom (Ctrl+wheel arrives as zoom_delta) and pan.
        if resp.hovered() {
            let (wheel, zoom, hover) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.pointer.hover_pos()));
            let g = Geo::new(rect, tracks, self.pps, self.scroll);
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
        // Dragging against either side scrolls on, so a clip can go further than the window shows.
        let dragging = !matches!(self.drag, Drag::None);
        if let (true, Some(p)) = (dragging, resp.interact_pointer_pos()) {
            let zone = 40.0;
            let push = (p.x - (rect.right() - zone)).max(0.0) - (rect.left() + HEADER_W - p.x).max(0.0);
            if push != 0.0 {
                let dt = ui.input(|i| i.stable_dt).min(0.05);
                self.scroll = (self.scroll + (push.clamp(-80.0, 80.0) * 10.0 * dt / self.pps) as f64).max(0.0);
                ui.ctx().request_repaint();
            }
        }
        // Don't scroll off into emptiness.
        if !dragging {
            self.scroll = self.scroll.min(self.project.duration()).max(0.0);
        }
        // Keep the playhead in view while playing.
        if self.playing {
            let g = Geo::new(rect, tracks, self.pps, self.scroll);
            let x = g.x_of(self.playhead);
            if x > rect.right() - 30.0 || x < g.x0 {
                self.scroll = (self.playhead - 0.1 * self.lane_width as f64 / self.pps as f64).max(0.0);
            }
        }

        let g = Geo::new(rect, tracks, self.pps, self.scroll);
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
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
                self.begin_drag(&g, p, ctrl);
            }
        }
        if resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(p) = resp.interact_pointer_pos() {
                self.update_drag(&g, p);
            }
        }
        if resp.drag_stopped() || (dragging && !ui.input(|i| i.pointer.any_down())) {
            self.end_drag();
        }
        if resp.secondary_clicked() {
            self.menu_track = resp.interact_pointer_pos().and_then(|p| match self.hit(&g, p) {
                Hit::Header(tr) if tr != VIDEO => Some(tr),
                _ => None,
            });
        }
        if let Some(tr) = self.menu_track.filter(|t| *t < tracks) {
            resp.context_menu(|ui| {
                if ui.add_enabled(tracks > 2, egui::Button::new(format!("🗑 Delete {}", track_name(tr)))).clicked() {
                    self.remove_track(tr);
                    self.menu_track = None;
                    ui.close_menu();
                }
            });
        }
        // The layer count may just have changed.
        let g = Geo::new(rect, self.project.tracks(), self.pps, self.scroll);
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
        // The clip under the pointer always wins; just outside one, its edge is still in reach.
        // At a cut two clips touch, and each side of the cut must take hold of its own clip.
        let near = |c: &&Clip| {
            let r = g.clip_rect(c);
            (r.left() - p.x).max(p.x - r.right()).max(0.0)
        };
        let Some(c) = self.project.clips.iter().filter(|c| c.track == tr).min_by(|a, b| near(a).total_cmp(&near(b))) else {
            return Hit::Lane;
        };
        if near(&c) > EDGE * 0.5 {
            return Hit::Lane;
        }
        let r = g.clip_rect(c);
        let edge = EDGE.min(r.width() / 3.0);
        let zone = if p.x - r.left() <= edge {
            Zone::Left
        } else if r.right() - p.x <= edge {
            Zone::Right
        } else {
            Zone::Body
        };
        Hit::Clip(c.id, zone)
    }
    fn begin_drag(&mut self, g: &Geo, p: Pos2, ctrl: bool) {
        match self.hit(g, p) {
            Hit::Clip(id, zone) => {
                let Some(c) = self.project.clip(id).cloned() else { return };
                // Editing under a running preview would restart its decoders on every mouse move.
                if self.playing {
                    self.stop_play();
                }
                self.selected = Some(id);
                let before = self.snap_state();
                let t = g.t_of(p.x);
                self.drag = match zone {
                    Zone::Body => Drag::Move { id, grab: t - c.start, before },
                    Zone::Left => Drag::Trim { id, left: true, stretch: ctrl, grab: t - c.start, orig: c, before },
                    Zone::Right => Drag::Trim { id, left: false, stretch: ctrl, grab: t - c.end(), orig: c, before },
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
            Drag::Trim { id, left, stretch, orig, grab, .. } => {
                let (id, left, stretch, orig, t) = (*id, *left, *stretch, orig.clone(), g.t_of(p.x) - grab);
                self.drag_trim(g, t, id, left, stretch, &orig);
            }
        }
    }

    fn end_drag(&mut self) {
        match std::mem::take(&mut self.drag) {
            Drag::Move { before, .. } | Drag::Trim { before, .. } if before.0 != self.project.clips => self.push_undo(before),
            _ => {}
        }
    }

    fn drag_move(&mut self, g: &Geo, p: Pos2, id: u64, grab: f64) {
        let Some(c) = self.project.clip(id).cloned() else { return };
        // Sound moves between audio layers. A video stays on its layer: slipping a few pixels too
        // low must not turn it into sound only.
        let track = g.track_at(p.y).filter(|tr| (*tr == VIDEO) == (c.track == VIDEO)).unwrap_or(c.track);
        let dur = c.dur();
        let mut start = (g.t_of(p.x) - grab).max(0.0);
        if self.snap {
            start = snap_span(start, dur, &self.snap_targets(id), g.snap_tol()).max(0.0);
        }
        let start = self.project.on_frame(start);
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

    /// Edges of the other clips, the start, and the playhead.
    fn snap_targets(&self, id: u64) -> Vec<f64> {
        let mut v = self.project.snap_points(id);
        v.push(self.playhead);
        v
    }

    fn drag_trim(&mut self, g: &Geo, t: f64, id: u64, left: bool, stretch: bool, orig: &Clip) {
        let media_dur = self.project.media[orig.media].duration;
        let (prev_end, next_start) = self.project.neighbors(orig.track, id, orig.start);
        let mut t = t;
        if self.snap {
            t = snap_point(t, &self.snap_targets(id), g.snap_tol());
        }
        let t = self.project.on_frame(t);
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
            painter.text(head.left_center() + vec2(8.0, -7.0), Align2::LEFT_CENTER, format!("{icon} {}", track_name(tr)), FontId::proportional(13.0), Color32::from_gray(220));
            painter.text(
                head.left_center() + vec2(8.0, 8.0),
                Align2::LEFT_CENTER,
                if muted { "🔇 off" } else { "🔊 on" },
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

    // ---- The real timeline widget, driven with real pointer events. ----

    struct Rig {
        ctx: egui::Context,
        app: App,
        time: f64,
        mods: egui::Modifiers,
        out: Vec<egui::Shape>,
    }

    impl Rig {
        /// Two video files back to back (0..10, 10..20) and a song (0..30) on the first audio layer.
        fn new() -> Rig {
            let ctx = egui::Context::default();
            let mut app = App::new(ctx.clone(), vec![]);
            let v = app.project.add_media(crate::model::tests::media(10.0, true));
            let a = app.project.add_media(crate::model::tests::media(30.0, false));
            app.project.append_clip(v, VIDEO);
            app.project.append_clip(v, VIDEO);
            app.project.append_clip(a, 1);
            app.pps = 30.0;
            app.snap = false;
            let mut r = Rig { ctx, app, time: 0.0, mods: Default::default(), out: vec![] };
            r.frame(vec![]);
            r.frame(vec![]);
            r
        }
        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 300.0))),
                time: Some(self.time),
                modifiers: self.mods,
                events,
                ..Default::default()
            };
            let ctx = self.ctx.clone();
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| self.app.timeline_ui(ui));
            });
            self.out = out.shapes.into_iter().map(|s| s.shape).collect();
        }
        fn at(&self, t: f64, track: usize) -> Pos2 {
            let g = self.geo();
            pos2(g.x_of(t), g.lanes[track].center().y)
        }
        fn geo(&self) -> Geo {
            Geo::new(self.app.lanes_rect, self.app.project.tracks(), self.app.pps, self.app.scroll)
        }
        fn button(&mut self, pos: Pos2, pressed: bool, button: egui::PointerButton) {
            let modifiers = self.mods;
            self.frame(vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button, pressed, modifiers }]);
        }
        fn drag(&mut self, from: Pos2, to: Pos2) {
            self.button(from, true, egui::PointerButton::Primary);
            for k in 1..=10 {
                self.frame(vec![egui::Event::PointerMoved(from + (to - from) * (k as f32 / 10.0))]);
            }
            self.button(to, false, egui::PointerButton::Primary);
            self.frame(vec![]);
        }
        fn clips(&self, track: usize) -> Vec<Clip> {
            self.app.project.track_clips(track).into_iter().cloned().collect()
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.03
    }

    #[test]
    fn each_side_of_a_cut_grabs_its_own_clip() {
        // 3 px left of the cut must trim the first clip, 3 px right of it the second, whatever
        // order the clips are stored in
        for reverse in [false, true] {
            let mut r = Rig::new();
            if reverse {
                r.app.project.clips.reverse();
            }
            let cut = r.at(10.0, VIDEO);
            r.drag(cut - vec2(3.0, 0.0), cut - vec2(3.0 + 60.0, 0.0));
            let c = r.clips(VIDEO);
            assert!(close(c[0].end(), 8.0), "first clip ends at {}", c[0].end());
            assert!(close(c[1].start, 10.0) && close(c[1].src_in, 0.0), "second clip untouched");
            r.app.do_undo();
            let cut = r.at(10.0, VIDEO);
            r.drag(cut + vec2(3.0, 0.0), cut + vec2(3.0 + 60.0, 0.0));
            let c = r.clips(VIDEO);
            assert!(close(c[0].end(), 10.0), "first clip untouched");
            assert!(close(c[1].start, 12.0) && close(c[1].src_in, 2.0) && close(c[1].end(), 20.0));
        }
    }

    #[test]
    fn moving_a_clip_keeps_it_whole_and_undoes_in_one_step() {
        let mut r = Rig::new();
        r.drag(r.at(15.0, VIDEO), r.at(18.0, VIDEO));
        let c = r.clips(VIDEO);
        assert!(close(c[1].start, 13.0) && close(c[1].dur(), 10.0), "{:?}", c[1]);
        // on the frame grid
        assert!((c[1].start * 60.0 - (c[1].start * 60.0).round()).abs() < 1e-6);
        assert_eq!(r.app.undo.len(), 1);
        r.app.do_undo();
        assert!(close(r.clips(VIDEO)[1].start, 10.0));
        r.app.do_redo();
        assert!(close(r.clips(VIDEO)[1].start, 13.0));
    }

    #[test]
    fn a_video_dragged_too_low_stays_a_video() {
        let mut r = Rig::new();
        r.drag(r.at(15.0, VIDEO), r.at(18.0, 2));
        assert_eq!(r.clips(VIDEO).len(), 2);
        assert!(close(r.clips(VIDEO)[1].start, 13.0));
        // sound does change layers
        r.drag(r.at(5.0, 1), r.at(5.0, 2));
        assert!(r.clips(1).is_empty() && r.clips(2).len() == 1);
    }

    #[test]
    fn ctrl_drag_stretches() {
        let mut r = Rig::new();
        r.mods = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        r.drag(r.at(20.0, VIDEO) - vec2(2.0, 0.0), r.at(15.0, VIDEO) - vec2(2.0, 0.0));
        let c = r.clips(VIDEO);
        assert!((c[1].speed - 2.0).abs() < 0.02 && close(c[1].src_len(), 10.0), "{:?}", c[1]);
    }

    #[test]
    fn moving_snaps_to_the_playhead() {
        let mut r = Rig::new();
        r.app.snap = true;
        r.app.seek(23.0);
        r.drag(r.at(15.0, VIDEO), r.at(15.0 + 12.9, VIDEO)); // start would land at 22.9
        assert!((r.clips(VIDEO)[1].start - 23.0).abs() < 1e-6, "{}", r.clips(VIDEO)[1].start);
    }

    #[test]
    fn dragging_to_the_window_edge_scrolls_on() {
        let mut r = Rig::new();
        let from = r.at(15.0, VIDEO);
        let edge = pos2(1190.0, from.y);
        r.button(from, true, egui::PointerButton::Primary);
        for _ in 0..90 {
            r.frame(vec![egui::Event::PointerMoved(edge)]);
        }
        r.button(edge, false, egui::PointerButton::Primary);
        assert!(r.app.scroll > 3.0, "scroll {}", r.app.scroll);
        assert!(r.clips(VIDEO)[1].start > 33.0, "start {}", r.clips(VIDEO)[1].start);
    }

    #[test]
    fn click_selects_and_seeks_then_split_cuts_there() {
        let mut r = Rig::new();
        let p = r.at(4.0, VIDEO);
        r.button(p, true, egui::PointerButton::Primary);
        r.button(p, false, egui::PointerButton::Primary);
        assert!(close(r.app.playhead, 4.0));
        r.app.split();
        assert_eq!(r.clips(VIDEO).len(), 3);
        assert_eq!(r.clips(1).len(), 1, "the song is not cut when a video is selected");
        // the first piece is still selected; moving on and cutting again must stay on the video
        r.app.seek(7.0);
        r.app.split();
        assert_eq!((r.clips(VIDEO).len(), r.clips(1).len()), (4, 1));
        // cutting where there is already a cut does nothing and leaves no empty undo step
        let steps = r.app.undo.len();
        r.app.split();
        assert_eq!((r.clips(VIDEO).len(), r.app.undo.len()), (4, steps));
        // with nothing selected every layer is cut
        r.app.selected = None;
        r.app.seek(8.0);
        r.app.split();
        assert_eq!((r.clips(VIDEO).len(), r.clips(1).len()), (5, 2));
    }

    #[test]
    fn layers_can_be_added_removed_and_undone() {
        let mut r = Rig::new();
        r.app.add_track();
        r.frame(vec![]);
        assert_eq!(r.app.project.tracks(), 4);
        r.drag(r.at(5.0, 1), r.at(5.0, 3));
        assert_eq!(r.clips(3).len(), 1);
        r.app.remove_track(3);
        r.frame(vec![]);
        assert_eq!((r.app.project.tracks(), r.clips(1).len()), (3, 0));
        r.app.do_undo();
        r.frame(vec![]);
        assert_eq!((r.app.project.tracks(), r.clips(3).len()), (4, 1));
        while r.app.project.add_audio_track().is_some() {}
        r.frame(vec![]);
        assert!(r.geo().lanes.last().unwrap().height() > 25.0 && r.geo().lanes.last().unwrap().bottom() <= 300.0);
    }

    #[test]
    fn right_click_on_a_layer_name_offers_to_delete_it() {
        let mut r = Rig::new();
        let p = pos2(r.app.lanes_rect.left() + 30.0, r.at(0.0, 2).y);
        r.button(p, true, egui::PointerButton::Secondary);
        r.button(p, false, egui::PointerButton::Secondary);
        r.frame(vec![]);
        r.frame(vec![]);
        fn has(s: &egui::Shape, text: &str) -> bool {
            match s {
                egui::Shape::Text(t) => t.galley.text().contains(text),
                egui::Shape::Vec(v) => v.iter().any(|s| has(s, text)),
                _ => false,
            }
        }
        assert!(r.out.iter().any(|s| has(s, "Delete Audio 2")));
    }
}
