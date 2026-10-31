//! Colours from the RED PERSON banner: charcoal background, crimson accent, thin white lines.

use eframe::egui::{self, Color32, Pos2, Rect, Stroke};

pub const RED: Color32 = Color32::from_rgb(232, 21, 72);
pub const RED_DARK: Color32 = Color32::from_rgb(132, 14, 44);
pub const BG: Color32 = Color32::from_rgb(27, 26, 28);
pub const BG_DEEP: Color32 = Color32::from_rgb(19, 18, 20);
pub const SURFACE: Color32 = Color32::from_rgb(35, 34, 37);
pub const SURFACE_HI: Color32 = Color32::from_rgb(46, 44, 48);
pub const LINE: Color32 = Color32::from_rgb(70, 68, 73);
pub const TEXT: Color32 = Color32::from_rgb(234, 232, 236);
pub const TEXT_DIM: Color32 = Color32::from_rgb(140, 137, 145);

pub fn apply(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.extreme_bg_color = BG_DEEP;
    v.faint_bg_color = SURFACE;
    v.code_bg_color = BG_DEEP;
    v.window_stroke = Stroke::new(1.0_f32,LINE);
    v.selection.bg_fill = RED;
    v.selection.stroke = Stroke::new(1.0_f32,Color32::WHITE);
    v.hyperlink_color = RED;
    v.slider_trailing_fill = true;

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = BG;
    w.noninteractive.weak_bg_fill = BG;
    w.noninteractive.bg_stroke = Stroke::new(1.0_f32,LINE);
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32,TEXT_DIM);
    w.inactive.bg_fill = SURFACE_HI;
    w.inactive.weak_bg_fill = SURFACE_HI;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0_f32,TEXT);
    w.hovered.bg_fill = Color32::from_rgb(60, 56, 62);
    w.hovered.weak_bg_fill = Color32::from_rgb(60, 56, 62);
    w.hovered.bg_stroke = Stroke::new(1.0_f32,RED);
    w.hovered.fg_stroke = Stroke::new(1.5_f32,Color32::WHITE);
    w.active.bg_fill = RED_DARK;
    w.active.weak_bg_fill = RED_DARK;
    w.active.bg_stroke = Stroke::new(1.0_f32,RED);
    w.active.fg_stroke = Stroke::new(1.5_f32,Color32::WHITE);
    w.open = w.hovered;
    ctx.set_visuals(v);
}

/// The banner's thin diagonal hatching, drawn inside `r`.
pub fn hatch(painter: &egui::Painter, r: Rect, count: usize, gap: f32, color: Color32) {
    let lean = r.height() * 0.9;
    for i in 0..count {
        let x = r.left() + i as f32 * gap;
        painter.line_segment(
            [Pos2::new(x, r.top()), Pos2::new(x + lean, r.bottom())],
            Stroke::new(1.0_f32, color),
        );
    }
}
