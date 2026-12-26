//! RSMB-style motion blur: finds how every part of the picture moves between frames, then
//! smears each pixel along its own motion path. Things that stand still (HUD, the gun) stay sharp.

use crate::frame::Frame;
use std::sync::OnceLock;

const BLOCK: usize = 8;
const STEP: usize = 4;
/// Coarsest-level search radius, in that level's pixels.
const SEARCH: i32 = 8;
/// Motion search runs on a copy about this wide.
const FLOW_W: usize = 640;

/// Plain square root; `hypot` is a library call that is far too slow per pixel.
fn len(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

struct Gray {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Gray {
    fn half(&self) -> Gray {
        let (w, h) = (self.w / 2, self.h / 2);
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            let (a, b) = (&self.px[2 * y * self.w..], &self.px[(2 * y + 1) * self.w..]);
            px.extend((0..w).map(|x| ((a[2 * x] as u16 + a[2 * x + 1] as u16 + b[2 * x] as u16 + b[2 * x + 1] as u16 + 2) / 4) as u8));
        }
        Gray { w, h, px }
    }
}

/// Brightness pyramid of a frame, finest level first.
pub struct Pyramid {
    levels: Vec<Gray>,
    /// Frame pixels per finest-level pixel.
    div: usize,
}

impl Pyramid {
    fn new(f: &Frame) -> Pyramid {
        let div = f.w.div_ceil(FLOW_W).max(1);
        let (w, h) = ((f.w / div).max(1), (f.h / div).max(1));
        let y = f.y();
        let mut px = Vec::with_capacity(w * h);
        let mut sums = vec![0u32; w];
        let n = (div * div * 4) as u32;
        for j in 0..h {
            sums.fill(0);
            for row in 0..div {
                let line = &y[(j * div + row) * f.w..][..w * div];
                for (s, c) in sums.iter_mut().zip(line.chunks_exact(div)) {
                    *s += c.iter().map(|v| *v as u32).sum::<u32>();
                }
            }
            px.extend(sums.iter().map(|s| (s / n).min(255) as u8));
        }
        let mut levels = vec![Gray { w, h, px }];
        while levels.len() < 5 {
            let l = levels.last().unwrap();
            if l.w < 80 || l.h < 80 {
                break;
            }
            let next = l.half();
            levels.push(next);
        }
        Pyramid { levels, div }
    }
}

/// A frame plus its lazily built pyramid, shared by the neighbours that search against it.
pub struct Source {
    pub frame: Frame,
    pyr: OnceLock<Pyramid>,
}

impl Source {
    pub fn new(frame: Frame) -> Self {
        Source { frame, pyr: OnceLock::new() }
    }
    fn pyr(&self) -> &Pyramid {
        self.pyr.get_or_init(|| Pyramid::new(&self.frame))
    }
}

/// Motion of a frame's blocks towards another frame.
struct Flow {
    gw: usize,
    gh: usize,
    /// Finest-level pixels.
    v: Vec<[f32; 2]>,
    /// Share of blocks that were found again in the other frame.
    matched: f32,
    /// Mean absolute brightness difference per pixel without following the motion.
    still_err: f32,
}

fn sad(a: &Gray, ax: usize, ay: usize, b: &Gray, dx: i32, dy: i32) -> u32 {
    let (bx, by) = (ax as i32 + dx, ay as i32 + dy);
    let (bw, bh) = (b.w as i32, b.h as i32);
    let n = BLOCK as i32;
    if bx >= 0 && by >= 0 && bx + n <= bw && by + n <= bh {
        let mut s = 0u32;
        for r in 0..BLOCK {
            let pa = &a.px[(ay + r) * a.w + ax..][..BLOCK];
            let pb = &b.px[(by as usize + r) * b.w + bx as usize..][..BLOCK];
            s += pa.iter().zip(pb).map(|(x, y)| x.abs_diff(*y) as u32).sum::<u32>();
        }
        return s;
    }
    // Partly off screen: compare what is visible and scale up.
    let (x0, x1) = (bx.max(0), (bx + n).min(bw));
    let (y0, y1) = (by.max(0), (by + n).min(bh));
    if x1 <= x0 || y1 <= y0 {
        return u32::MAX / 4;
    }
    let seen = ((x1 - x0) * (y1 - y0)) as u32;
    if seen * 4 < (n * n) as u32 {
        return u32::MAX / 4;
    }
    let mut s = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = a.px[(y - dy) as usize * a.w + (x - dx) as usize];
            s += p.abs_diff(b.px[y as usize * b.w + x as usize]) as u32;
        }
    }
    s * (n * n) as u32 / seen
}

