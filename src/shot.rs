//! Draws the whole window into a PNG without opening one. Used for the picture in the README:
//!
//! `REDITOR_SHOT=docs/screenshot.png REDITOR_OPEN=a.mp4;b.mp4;song.mp3 cargo test --release screenshot -- --ignored`

use crate::app::App;
use crate::ff;
use crate::model::*;
use eframe::egui::{self, epaint, vec2, Color32, Pos2, Rect};
use std::collections::HashMap;
use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

struct Texture {
    size: [usize; 2],
    pixels: Vec<Color32>,
}

/// A small software renderer for egui's triangles.
struct Canvas {
    size: [usize; 2],
    scale: f32,
    pixels: Vec<[f32; 3]>,
    textures: HashMap<egui::TextureId, Texture>,
}

impl Canvas {
    fn upload(&mut self, delta: &egui::TexturesDelta) {
        for (id, d) in &delta.set {
            let (size, pixels) = match &d.image {
                egui::ImageData::Color(c) => (c.size, c.pixels.clone()),
                egui::ImageData::Font(f) => (f.size, f.srgba_pixels(None).collect()),
            };
            match (d.pos, self.textures.get_mut(id)) {
                (Some([x, y]), Some(t)) => {
                    for (row, line) in pixels.chunks_exact(size[0]).enumerate() {
                        let at = (y + row) * t.size[0] + x;
                        t.pixels[at..at + size[0]].copy_from_slice(line);
                    }
                }
                _ => {
                    self.textures.insert(*id, Texture { size, pixels });
                }
            }
        }
    }

    fn sample(t: &Texture, uv: [f32; 2]) -> [f32; 4] {
        let at = |v: f32, n: usize| (v * n as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let (x, y) = (at(uv[0], t.size[0]), at(uv[1], t.size[1]));
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(t.size[0] - 1), (y0 + 1).min(t.size[1] - 1));
        let (fx, fy) = (x.fract(), y.fract());
        let px = |x: usize, y: usize| t.pixels[y * t.size[0] + x].to_array().map(|v| v as f32 / 255.0);
        let (a, b, c, d) = (px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1));
        std::array::from_fn(|i| (a[i] * (1.0 - fx) + b[i] * fx) * (1.0 - fy) + (c[i] * (1.0 - fx) + d[i] * fx) * fy)
    }

    fn draw(&mut self, p: &egui::ClippedPrimitive) {
        let epaint::Primitive::Mesh(m) = &p.primitive else { return };
        let Some(t) = self.textures.get(&m.texture_id) else { return };
        let [w, h] = self.size;
        let k = self.scale;
        let clip = |v: f32, n: usize| (v * k).round().clamp(0.0, n as f32) as usize;
        let (cx0, cx1) = (clip(p.clip_rect.min.x, w), clip(p.clip_rect.max.x, w));
        let (cy0, cy1) = (clip(p.clip_rect.min.y, h), clip(p.clip_rect.max.y, h));
        for tri in m.indices.chunks_exact(3) {
            let v = [0, 1, 2].map(|i| m.vertices[tri[i] as usize]);
            let q = v.map(|v| [v.pos.x * k, v.pos.y * k]);
            let area = (q[1][0] - q[0][0]) * (q[2][1] - q[0][1]) - (q[2][0] - q[0][0]) * (q[1][1] - q[0][1]);
            if area.abs() < 1e-6 {
                continue;
            }
            let range = |i: usize, lo: usize, hi: usize| {
                let (a, b) = (q[0][i].min(q[1][i]).min(q[2][i]), q[0][i].max(q[1][i]).max(q[2][i]));
                (a.floor().max(lo as f32) as usize)..(b.ceil().clamp(0.0, hi as f32) as usize)
            };
            for y in range(1, cy0, cy1) {
                for x in range(0, cx0, cx1) {
                    let c = [x as f32 + 0.5, y as f32 + 0.5];
                    // Weight of each corner; the sign rule draws a shared edge only once.
                    let mut part = [0.0f32; 3];
                    let inside = (0..3).all(|i| {
                        let (mut a, mut b) = (q[(i + 1) % 3], q[(i + 2) % 3]);
                        let flip = (a[1], a[0]) > (b[1], b[0]);
                        if flip {
                            std::mem::swap(&mut a, &mut b);
                        }
                        let e = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
                        let e = if flip { -e } else { e };
                        part[i] = e / area;
                        part[i] > 0.0 || (e == 0.0 && flip)
                    });
                    if !inside {
                        continue;
                    }
                    let mix = |f: &dyn Fn(usize) -> f32| f(0) * part[0] + f(1) * part[1] + f(2) * part[2];
                    let tex = Self::sample(t, [mix(&|i| v[i].uv.x), mix(&|i| v[i].uv.y)]);
                    let col: [f32; 4] = std::array::from_fn(|n| tex[n] * mix(&|i| v[i].color.to_array()[n] as f32 / 255.0));
                    let dst = &mut self.pixels[y * w + x];
                    for n in 0..3 {
                        dst[n] = col[n] + dst[n] * (1.0 - col[3]);
                    }
                }
            }
        }
    }

    fn save(&self, path: &str) {
        let bytes: Vec<u8> = self.pixels.iter().flatten().map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8).collect();
        let mut enc = ff::cmd(ff::ffmpeg())
            .args(["-y", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-video_size", &format!("{}x{}", self.size[0], self.size[1])])
            .args(["-i", "pipe:0", "-frames:v", "1"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        enc.stdin.take().unwrap().write_all(&bytes).unwrap();
        assert!(enc.wait().unwrap().success());
    }
}

#[test]
#[ignore = "makes the README picture"]
fn screenshot() {
    let Ok(out) = std::env::var("REDITOR_SHOT") else { return };
    let files = std::env::var("REDITOR_OPEN").unwrap_or_default();
    let view = std::env::var("REDITOR_VIEW").unwrap_or_default();
    let (size, scale) = (vec2(1440.0, 860.0), 1.25);
    let ctx = egui::Context::default();
    ctx.set_zoom_factor(scale);
    let mut app = App::new(ctx.clone(), files.split(';').filter(|f| !f.is_empty()).map(String::from).collect());
    app.stage(&view);
    let px = [(size.x * scale) as usize, (size.y * scale) as usize];
    let mut canvas = Canvas { size: px, scale, pixels: vec![[0.0; 3]; px[0] * px[1]], textures: HashMap::new() };
    // Thumbnails, waveforms and the preview arrive from other threads.
    let mut shapes = Vec::new();
    for i in 0..240 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(i as f64 / 30.0),
            ..Default::default()
        };
        let o = ctx.run(input, |ctx| app.show(ctx));
        canvas.upload(&o.textures_delta);
        shapes = o.shapes;
        std::thread::sleep(Duration::from_millis(30));
    }
    for p in ctx.tessellate(shapes, scale) {
        canvas.draw(&p);
    }
    canvas.save(&out);
}

impl App {
    /// Puts the window into the state to be pictured.
    fn stage(&mut self, view: &str) {
        self.selected = self.project.track_clips(VIDEO).first().map(|c| c.id);
        self.playhead = 2.0;
        if let Some(c) = self.selected.and_then(|id| self.project.clip_mut(id)) {
            c.blur = 1.0;
            if view == "area" {
                c.keep = Some(DEFAULT_AREA);
            }
        }
        if view == "help" {
            self.selected = None;
        }
        if view == "export" {
            self.open_export();
        }
        self.pps = (900.0 / self.project.duration().max(1.0)) as f32;
    }
}