fn grid(g: &Gray) -> (usize, usize) {
    (g.w.div_ceil(STEP).max(1), g.h.div_ceil(STEP).max(1))
}

/// Top-left corner of the block centred on grid point `i`.
fn origin(i: usize, size: usize) -> usize {
    (i * STEP).saturating_sub(BLOCK / 2 - STEP / 2).min(size.saturating_sub(BLOCK))
}

fn median3x3(v: &[[i32; 2]], gw: usize, gh: usize) -> Vec<[i32; 2]> {
    let mut out = Vec::with_capacity(v.len());
    for y in 0..gh {
        for x in 0..gw {
            let mut a = [[0i32; 9]; 2];
            let mut n = 0;
            for j in y.saturating_sub(1)..(y + 2).min(gh) {
                for i in x.saturating_sub(1)..(x + 2).min(gw) {
                    let c = v[j * gw + i];
                    a[0][n] = c[0];
                    a[1][n] = c[1];
                    n += 1;
                }
            }
            a[0][..n].sort_unstable();
            a[1][..n].sort_unstable();
            out.push([a[0][n / 2], a[1][n / 2]]);
        }
    }
    out
}

fn find_flow(from: &Pyramid, to: &Pyramid) -> Flow {
    // Cost of straying one pixel from the expected motion; keeps flat areas moving with their surroundings.
    const LAMBDA: u32 = 6;
    let top = from.levels.len() - 1;
    let mut field: Vec<[i32; 2]> = Vec::new();
    let mut field_w = 0usize;
    let mut field_h = 0usize;
    for l in (0..=top).rev() {
        let (a, b) = (&from.levels[l], &to.levels[l]);
        if a.w < BLOCK || a.h < BLOCK {
            let (gw, gh) = grid(a);
            (field, field_w, field_h) = (vec![[0, 0]; gw * gh], gw, gh);
            continue;
        }
        let (gw, gh) = grid(a);
        let cost = |ax: usize, ay: usize, d: [i32; 2], p: [i32; 2]| {
            sad(a, ax, ay, b, d[0], d[1]) + LAMBDA * (d[0].abs_diff(p[0]) + d[1].abs_diff(p[1]))
        };
        // The camera's own movement: worth trying everywhere.
        let main = if field.is_empty() {
            [0, 0]
        } else {
            let mid = |k: usize| {
                let mut c: Vec<i32> = field.iter().map(|v| v[k]).collect();
                *c.select_nth_unstable(field.len() / 2).1 * 2
            };
            [mid(0), mid(1)]
        };
        let mut cur = Vec::with_capacity(gw * gh);
        for gy in 0..gh {
            for gx in 0..gw {
                let (ax, ay) = (origin(gx, a.w), origin(gy, a.h));
                if l == top {
                    let mut best = ([0, 0], cost(ax, ay, [0, 0], [0, 0]));
                    for dy in -SEARCH..=SEARCH {
                        for dx in -SEARCH..=SEARCH {
                            let c = cost(ax, ay, [dx, dy], [0, 0]);
                            if c < best.1 {
                                best = ([dx, dy], c);
                            }
                        }
                    }
                    cur.push(best.0);
                    continue;
                }
                // Candidates: what the coarser level found here and next door, and standing still.
                let (cx, cy) = ((gx / 2).min(field_w - 1), (gy / 2).min(field_h - 1));
                let up = |x: usize, y: usize| field[y * field_w + x].map(|c| c * 2);
                let pred = up(cx, cy);
                let mut best = (pred, cost(ax, ay, pred, pred));
                let mut last = pred;
                let mut consider = |d: [i32; 2], best: &mut ([i32; 2], u32)| {
                    if d != last && d != best.0 {
                        let c = cost(ax, ay, d, pred);
                        if c < best.1 {
                            *best = (d, c);
                        }
                    }
                    last = d;
                };
                consider([0, 0], &mut best);
                consider(main, &mut best);
                for y in cy.saturating_sub(1)..(cy + 2).min(field_h) {
                    for x in cx.saturating_sub(1)..(cx + 2).min(field_w) {
                        consider(up(x, y), &mut best);
                    }
                }
                cur.push(refine(best, |d| cost(ax, ay, d, pred)));
            }
        }
        // Let good matches spread to neighbours that got stuck on a wrong one.
        let mid = median3x3(&cur, gw, gh);
        let mut next = Vec::with_capacity(cur.len());
        for gy in 0..gh {
            for gx in 0..gw {
                let (ax, ay) = (origin(gx, a.w), origin(gy, a.h));
                let pred = mid[gy * gw + gx];
                let own = cur[gy * gw + gx];
                let mut best = (pred, cost(ax, ay, pred, pred));
                let c = cost(ax, ay, own, pred);
                if c < best.1 {
                    best = (own, c);
                }
                next.push(if best.0 == pred { refine(best, |d| cost(ax, ay, d, pred)) } else { best.0 });
            }
        }
        (field, field_w, field_h) = (next, gw, gh);
    }

    let (a, b) = (&from.levels[0], &to.levels[0]);
    let field = median3x3(&field, field_w, field_h);
    let mut v = Vec::with_capacity(field.len());
    let (mut matched, mut still) = (0usize, 0u64);
    if a.w >= BLOCK && a.h >= BLOCK {
        for gy in 0..field_h {
            for gx in 0..field_w {
                let (ax, ay) = (origin(gx, a.w), origin(gy, a.h));
                let d = field[gy * field_w + gx];
                let c = sad(a, ax, ay, b, d[0], d[1]);
                let here = sad(a, ax, ay, b, 0, 0);
                matched += (c < 9 * (BLOCK * BLOCK) as u32 || c as u64 * 5 < here as u64 * 2) as usize;
                still += here as u64;
                // Sub-pixel position from a parabola through the neighbouring costs.
                let sub = |m: u32, p: u32| {
                    let (m, c, p) = (m as f32, c as f32, p as f32);
                    let k = m + p - 2.0 * c;
                    if k > 8.0 { ((m - p) / (2.0 * k)).clamp(-0.5, 0.5) } else { 0.0 }
                };
                let sx = sub(sad(a, ax, ay, b, d[0] - 1, d[1]), sad(a, ax, ay, b, d[0] + 1, d[1]));
                let sy = sub(sad(a, ax, ay, b, d[0], d[1] - 1), sad(a, ax, ay, b, d[0], d[1] + 1));
                v.push([d[0] as f32 + sx, d[1] as f32 + sy]);
            }
        }
    } else {
        v = vec![[0.0; 2]; field.len()];
    }
    let n = (v.len() * BLOCK * BLOCK) as f32;
    Flow { gw: field_w, gh: field_h, matched: matched as f32 / v.len().max(1) as f32, still_err: still as f32 / n, v }
}

/// Walks downhill one pixel at a time.
fn refine(mut best: ([i32; 2], u32), cost: impl Fn([i32; 2]) -> u32) -> [i32; 2] {
    for _ in 0..6 {
        let at = best.0;
        for d in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
            let t = [at[0] + d[0], at[1] + d[1]];
            let c = cost(t);
            if c < best.1 {
                best = (t, c);
            }
        }
        if best.0 == at {
            break;
        }
    }
    best.0
}

impl Flow {
    /// A hard cut or flash: nothing in the other frame matches, so its motion means nothing.
    fn is_cut(&self) -> bool {
        self.still_err > 12.0 && self.matched < 0.4
    }
    /// The same picture twice (recorder repeated a frame).
    fn is_repeat(&self) -> bool {
        self.still_err < 0.25
    }
    fn mirrored(&self) -> Vec<[f32; 2]> {
        self.v.iter().map(|v| [-v[0], -v[1]]).collect()
    }
}

/// Per-pixel motion paths for one frame: half the exposure forwards, half backwards.
struct Paths {
    gw: usize,
    gh: usize,
    /// Frame pixels between grid points, and the position of grid point 0.
    cell: f32,
    offset: f32,
    /// Forward x, forward y, backward x, backward y, in frame pixels.
    v: Vec<[f32; 4]>,
    /// Half-exposure streak length at each grid point.
    mag: Vec<f32>,
    /// Which neighbours carry real information (not a cut, not a repeat).
    use_next: bool,
    use_prev: bool,
}

impl Paths {
    /// Interpolated grid row for frame row `y`.
    fn row(&self, y: f32, out: &mut Vec<[f32; 4]>) {
        let g = ((y - self.offset) / self.cell).clamp(0.0, (self.gh - 1) as f32);
        let j = g as usize;
        let t = g - j as f32;
        let (a, b) = (&self.v[j * self.gw..][..self.gw], &self.v[(j + 1).min(self.gh - 1) * self.gw..][..self.gw]);
        out.clear();
        out.extend(a.iter().zip(b).map(|(a, b)| std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t)));
    }
    fn at(&self, row: &[[f32; 4]], x: f32) -> [f32; 4] {
        let g = ((x - self.offset) / self.cell).clamp(0.0, (self.gw - 1) as f32);
        let i = g as usize;
        let t = g - i as f32;
        let (a, b) = (row[i], row[(i + 1).min(self.gw - 1)]);
        std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t)
    }
}

fn paths(prev: Option<&Source>, cur: &Source, next: Option<&Source>, amount: f32) -> Option<Paths> {
    let flow = |o: Option<&Source>| o.map(|o| find_flow(cur.pyr(), o.pyr())).filter(|f| !f.is_cut());
    let (mut f, mut b) = (flow(next), flow(prev));
    // A repeated frame on one side would halve the blur for a moment; use the other side instead.
    if let (Some(ff), Some(bb)) = (&f, &b) {
        match (ff.is_repeat(), bb.is_repeat()) {
            (true, false) => f = None,
            (false, true) => b = None,
            _ => {}
        }
    }
    let (use_next, use_prev) = (f.is_some(), b.is_some());
    let (gw, gh) = f.as_ref().or(b.as_ref()).map(|x| (x.gw, x.gh))?;
    let fv = f.as_ref().map(|x| x.v.clone()).unwrap_or_else(|| b.as_ref().unwrap().mirrored());
    let bv = b.as_ref().map(|x| x.v.clone()).unwrap_or_else(|| f.as_ref().unwrap().mirrored());
    let div = cur.pyr().div as f32;
    let k = div * amount * 0.5;
    let raw: Vec<[f32; 4]> = fv.iter().zip(&bv).map(|(f, b)| [f[0] * k, f[1] * k, b[0] * k, b[1] * k]).collect();
    // Smooth away block edges and jitter, which would show as ripples in long streaks.
    let mut v: Vec<[f32; 4]> = raw;
    for _ in 0..2 {
        let from = std::mem::take(&mut v);
        for y in 0..gh {
            for x in 0..gw {
                let mut s = [0f32; 4];
                let mut n = 0.0;
                for j in y.saturating_sub(1)..(y + 2).min(gh) {
                    for i in x.saturating_sub(1)..(x + 2).min(gw) {
                        let w = if i == x && j == y { 4.0 } else { 1.0 };
                        for (s, r) in s.iter_mut().zip(from[j * gw + i]) {
                            *s += r * w;
                        }
                        n += w;
                    }
                }
                v.push(s.map(|c| c / n));
            }
        }
    }
    let mag = v.iter().map(|p| len(p[0], p[1]).max(len(p[2], p[3]))).collect::<Vec<f32>>();
    if mag.iter().all(|m| *m < 0.3) {
        return None;
    }
    // Grid point i sits in the middle of its block.
    Some(Paths { gw, gh, cell: STEP as f32 * div, offset: STEP as f32 / 2.0 * div, v, mag, use_next, use_prev })
}

/// 0..=255: how surely a pixel belongs to something standing still on top of a moving picture
/// (HUD text, crosshair): it matches its neighbours in time in place, but not along the motion.
fn still_mask(prev: Option<&Source>, cur: &Source, next: Option<&Source>, p: &Paths) -> Vec<u8> {
    let (w, h) = (cur.frame.w, cur.frame.h);
    let y0 = cur.frame.y();
    let (next, prev) = (next.filter(|_| p.use_next), prev.filter(|_| p.use_prev));
    // One neighbour alone is weaker evidence, so it has to match more closely.
    let same = if next.is_some() && prev.is_some() { 24 } else { 10 };
    let mut raw = vec![0u8; w * h];
    let mut row = Vec::new();
    for y in 0..h {
        p.row(y as f32, &mut row);
        for x in 0..w {
            let m = p.at(&row, x as f32);
            if len(m[0], m[1]).max(len(m[2], m[3])) < 1.0 {
                continue;
            }
            let c = y0[y * w + x];
            // Shadows look alike wherever they move, which would leave dark specks in the blur.
            if c < 280 {
                continue;
            }
            let (mut still, mut moved) = (0u32, u32::MAX);
            for (o, dx, dy) in [(next, m[0], m[1]), (prev, m[2], m[3])] {
                let Some(o) = o else { continue };
                let q = o.frame.y();
                still = still.max(c.abs_diff(q[y * w + x]) as u32);
                if still >= same {
                    break;
                }
                // Several distances, because letters repeat and one step can land on the next stroke.
                let l = len(dx, dy).max(0.01);
                let along = [4.0, 7.0, 11.0]
                    .iter()
                    .map(|d| {
                        let (tx, ty) = (x as f32 + dx * d / l, y as f32 + dy * d / l);
                        let (tx, ty) = (tx.clamp(0.0, (w - 1) as f32) as usize, ty.clamp(0.0, (h - 1) as f32) as usize);
                        c.abs_diff(q[ty * w + tx]) as u32
                    })
                    .max()
                    .unwrap_or(0);
                moved = moved.min(along);
            }
            // 10-bit levels: unchanged within noise in place, clearly different along the path.
            if moved != u32::MAX && still < same && moved > 40 {
                raw[y * w + x] = 255;
            }
        }
    }
    drop_small(&mut raw, w, h, w * w / 220_000);
    // Single hits are chance; HUD elements come in clusters. 5x5 vote, separable running sums.
    let mut tmp = vec![0u16; w * h];
    for y in 0..h {
        let r = &raw[y * w..][..w];
        for x in 0..w {
            let mut s = 0u16;
            for v in &r[x.saturating_sub(2)..(x + 3).min(w)] {
                s += (*v != 0) as u16;
            }
            tmp[y * w + x] = s;
        }
    }
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        for j in y.saturating_sub(2)..(y + 3).min(h) {
            for (o, t) in out[y * w..][..w].iter_mut().zip(&tmp[j * w..][..w]) {
                *o += *t as u8;
            }
        }
        for o in &mut out[y * w..][..w] {
            *o = ((*o as i32 - 5) * 42).clamp(0, 255) as u8;
        }
    }
    out
}

/// Clears connected groups of fewer than `least` pixels: text strokes and reticles are longer
/// than that, spots that look unchanged by coincidence are not.
fn drop_small(raw: &mut [u8], w: usize, h: usize, least: usize) {
    const SEEN: u8 = 1;
    let mut group = Vec::new();
    for start in 0..raw.len() {
        if raw[start] != 255 {
            continue;
        }
        group.clear();
        group.push(start);
        raw[start] = SEEN;
        let mut k = 0;
        while k < group.len() {
            let (x, y) = (group[k] % w, group[k] / w);
            k += 1;
            for j in y.saturating_sub(1)..(y + 2).min(h) {
                for i in x.saturating_sub(1)..(x + 2).min(w) {
                    if raw[j * w + i] == 255 {
                        raw[j * w + i] = SEEN;
                        group.push(j * w + i);
                    }
                }
            }
        }
        if group.len() < least {
            for g in &group {
                raw[*g] = 0;
            }
        }
    }
}

/// One plane being blurred. Long streaks are built in two passes, a short smear followed by a
/// row of widely spaced samples of it, which gives the same streak for a fraction of the reads.
struct Smear<'a> {
    p: &'a Paths,
    mask: &'a [u8],
    mask_w: usize,
    w: usize,
    h: usize,
    /// Frame pixels per plane pixel (2 for chroma).
    sub: usize,
    /// Plane column / row to motion grid column / row start.
    col: Vec<u32>,
    line: Vec<u32>,
}

/// Samples in the short and in the wide pass for a streak `len` pixels long.
fn sampling(len: f32) -> (usize, usize) {
    let n = len / 1.5;
    if n <= 9.0 {
        (1, (n as usize + 1).max(2))
    } else {
        let wide = (n.sqrt() as usize + 1).min(14);
        (((n / wide as f32) as usize + 1).min(14), wide)
    }
}

impl<'a> Smear<'a> {
    fn new(p: &'a Paths, mask: &'a [u8], mask_w: usize, w: usize, h: usize, sub: usize) -> Self {
        let cell = |i: usize, n: usize| ((((i * sub) as f32 - p.offset) / p.cell + 0.5).max(0.0) as usize).min(n - 1);
        let col = (0..w).map(|x| cell(x, p.gw) as u32).collect();
        let line = (0..h).map(|y| (cell(y, p.gh) * p.gw) as u32).collect();
        Smear { p, mask, mask_w, w, h, sub, col, line }
    }

    /// Adds the pixels at `(tx, ty)`, `dist` away from the one being filled. Something slower
    /// than its distance can't have swept over this pixel, so it counts for little; neither do
    /// HUD pixels, which would otherwise leave trails.
    #[inline(always)]
    fn add<const N: usize>(&self, px: &[&[u16]; N], tx: f32, ty: f32, dist: f32, fine: bool, acc: &mut [f32; N], total: &mut f32) {
        let (w, h) = (self.w, self.h);
        if !(tx >= 0.0 && ty >= 0.0 && tx <= (w - 1) as f32 && ty <= (h - 1) as f32) {
            return;
        }
        let (nx, ny) = ((tx + 0.5) as usize, (ty + 0.5) as usize);
        let reach = self.p.mag[(self.line[ny] + self.col[nx]) as usize] / self.sub as f32 + 0.75;
        let q = if reach >= dist { 1.0 } else { reach / dist };
        let seen = 255 - self.mask[ny * self.sub * self.mask_w + nx * self.sub];
        let wt = q * q * seen as f32 * (1.0 / 255.0);
        if fine {
            let (x0, y0) = (tx as usize, ty as usize);
            let (ax, ay) = (tx - x0 as f32, ty - y0 as f32);
            let (dx, dy) = ((x0 + 1 < w) as usize, if y0 + 1 < h { w } else { 0 });
            let i = y0 * w + x0;
            for (a, q) in acc.iter_mut().zip(px) {
                let t = q[i] as f32 * (1.0 - ax) + q[i + dx] as f32 * ax;
                let b = q[i + dy] as f32 * (1.0 - ax) + q[i + dy + dx] as f32 * ax;
                *a += (t + (b - t) * ay) * wt;
            }
        } else {
            for (a, q) in acc.iter_mut().zip(px) {
                *a += q[ny * w + nx] as f32 * wt;
            }
        }
        *total += wt;
    }

    fn pass<const N: usize>(&self, wide: bool, px: [&[u16]; N], mut out: [&mut [u16]; N]) {
        let s = self.sub as f32;
        let (w, h) = (self.w, self.h);
        let mut row = Vec::new();
        for y in 0..h {
            self.p.row((y * self.sub) as f32 + (s - 1.0) * 0.5, &mut row);
            for x in 0..w {
                let i = y * w + x;
                let m = self.p.at(&row, (x * self.sub) as f32 + (s - 1.0) * 0.5);
                let keep = self.mask[y * self.sub * self.mask_w + x * self.sub];
                let (f, b) = ([m[0] / s, m[1] / s], [m[2] / s, m[3] / s]);
                let (lf, lb) = (len(f[0], f[1]), len(b[0], b[1]));
                let long = lf + lb;
                let (short_n, wide_n) = sampling(long);
                if long < 0.7 || keep > 250 || (!wide && short_n < 2) {
                    for (o, q) in out.iter_mut().zip(&px) {
                        o[i] = q[i];
                    }
                    continue;
                }
                // The pixel itself always counts a little, so there is something to divide by.
                let mut acc: [f32; N] = std::array::from_fn(|k| px[k][i] as f32 * 0.02);
                let mut total = 0.02f32;
                let gap = long / wide_n as f32;
                let (fx, fy) = (x as f32, y as f32);
                if wide {
                    let fine = long < if self.sub == 1 { 24.0 } else { 4.0 };
                    for k in 0..wide_n {
                        let at = (k as f32 + 0.5) * gap - lb;
                        let (d, l) = if at >= 0.0 { (f, lf) } else { (b, lb) };
                        let r = at.abs() / l.max(1e-3);
                        self.add(&px, fx + d[0] * r, fy + d[1] * r, at.abs(), fine, &mut acc, &mut total);
                    }
                } else {
                    let (dx, dy) = ((f[0] - b[0]) / long, (f[1] - b[1]) / long);
                    let step = gap / short_n as f32;
                    for k in 0..short_n {
                        let at = (k as f32 + 0.5) * step - gap * 0.5;
                        self.add(&px, fx + dx * at, fy + dy * at, at.abs(), gap < 8.0 && self.sub == 1, &mut acc, &mut total);
                    }
                }
                let keep = keep as f32 / 255.0;
                for ((o, a), q) in out.iter_mut().zip(acc).zip(&px) {
                    o[i] = (a / total * (1.0 - keep) + q[i] as f32 * keep + 0.5) as u16;
                }
            }
        }
    }
}
/// `amount` is the exposure in frame intervals: 1.0 smears each pixel over a full frame of motion.
/// None when nothing moves, so the frame can be used as it is.
pub fn motion_blur(prev: Option<&Source>, cur: &Source, next: Option<&Source>, amount: f32) -> Option<Frame> {
    if amount <= 0.01 {
        return None;
    }
    let p = paths(prev, cur, next, amount)?;
    let mask = still_mask(prev, cur, next, &p);
    let f = &cur.frame;
    let (w, h) = (f.w, f.h);
    let (mut half, mut out) = (Frame::black(w, h), Frame::black(w, h));
    let luma = Smear::new(&p, &mask, w, w, h, 1);
    let chroma = Smear::new(&p, &mask, w, w / 2, h / 2, 2);
    let (y, u, v) = half.planes_mut();
    luma.pass(false, [f.y()], [y]);
    chroma.pass(false, [f.uv().0, f.uv().1], [u, v]);
    let (y, u, v) = out.planes_mut();
    luma.pass(true, [half.y()], [y]);
    chroma.pass(true, [half.uv().0, half.uv().1], [u, v]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smooth random texture, so shifted copies are real sub-block motion.
    fn texture(x: i32, y: i32) -> u16 {
        let cell = |x: i32, y: i32| {
            let mut h = (x.wrapping_mul(374761393) ^ y.wrapping_mul(668265263)) as u32;
            h = (h ^ (h >> 13)).wrapping_mul(1274126177);
            ((h ^ (h >> 16)) & 511) as f32
        };
        // Large shapes with fine grain on top, like real footage.
        let layer = |s: i32| {
            let (gx, gy) = (x.div_euclid(s), y.div_euclid(s));
            let (tx, ty) = (x.rem_euclid(s) as f32 / s as f32, y.rem_euclid(s) as f32 / s as f32);
            let a = cell(gx, gy) * (1.0 - tx) + cell(gx + 1, gy) * tx;
            let b = cell(gx, gy + 1) * (1.0 - tx) + cell(gx + 1, gy + 1) * tx;
            a + (b - a) * ty
        };
        200 + (layer(9) * 0.6 + layer(47) * 0.6) as u16
    }

    fn shifted(w: usize, h: usize, dx: i32, dy: i32) -> Frame {
        let mut f = Frame::black(w, h);
        for y in 0..h {
            for x in 0..w {
                f.data[y * w + x] = texture(x as i32 - dx, y as i32 - dy);
            }
        }
        f
    }

    /// Mean horizontal and vertical detail, away from the borders.
    fn detail(f: &Frame) -> (f32, f32) {
        let (mut a, mut b, mut n) = (0u64, 0u64, 0u64);
        for y in 60..f.h - 60 {
            for x in 60..f.w - 60 {
                let p = f.y()[y * f.w + x];
                a += p.abs_diff(f.y()[y * f.w + x + 1]) as u64;
                b += p.abs_diff(f.y()[(y + 1) * f.w + x]) as u64;
                n += 1;
            }
        }
        (a as f32 / n as f32, b as f32 / n as f32)
    }

    #[test]
    fn finds_small_and_large_motion() {
        for (dx, dy) in [(3, 1), (-24, 10), (52, -14)] {
            let a = Source::new(shifted(640, 360, 0, 0));
            let b = Source::new(shifted(640, 360, dx, dy));
            let f = find_flow(a.pyr(), b.pyr());
            // Blocks whose match is still on screen.
            let mut good = 0;
            let mut all = 0;
            for gy in 20..f.gh - 20 {
                for gx in 20..f.gw - 20 {
                    let v = f.v[gy * f.gw + gx];
                    all += 1;
                    good += ((v[0] - dx as f32).abs() < 1.0 && (v[1] - dy as f32).abs() < 1.0) as i32;
                }
            }
            assert!(good * 100 >= all * 95, "({dx},{dy}): {good}/{all}");
            assert!(!f.is_cut());
        }
    }

    #[test]
    fn blurs_along_the_motion_only() {
        let s = |d| Source::new(shifted(640, 360, d, 0));
        let (p, c, n) = (s(-20), s(0), s(20));
        let out = motion_blur(Some(&p), &c, Some(&n), 1.0).unwrap();
        let (h0, v0) = detail(&c.frame);
        let (h1, v1) = detail(&out);
        assert!(h1 < h0 * 0.45, "horizontal detail {h0} -> {h1}");
        assert!(v1 > v0 * 0.35 && v1 / v0 > 1.5 * h1 / h0, "vertical {v0} -> {v1}, horizontal {h0} -> {h1}");
        // average brightness is untouched
        let mean = |f: &Frame| f.y().iter().map(|v| *v as f64).sum::<f64>() / f.y().len() as f64;
        assert!((mean(&c.frame) - mean(&out)).abs() < 4.0);
    }

    #[test]
    fn longer_exposure_blurs_more() {
        let s = |d| Source::new(shifted(640, 360, d, 0));
        let (p, c, n) = (s(-12), s(0), s(12));
        let d = |a| detail(&motion_blur(Some(&p), &c, Some(&n), a).unwrap()).0;
        assert!(d(0.5) > d(1.0) && d(1.0) > d(1.8));
    }

    #[test]
    fn standing_still_and_cuts_are_left_alone() {
        let a = Source::new(shifted(640, 360, 0, 0));
        let same = Source::new(shifted(640, 360, 0, 0));
        assert!(motion_blur(Some(&same), &a, Some(&same), 1.0).is_none());
        let mut inv = shifted(640, 360, 0, 0);
        for (i, p) in inv.data[..640 * 360].iter_mut().enumerate() {
            *p = texture((i % 640) as i32 * 3 + 5000, (i / 640) as i32 * 3 + 900).wrapping_mul(1).min(900) / 2 + 400;
        }
        let other = Source::new(inv);
        assert!(motion_blur(Some(&other), &a, Some(&other), 1.0).is_none(), "a hard cut must not smear");
    }

    #[test]
    fn repeated_frame_does_not_drop_the_blur() {
        let s = |d| Source::new(shifted(640, 360, d, 0));
        let (c, dup, n) = (s(0), s(0), s(20));
        let full = detail(&motion_blur(Some(&s(-20)), &c, Some(&n), 1.0).unwrap()).0;
        let with_dup = detail(&motion_blur(Some(&dup), &c, Some(&n), 1.0).unwrap()).0;
        assert!((with_dup - full).abs() < full * 0.15, "{full} vs {with_dup}");
    }

    #[test]
    fn hud_stays_sharp_over_a_moving_picture() {
        // white 3 px strokes, like HUD text, over a fast pan
        let hud = |f: &mut Frame| {
            for y in 160..200 {
                for x in (280..360).filter(|x| x % 10 < 3) {
                    f.data[y * 640 + x] = 940;
                }
            }
        };
        let s = |d| {
            let mut f = shifted(640, 360, d, 0);
            hud(&mut f);
            Source::new(f)
        };
        let (p, c, n) = (s(-18), s(0), s(18));
        let out = motion_blur(Some(&p), &c, Some(&n), 1.0).unwrap();
        let mean = (165..195).flat_map(|y| (290..350).filter(|x| x % 10 == 1).map(move |x| y * 640 + x)).map(|i| out.data[i] as f64).sum::<f64>() / (30.0 * 6.0);
        assert!(mean > 850.0, "HUD strokes faded to {mean}");
    }

    /// Speed and a look at real footage: `REDITOR_CLIP=x.mp4 REDITOR_AT=20 REDITOR_OUT=dir`,
    /// optionally `REDITOR_SIZE=768x432`. Writes the blurred frames as raw video.
    #[test]
    #[ignore]
    fn on_real_footage() {
        use crate::render::{decode_args, DecodeSpec};
        let var = |k: &str| std::env::var(k).ok();
        let (Some(clip), Some(dir)) = (var("REDITOR_CLIP"), var("REDITOR_OUT")) else { return };
        let at: f64 = var("REDITOR_AT").and_then(|v| v.parse().ok()).unwrap_or(10.0);
        let size = var("REDITOR_SIZE").unwrap_or("2560x1440".into());
        let (w, h) = size.split_once('x').map(|(a, b)| (a.parse::<u32>().unwrap(), b.parse::<u32>().unwrap())).unwrap();
        let spec = DecodeSpec { path: clip.as_ref(), src_fps: 60.0, from: at, len: 0.2, speed: 1.0, fps: 60.0, w, h, sharpen: None, gpu: true };
        let out = crate::ff::cmd(crate::ff::ffmpeg()).args(["-v", "error"]).args(decode_args(&spec)).output().unwrap();
        let mut r = &out.stdout[..];
        let mut src = Vec::new();
        while let Some(f) = Frame::read(&mut r, w as usize, h as usize).unwrap() {
            src.push(Source::new(f));
        }
        let mut f = std::fs::File::create(std::path::Path::new(&dir).join(format!("blur_{size}_{at}.yuv"))).unwrap();
        for i in 1..src.len() - 1 {
            let t = std::time::Instant::now();
            let p = paths(Some(&src[i - 1]), &src[i], Some(&src[i + 1]), 1.3);
            let t1 = t.elapsed();
            let b = motion_blur(Some(&src[i - 1]), &src[i], Some(&src[i + 1]), 1.3);
            let max = p.as_ref().map_or(0.0, |p| p.mag.iter().copied().fold(0.0, f32::max));
            let whole = t.elapsed() - t1;
            let t2 = std::time::Instant::now();
            let mask = p.as_ref().map(|p| still_mask(Some(&src[i - 1]), &src[i], Some(&src[i + 1]), p));
            println!("kare {i}: hareket {t1:?}, maske {:?}, toplam {whole:?}, en uzun yarım iz {max:.0} px, HUD %{:.1}", t2.elapsed(), mask.map_or(0.0, |m| m.iter().filter(|v| **v > 0).count() as f64 * 100.0 / m.len() as f64));
            b.as_ref().unwrap_or(&src[i].frame).write(&mut f).unwrap();
        }
    }
}