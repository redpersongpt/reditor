//! Motion blur: finds how every part of the picture moves between frames, then
//! smears each pixel along its own motion path. Things that stand still (overlays, things that move with the camera) stay sharp.

use crate::frame::Frame;
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

const BLOCK: usize = 8;
const STEP: usize = 4;
/// Coarsest-level search radius, in that level's pixels.
const SEARCH: i32 = 8;
/// Motion search runs on a copy about this wide.
const FLOW_W: usize = 640;

/// Longest half streak, as a share of the picture's width. In a violent flick the true path runs
/// halfway across the screen, and nothing would be left to see.
const LONGEST: f32 = 0.06;

/// Factor that bends lengths over so that they never exceed `most`, leaving short ones alone.
fn ease(len: f32, most: f32) -> f32 {
    let knee = most * 0.5;
    if len <= knee {
        return 1.0;
    }
    let over = len - knee;
    (knee + (most - knee) * over / (over + most - knee)) / len
}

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

/// Frames looked at on either side to tell the HUD from the picture moving behind it.
pub const REACH: usize = 6;

/// A frame with its neighbours in time.
#[derive(Clone)]
pub struct View {
    frames: Vec<Arc<Source>>,
    at: usize,
}

impl View {
    pub fn new(frames: Vec<Arc<Source>>, at: usize) -> Self {
        View { frames, at }
    }
    pub fn cur(&self) -> &Source {
        &self.frames[self.at]
    }
    pub fn blurred(&self, amount: f32, keep: Option<&Corners>) -> Option<Frame> {
        let before: Vec<&Source> = self.frames[..self.at].iter().rev().map(|f| &**f).collect();
        let after: Vec<&Source> = self.frames[self.at + 1..].iter().map(|f| &**f).collect();
        motion_blur(&before, self.cur(), &after, amount, keep)
    }
}

/// Moves along a stream of frames, holding on to the neighbours of the current one.
pub struct Window {
    held: VecDeque<Arc<Source>>,
    at: usize,
    ended: bool,
}

impl Window {
    pub fn new() -> Self {
        Window { held: VecDeque::new(), at: 0, ended: false }
    }
    pub fn fill<E>(&mut self, read: &mut dyn FnMut() -> Result<Option<Frame>, E>) -> Result<(), E> {
        while !self.ended && self.held.len() <= self.at + REACH {
            match read()? {
                Some(f) => self.held.push_back(Arc::new(Source::new(f))),
                None => self.ended = true,
            }
        }
        Ok(())
    }
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
    /// Steps to the next frame; false when this was the last one. Call `fill` afterwards.
    pub fn advance(&mut self) -> bool {
        if self.at + 1 >= self.held.len() {
            return false;
        }
        self.at += 1;
        if self.at > REACH {
            self.held.pop_front();
            self.at -= 1;
        }
        true
    }
    pub fn view(&self) -> View {
        View::new(self.held.iter().cloned().collect(), self.at)
    }
}

/// Motion of a frame's blocks towards another frame.
struct Flow {
    gw: usize,
    gh: usize,
    /// Finest-level pixels.
    v: Vec<[f32; 2]>,
    /// Blocks with enough detail in both directions to trust the vector found for them.
    sure: Vec<bool>,
    /// Share of blocks that were found again in the other frame.
    matched: f32,
    /// Mean absolute brightness difference per pixel without following the motion.
    still_err: f32,
}

const OFF_SCREEN: u32 = u32::MAX / 4;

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
        return OFF_SCREEN;
    }
    let seen = ((x1 - x0) * (y1 - y0)) as u32;
    if seen * 4 < (n * n) as u32 {
        return OFF_SCREEN;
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

/// How far the camera panned between two pictures, in finest-level pixels, up to about half the
/// picture's width: fast flicks move further than a search around each block can reach.
/// None when no pan stands out, as with two pictures that have nothing in common.
fn pan(from: &Pyramid, to: &Pyramid) -> Option<[f32; 2]> {
    let l = (0..from.levels.len()).find(|l| from.levels[*l].w <= 200).unwrap_or(from.levels.len() - 1);
    // Unrolled onto a cylinder, turning the camera is a plain shift. 100 degrees suits shooters.
    let f = from.levels[l].w as f32 / 2.0 / 50f32.to_radians().tan();
    let unroll = |g: &Gray| {
        let (cx, cy) = (g.w as f32 / 2.0, g.h as f32 / 2.0);
        let w = (100f32.to_radians() * f) as usize;
        let mut px = Vec::with_capacity(w * g.h);
        for y in 0..g.h {
            for x in 0..w {
                let a = (x as f32 + 0.5 - w as f32 / 2.0) / f;
                let (sx, sy) = (cx + f * a.tan(), cy + (y as f32 + 0.5 - cy) / a.cos());
                px.push(if sy >= 0.0 && sy < g.h as f32 { g.px[sy as usize * g.w + (sx.max(0.0) as usize).min(g.w - 1)] } else { 0 });
            }
        }
        Gray { w, h: g.h, px }
    };
    let (a, b) = (unroll(&from.levels[l]), unroll(&to.levels[l]));
    let (w, h) = (a.w as i32, a.h as i32);
    // Overlays, foreground and screen borders don't take part in the pan.
    let part: Vec<u8> = a.px.iter().zip(&b.px).map(|(p, q)| if p.abs_diff(*q) > 6 && *p > 0 { 255 } else { 0 }).collect();
    let all = part.iter().filter(|p| **p > 0).count();
    let (rx, ry) = (w * 60 / 100, h * 14 / 100);
    let (mut best, mut sum, mut tried) = (([0, 0], f32::MAX), 0.0, 0);
    for dy in -ry..=ry {
        for dx in -rx..=rx {
            let (x0, x1) = ((-dx).max(0), (w - dx).min(w));
            let (mut s, mut n) = (0u32, 0u32);
            for y in ((-dy).max(0)..(h - dy).min(h)).step_by(2) {
                let r = (y * w + x0) as usize..(y * w + x1) as usize;
                let to = &b.px[((y + dy) * w + x0 + dx) as usize..][..r.len()];
                for ((p, q), m) in a.px[r.clone()].iter().zip(to).zip(&part[r]) {
                    s += (p.abs_diff(*q).min(40) & m) as u32;
                    n += (m & 1) as u32;
                }
            }
            if (n as usize) * 2 * 5 < all {
                continue;
            }
            let c = s as f32 / n.max(1) as f32;
            sum += c;
            tried += 1;
            if c < best.1 {
                best = ([dx, dy], c);
            }
        }
    }
    let ([dx, dy], c) = best;
    // Measured on game recordings: flicks score 0.6 to 0.78 of the average shift, cuts 0.9.
    let clear = all * 20 > a.px.len() && dx.abs() < rx && c < sum / tried.max(1) as f32 * 0.82;
    let up = (1 << l) as f32;
    clear.then(|| [f * (dx as f32 / f).tan() * up, dy as f32 * up])
}
/// `hint` is where the picture as a whole is thought to have gone, in finest-level pixels.
fn find_flow(from: &Pyramid, to: &Pyramid, hint: [f32; 2]) -> Flow {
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
        let flick = hint.map(|c| (c / (1 << l) as f32).round() as i32);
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
                    // Turning the camera moves the edges of the picture further than its middle.
                    let r = if flick == [0, 0] { 0 } else { 5 };
                    for dy in -r..=r {
                        for dx in -r..=r {
                            let d = [flick[0] + dx, flick[1] + dy];
                            let c = cost(ax, ay, d, flick);
                            if c < best.1 {
                                best = (d, c);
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
    let mut sure = Vec::with_capacity(field.len());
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
                    (if k > 8.0 { ((m - p) / (2.0 * k)).clamp(-0.5, 0.5) } else { 0.0 }, k)
                };
                let (sx, kx) = sub(sad(a, ax, ay, b, d[0] - 1, d[1]), sad(a, ax, ay, b, d[0] + 1, d[1]));
                let (sy, ky) = sub(sad(a, ax, ay, b, d[0], d[1] - 1), sad(a, ax, ay, b, d[0], d[1] + 1));
                v.push([d[0] as f32 + sx, d[1] as f32 + sy]);
                sure.push(kx.min(ky) > 120.0 && c < 8 * (BLOCK * BLOCK) as u32);
            }
        }
    } else {
        v = vec![[0.0; 2]; field.len()];
        sure = vec![false; field.len()];
    }
    let n = (v.len() * BLOCK * BLOCK) as f32;
    Flow { gw: field_w, gh: field_h, matched: matched as f32 / v.len().max(1) as f32, still_err: still as f32 / n, v, sure }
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

/// Grid index to a coordinate that runs from -1 to 1 across the picture's width.
fn unit(i: usize, n: usize, gw: usize) -> f32 {
    (2.0 * i as f32 - (n - 1) as f32) / gw as f32
}

/// What the block search found for one block: motion to the next and to the previous frame.
struct Block {
    x: f32,
    y: f32,
    v: [f32; 4],
    sure: bool,
}

/// Motion that varies smoothly over the picture, the way it does when the camera turns, moves
/// or zooms. Every streak drawn from it is clean, whatever the single blocks think.
type Smooth = [f32; 8];

fn smooth_at(m: &Smooth, x: f32, y: f32) -> [f32; 2] {
    let k = m[6] * x + m[7] * y;
    [m[0] + m[1] * x + m[2] * y + k * x, m[3] + m[4] * x + m[5] * y + k * y]
}

/// Least squares; `terms` is 8 for a camera, 6 for a flat object.
fn fit(points: impl Iterator<Item = (f32, f32, [f32; 2])>, terms: usize) -> Option<Smooth> {
    let mut a = [[0f64; 9]; 8];
    let mut n = 0.0;
    for (x, y, v) in points {
        let (x, y) = (x as f64, y as f64);
        for (row, t) in [([1.0, x, y, 0.0, 0.0, 0.0, x * x, x * y], v[0]), ([0.0, 0.0, 0.0, 1.0, x, y, x * y, y * y], v[1])] {
            for i in 0..terms {
                for j in 0..terms {
                    a[i][j] += row[i] * row[j];
                }
                a[i][8] += row[i] * t as f64;
            }
        }
        n += 1.0;
    }
    // Curvature has to be earned, or it runs wild where there are no points.
    for (i, r) in a.iter_mut().enumerate().take(terms) {
        r[i] += n * if i >= 6 { 1e-3 } else if i % 3 != 0 { 1e-4 } else { 1e-9 };
    }
    for i in 0..terms {
        let p = (i..terms).max_by(|p, q| a[*p][i].abs().total_cmp(&a[*q][i].abs()))?;
        a.swap(i, p);
        if a[i][i].abs() < 1e-9 {
            return None;
        }
        for r in 0..terms {
            if r != i {
                let k = a[r][i] / a[i][i];
                for c in i..9 {
                    a[r][c] -= k * a[i][c];
                }
            }
        }
    }
    let mut m = [0f32; 8];
    for i in 0..terms {
        m[i] = (a[i][8] / a[i][i]) as f32;
    }
    Some(m)
}

/// Something moving as a whole: the world seen by the camera, something held in front of it, a vehicle.
struct Layer {
    m: [Smooth; 2],
    /// Fastest motion actually seen in it; anything beyond is extrapolation.
    top: f32,
}

impl Layer {
    const STILL: Layer = Layer { m: [[0.0; 8]; 2], top: 0.0 };

    fn at(&self, x: f32, y: f32) -> [f32; 4] {
        let cap = |v: [f32; 2]| {
            let l = len(v[0], v[1]);
            if l > self.top { v.map(|c| c * self.top / l) } else { v }
        };
        let (f, b) = (cap(smooth_at(&self.m[0], x, y)), cap(smooth_at(&self.m[1], x, y)));
        [f[0], f[1], b[0], b[1]]
    }
    fn holds(&self, b: &Block, slack: f32) -> bool {
        let m = self.at(b.x, b.y);
        let tol = |x: f32, y: f32| slack * (1.0 + 0.08 * len(x, y));
        len(m[0] - b.v[0], m[1] - b.v[1]) < tol(b.v[0], b.v[1]) && len(m[2] - b.v[2], m[3] - b.v[3]) < tol(b.v[2], b.v[3])
    }
    fn fitted<'a>(of: impl Iterator<Item = &'a Block> + Clone, terms: usize) -> Option<Layer> {
        let f = fit(of.clone().map(|b| (b.x, b.y, [b.v[0], b.v[1]])), terms)?;
        let b = fit(of.clone().map(|b| (b.x, b.y, [b.v[2], b.v[3]])), terms)?;
        let top = of.map(|b| len(b.v[0], b.v[1]).max(len(b.v[2], b.v[3]))).fold(0.0, f32::max);
        Some(Layer { m: [f, b], top: top * 1.1 + 0.5 })
    }
    /// The motion most of `of` agree on, and how many do.
    fn dominant(of: &[&Block], terms: usize) -> Option<(Layer, usize)> {
        let pick = terms / 2;
        if of.len() < pick * 4 {
            return None;
        }
        let few = of.iter().step_by(of.len() / 700 + 1).collect::<Vec<_>>();
        let mut seed = 0x9E37_79B9u32;
        let mut best: Option<(Layer, usize)> = None;
        for _ in 0..90 {
            let sample: [&Block; 4] = std::array::from_fn(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                of[seed as usize % of.len()]
            });
            let Some(l) = Layer::fitted(sample[..pick].iter().copied(), terms) else { continue };
            // The sample alone says little about top speed.
            let l = Layer { top: f32::MAX, ..l };
            let n = few.iter().filter(|b| l.holds(b, 1.0)).count();
            if best.as_ref().is_none_or(|b| n > b.1) {
                best = Some((l, n));
            }
        }
        let mut l = best?.0;
        for slack in [1.6, 1.2, 1.0] {
            let inside = of.iter().copied().filter(|b| l.holds(b, slack)).collect::<Vec<_>>();
            if inside.len() < pick * 4 {
                return None;
            }
            l = Layer::fitted(inside.iter().copied(), terms)?;
        }
        let n = of.iter().filter(|b| l.holds(b, 1.2)).count();
        Some((l, n))
    }
}

/// Clean motion for every block: each one follows the camera, a large moving object, or stands
/// still, whichever explains the picture best there. Free-floating vectors are what makes long
/// streaks wobble, so single blocks have no say of their own.
fn layered(blocks: &[Block], gw: usize, gh: usize, from: &Gray, to: [Option<&Gray>; 2], pan: Option<[f32; 4]>) -> (Vec<[f32; 4]>, f32) {
    // The way back should undo the way there; where it doesn't, the search was guessing.
    let steady = |b: &Block| len(b.v[0] + b.v[2], b.v[1] + b.v[3]) < 2.0 + 0.4 * len(b.v[0], b.v[1]).max(len(b.v[2], b.v[3]));
    let good: Vec<&Block> = blocks.iter().filter(|b| b.sure && steady(b)).collect();
    let moving: Vec<&Block> = good.iter().copied().filter(|b| !Layer::STILL.holds(b, 0.7)).collect();
    let mut trust = 1.0;
    let mut layers = vec![Layer::STILL];
    let mut rest = moving;
    if let Some(v) = pan {
        rest.clear();
        let flat = |x: f32, y: f32| [x, 0.0, 0.0, y, 0.0, 0.0, 0.0, 0.0];
        layers.insert(0, Layer { m: [flat(v[0], v[1]), flat(v[2], v[3])], top: f32::MAX });
    } else if rest.len() * 7 > good.len() {
        match Layer::dominant(&rest, 8) {
            Some((l, n)) => {
                trust = ((n as f32 / rest.len() as f32 - 0.1) / 0.2).clamp(0.0, 1.0);
                rest.retain(|b| !l.holds(b, 2.0));
                layers.insert(0, l);
            }
            None => return (vec![[0.0; 4]; blocks.len()], 0.0),
        }
    }
    for _ in 0..3 {
        match Layer::dominant(&rest, 6) {
            Some((l, n)) if n * 100 > blocks.len() => {
                rest.retain(|b| !l.holds(b, 2.0));
                layers.push(l);
            }
            _ => break,
        }
    }
    if layers.len() == 1 {
        return (vec![[0.0; 4]; blocks.len()], trust);
    }

    // How badly each layer's motion explains each block, averaged over the neighbourhood.
    let n = layers.len();
    let mut cost = vec![0f32; blocks.len() * n];
    // A plain pan fits loosely, so standing still has to fit really well to beat it.
    let doubt = if pan.is_some() { 1.5 } else { 0.4 };
    for (i, b) in blocks.iter().enumerate() {
        let (ax, ay) = (origin(i % gw, from.w), origin(i / gw, from.h));
        for (k, l) in layers.iter().enumerate() {
            let m = l.at(b.x, b.y);
            let (mut c, mut seen) = (0.0, 0.0);
            for (o, v) in to.iter().zip([[m[0], m[1]], [m[2], m[3]]]) {
                if let Some(o) = o {
                    let s = sad(from, ax, ay, o, v[0].round() as i32, v[1].round() as i32);
                    // Moved in from outside the picture: nothing to compare with, so no verdict.
                    if s < OFF_SCREEN {
                        c += (s as f32 / (BLOCK * BLOCK) as f32).min(12.0);
                        seen += 1.0;
                    }
                }
            }
            c = if seen > 0.0 { c * 2.0 / seen } else { 1.0 };
            cost[i * n + k] = c + if k == 0 { 0.0 } else { doubt };
        }
    }
    let near = |i: usize, r: usize| {
        let (x, y) = (i % gw, i / gw);
        (y.saturating_sub(r)..(y + r + 1).min(gh)).flat_map(move |j| (x.saturating_sub(r)..(x + r + 1).min(gw)).map(move |i| j * gw + i))
    };
    let wide: Vec<f32> = (0..blocks.len())
        .flat_map(|i| {
            let mut s = vec![0f32; n];
            let mut m = 0.0;
            for j in near(i, 1) {
                s.iter_mut().zip(&cost[j * n..]).for_each(|(s, c)| *s += c);
                m += 1.0;
            }
            s.into_iter().map(move |s| s / m)
        })
        .collect();
    let least = |c: &dyn Fn(usize) -> f32| (0..n).min_by(|a, b| c(*a).total_cmp(&c(*b))).unwrap();
    let mut label: Vec<usize> = (0..blocks.len()).map(|i| least(&|k| wide[i * n + k])).collect();
    for _ in 0..4 {
        label = (0..blocks.len())
            .map(|i| {
                let mut same = [0f32; 8];
                near(i, 1).filter(|j| *j != i).for_each(|j| same[label[j]] += 1.0);
                least(&|k| wide[i * n + k] - 0.5 * same[k])
            })
            .collect();
    }
    // Shadows look still in any pan; a foreground object is larger than those.
    absorb_islands(&mut label, gw, gh, if pan.is_some() { 260 } else { 60 });

    // Things at different depths move at slightly different speeds; follow that, but only its
    // slow drift across the picture.
    let mut drift: Vec<[f32; 5]> = blocks
        .iter()
        .zip(&label)
        .map(|(b, l)| {
            if pan.is_some() || *l != 0 || !b.sure || !steady(b) || !layers[0].holds(b, 3.0) {
                return [0.0; 5];
            }
            let m = layers[0].at(b.x, b.y);
            [b.v[0] - m[0], b.v[1] - m[1], b.v[2] - m[2], b.v[3] - m[3], 1.0]
        })
        .collect();
    for _ in 0..2 {
        drift = box_blur(&drift, gw, gh, 6);
    }
    let v = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let m = layers[label[i]].at(b.x, b.y);
            let d = drift[i];
            let own = if label[i] == 0 { 1.0 / (d[4] + 0.15) } else { 0.0 };
            std::array::from_fn(|k| m[k] + d[k] * own)
        })
        .collect();
    (v, trust)
}

/// Gives connected areas of fewer than `least` blocks to the camera layer.
fn absorb_islands(label: &mut [usize], gw: usize, gh: usize, least: usize) {
    let mut seen = vec![false; label.len()];
    let mut area = Vec::new();
    for start in 0..label.len() {
        if seen[start] || label[start] == 0 {
            continue;
        }
        area.clear();
        area.push(start);
        seen[start] = true;
        let mut k = 0;
        while k < area.len() {
            let (x, y) = (area[k] % gw, area[k] / gw);
            k += 1;
            for (i, j) in [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)] {
                if i < gw && j < gh && !seen[j * gw + i] && label[j * gw + i] == label[start] {
                    seen[j * gw + i] = true;
                    area.push(j * gw + i);
                }
            }
        }
        if area.len() < least {
            area.iter().for_each(|i| label[*i] = 0);
        }
    }
}

fn box_blur(v: &[[f32; 5]], gw: usize, gh: usize, r: usize) -> Vec<[f32; 5]> {
    let line = |v: &[[f32; 5]], at: &dyn Fn(usize) -> usize, n: usize, out: &mut [[f32; 5]]| {
        let mut s = [0f32; 5];
        let add = |i: usize, k: f32, s: &mut [f32; 5]| s.iter_mut().zip(v[at(i)]).for_each(|(s, c)| *s += c * k);
        (0..r.min(n)).for_each(|i| add(i, 1.0, &mut s));
        for i in 0..n {
            if i + r < n {
                add(i + r, 1.0, &mut s);
            }
            if i > r {
                add(i - r - 1, -1.0, &mut s);
            }
            out[at(i)] = s.map(|c| c / (2 * r + 1) as f32);
        }
    };
    let (mut a, mut b) = (vec![[0f32; 5]; v.len()], vec![[0f32; 5]; v.len()]);
    (0..gh).for_each(|y| line(v, &|x| y * gw + x, gw, &mut a));
    (0..gw).for_each(|x| line(&a, &|y| y * gw + x, gh, &mut b));
    b
}

/// Motion of every block towards the next and the previous frame.
struct Motion {
    v: Vec<[f32; 4]>,
    /// 0..=1: how far it can be relied on; less blur looks better than wrong blur.
    trust: f32,
    /// Whether the next and the previous frame had a say in it.
    used: [bool; 2],
}

/// Mean brightness difference per pixel between two frames in place.
fn still_err(a: &Source, b: &Source) -> f32 {
    let (a, b) = (a.pyr().levels.last().unwrap(), b.pyr().levels.last().unwrap());
    a.px.iter().zip(&b.px).map(|(p, q)| p.abs_diff(*q) as u32).sum::<u32>() as f32 / a.px.len() as f32
}

fn targets<'a>(around: [Option<&'a Source>; 2], used: [bool; 2]) -> [Option<&'a Gray>; 2] {
    [0, 1].map(|i| around[i].filter(|_| used[i]).map(|o| &o.pyr().levels[0]))
}

fn motion(cur: &Source, around: [Option<&Source>; 2], [mut f, mut b]: [Option<Flow>; 2]) -> Option<Motion> {
    // A repeated frame on one side would halve the blur for a moment; use the other side instead.
    if let (Some(ff), Some(bb)) = (&f, &b) {
        match (ff.is_repeat(), bb.is_repeat()) {
            (true, false) => f = None,
            (false, true) => b = None,
            _ => {}
        }
    }
    let used = [f.is_some(), b.is_some()];
    let (gw, gh) = f.as_ref().or(b.as_ref()).map(|x| (x.gw, x.gh))?;
    let fv = f.as_ref().map(|x| x.v.clone()).unwrap_or_else(|| b.as_ref().unwrap().mirrored());
    let bv = b.as_ref().map(|x| x.v.clone()).unwrap_or_else(|| f.as_ref().unwrap().mirrored());
    let sure = |i: usize| f.as_ref().is_none_or(|x| x.sure[i]) && b.as_ref().is_none_or(|x| x.sure[i]);
    let blocks: Vec<Block> = (0..gw * gh)
        .map(|i| Block { x: unit(i % gw, gw, gw), y: unit(i / gw, gh, gw), v: [fv[i][0], fv[i][1], bv[i][0], bv[i][1]], sure: sure(i) })
        .collect();
    let (v, trust) = layered(&blocks, gw, gh, &cur.pyr().levels[0], targets(around, used), None);
    Some(Motion { v, trust, used })
}

/// Whether following the motion accounts for most of what changed between the frames. When only
/// the foreground and the overlays could be found again, "nothing moves" looks like a perfect answer.
fn explains(cur: &Source, around: [Option<&Source>; 2], m: &Motion) -> bool {
    let a = &cur.pyr().levels[0];
    let (gw, _) = grid(a);
    let (mut changed, mut followed) = (0, 0);
    for (i, v) in m.v.iter().enumerate().step_by(3) {
        let (ax, ay) = (origin(i % gw, a.w), origin(i / gw, a.h));
        for (o, v) in targets(around, m.used).into_iter().zip([[v[0], v[1]], [v[2], v[3]]]) {
            let Some(o) = o else { continue };
            let here = sad(a, ax, ay, o, 0, 0);
            let there = sad(a, ax, ay, o, v[0].round() as i32, v[1].round() as i32);
            if here > 8 * (BLOCK * BLOCK) as u32 && there < OFF_SCREEN {
                changed += 1;
                followed += (there * 3 < here * 2) as usize;
            }
        }
    }
    changed * 3 * 6 < m.v.len() || followed * 5 > changed * 2
}

/// One straight streak for everything but the parts that clearly stand still.
fn steady_pan(cur: &Source, around: [Option<&Source>; 2], v: [f32; 4], used: [bool; 2]) -> Motion {
    let g = &cur.pyr().levels[0];
    let (gw, gh) = grid(g);
    let blocks: Vec<Block> = (0..gw * gh).map(|i| Block { x: unit(i % gw, gw, gw), y: unit(i / gw, gh, gw), v, sure: false }).collect();
    let (v, _) = layered(&blocks, gw, gh, g, targets(around, used), Some(v));
    Motion { v, trust: 1.0, used }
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
    let around = [next, prev];
    let (gw, gh) = grid(&cur.pyr().levels[0]);
    let normal = around.map(|o| o.map(|o| find_flow(cur.pyr(), o.pyr(), [0.0; 2])).filter(|f| !f.is_cut()));
    let mut found = motion(cur, around, normal);
    if found.as_ref().is_none_or(|m| m.trust < 1.0 || !explains(cur, around, m)) {
        // Too fast to find blocks again just like that. See where the camera turned, look there.
        let pans = around.map(|o| o.filter(|o| still_err(cur, o) > 3.0).and_then(|o| pan(cur.pyr(), o.pyr())));
        if pans.iter().flatten().any(|p| len(p[0], p[1]) > 30.0) {
            let k = [0, 1].map(|i| around[i].zip(pans[i]).map(|(o, p)| find_flow(cur.pyr(), o.pyr(), p)).filter(|f| !f.is_cut()));
            let again = motion(cur, around, k);
            if again.as_ref().is_some_and(|a| a.trust >= 0.8 && explains(cur, around, a)) {
                found = again;
            } else {
                let flat = |i: usize| pans[i].or(pans[1 - i].map(|p| p.map(|c| -c))).unwrap();
                let (f, b) = (flat(0), flat(1));
                found = Some(steady_pan(cur, around, [f[0], f[1], b[0], b[1]], pans.map(|p| p.is_some())));
            }
        }
    }
    let Motion { v: whole, trust, used: [use_next, use_prev] } = found?;
    let div = cur.pyr().div as f32;
    let k = div * amount * 0.5 * trust;
    let most = cur.frame.w as f32 * LONGEST;
    // Soften the seams between layers.
    let mut v: Vec<[f32; 4]> = Vec::with_capacity(whole.len());
    for y in 0..gh {
        for x in 0..gw {
            let mut s = [0f32; 4];
            let mut n = 0.0;
            for j in y.saturating_sub(1)..(y + 2).min(gh) {
                for i in x.saturating_sub(1)..(x + 2).min(gw) {
                    for (s, r) in s.iter_mut().zip(whole[j * gw + i]) {
                        *s += r;
                    }
                    n += 1.0;
                }
            }
            let [fx, fy, bx, by] = s.map(|c| c / n * k);
            let (f, b) = (ease(len(fx, fy), most), ease(len(bx, by), most));
            v.push([fx * f, fy * f, bx * b, by * b]);
        }
    }
    let mag = v.iter().map(|p| len(p[0], p[1]).max(len(p[2], p[3]))).collect::<Vec<f32>>();
    if mag.iter().all(|m| *m < 0.3) {
        return None;
    }
    // Grid point i sits in the middle of its block.
    Some(Paths { gw, gh, cell: STEP as f32 * div, offset: STEP as f32 / 2.0 * div, v, mag, use_next, use_prev })
}

/// One plane of a frame with the same plane of its neighbours, nearest first: after, then before.
struct Planes<'a> {
    cur: &'a [u16],
    sides: [Vec<&'a [u16]>; 2],
    w: usize,
    h: usize,
}

impl<'a> Planes<'a> {
    fn new(cur: &'a Source, sides: [&[&'a Source]; 2], sub: usize, plane: impl Fn(&'a Frame) -> &'a [u16]) -> Self {
        Planes {
            cur: plane(&cur.frame),
            sides: sides.map(|s| s.iter().map(|f| plane(&f.frame)).collect()),
            w: cur.frame.w / sub,
            h: cur.frame.h / sub,
        }
    }

    /// Enough neighbours to tell by how long something stays.
    fn deep(&self) -> bool {
        self.sides[0].len() + self.sides[1].len() >= REACH - 1
    }

    /// True nearly throughout, or on one whole side for something that just popped up.
    fn lasting(&self, same: impl Fn(&[u16]) -> bool) -> bool {
        let [a, b] = [0, 1].map(|i| self.sides[i].iter().filter(|q| same(q)).count());
        (a + b) * 4 >= (self.sides[0].len() + self.sides[1].len()) * 3 || a.max(b) == REACH
    }

    /// An outline that stays in place while the picture moves by `m`. See-through HUD takes on the
    /// brightness of whatever passes behind it, but its outlines remain.
    fn outline(&self, x: usize, y: usize, m: [f32; 4], span: usize, least: i32) -> bool {
        let (w, h) = (self.w, self.h);
        if x < span || y < span || x + span >= w || y + span >= h {
            return false;
        }
        let slope = |q: &[u16], x: usize, y: usize| -> [i32; 2] {
            let i = y * w + x;
            [q[i + span] as i32 - q[i - span] as i32, q[i + span * w] as i32 - q[i - span * w] as i32]
        };
        let apart = |a: [i32; 2], b: [i32; 2]| (a[0] - b[0]).abs() + (a[1] - b[1]).abs();
        let e = slope(self.cur, x, y);
        let strong = e[0].abs() + e[1].abs();
        if strong < least || !self.lasting(|q| apart(e, slope(q, x, y)) * 2 <= strong) {
            return false;
        }
        // An edge that runs along the motion looks still as well; blurring does it no harm.
        [(m[0], m[1]), (m[2], m[3])].into_iter().zip(&self.sides).any(|((dx, dy), side)| {
            let Some(q) = side.first() else { return false };
            let l = len(dx, dy).max(0.01);
            [2.0, 3.5, 5.5].iter().any(|d| {
                let d = d * span as f32 / l;
                let tx = (x as f32 + dx * d).clamp(span as f32, (w - span - 1) as f32) as usize;
                let ty = (y as f32 + dy * d).clamp(span as f32, (h - span - 1) as f32) as usize;
                apart(e, slope(q, tx, ty)) * 5 > strong * 3
            })
        })
    }
}

/// Corners of an area, going round it, as fractions of the picture's width and height.
pub type Corners = [[f32; 2]; 4];

/// Marks everything inside the four corners.
fn protect(mask: &mut [u8], w: usize, h: usize, c: &Corners) {
    let p = c.map(|[x, y]| [x * w as f32, y * h as f32]);
    for (y, row) in mask.chunks_exact_mut(w).enumerate() {
        let mid = y as f32 + 0.5;
        let mut cross: Vec<f32> = (0..4)
            .map(|i| (p[i], p[(i + 1) % 4]))
            .filter(|(a, b)| (a[1] <= mid) != (b[1] <= mid))
            .map(|(a, b)| a[0] + (mid - a[1]) / (b[1] - a[1]) * (b[0] - a[0]))
            .collect();
        cross.sort_by(f32::total_cmp);
        for s in cross.chunks_exact(2) {
            let (from, to) = (s[0].clamp(0.0, w as f32) as usize, s[1].ceil().clamp(0.0, w as f32) as usize);
            row[from.min(to)..to].fill(255);
        }
    }
}

/// 0..=255: how surely a pixel belongs to something standing still on top of a moving picture
/// (HUD text, crosshair): it stays the same in place, but not along the motion.
fn still_mask(before: &[&Source], cur: &Source, after: &[&Source], p: &Paths) -> Vec<u8> {
    let (w, h) = (cur.frame.w, cur.frame.h);
    let y0 = cur.frame.y();
    let (next, prev) = (after.first().filter(|_| p.use_next), before.first().filter(|_| p.use_prev));
    // One neighbour alone is weaker evidence, so it has to match more closely.
    let same = if next.is_some() && prev.is_some() { 40 } else { 12 };
    // While the camera rests everything stays in place, which says nothing about the HUD.
    let telling = [after, before].map(|s| s.iter().take(REACH).copied().filter(|o| still_err(cur, o) > 2.0).collect::<Vec<_>>());
    let sides = [&telling[0][..], &telling[1][..]];
    let luma = Planes::new(cur, sides, 1, |f| f.y());
    let deep = luma.deep();
    let mut raw = vec![0u8; w * h];
    let mut row = Vec::new();
    for y in 0..h {
        p.row(y as f32, &mut row);
        for x in 0..w {
            let m = p.at(&row, x as f32);
            if len(m[0], m[1]).max(len(m[2], m[3])) < 1.0 {
                continue;
            }
            if deep && luma.outline(x, y, m, 2, 56) {
                raw[y * w + x] = 255;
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
            let unlike = moved != u32::MAX && still < same && moved > 40.max(still * 3);
            if unlike && (!deep || luma.lasting(|q| c.abs_diff(q[y * w + x]) < 60)) {
                raw[y * w + x] = 255;
            }
        }
    }
    if deep {
        // Coloured names stand out from the picture by colour more than by brightness.
        let (cw, ch) = (w / 2, h / 2);
        let color = [Planes::new(cur, sides, 2, |f| f.uv().0), Planes::new(cur, sides, 2, |f| f.uv().1)];
        for y in 0..ch {
            p.row(y as f32 * 2.0 + 0.5, &mut row);
            for x in 0..cw {
                let m = p.at(&row, x as f32 * 2.0 + 0.5);
                if len(m[0], m[1]).max(len(m[2], m[3])) >= 1.0 && color.iter().any(|c| c.outline(x, y, m, 1, 36)) {
                    for i in [y * 2 * w + x * 2, (y * 2 + 1) * w + x * 2] {
                        raw[i..i + 2].fill(255);
                    }
                }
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
            *o = if deep { (*o as i32 - 2) * 64 } else { (*o as i32 - 5) * 42 }.clamp(0, 255) as u8;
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
/// `before` and `after` start with the direct neighbour.
/// `keep`: an area to leave alone, because it moves by itself.
pub fn motion_blur(before: &[&Source], cur: &Source, after: &[&Source], amount: f32, keep: Option<&Corners>) -> Option<Frame> {
    if amount <= 0.01 {
        return None;
    }
    let p = paths(before.first().copied(), cur, after.first().copied(), amount)?;
    let mut mask = still_mask(before, cur, after, &p);
    let f = &cur.frame;
    let (w, h) = (f.w, f.h);
    if let Some(c) = keep {
        protect(&mut mask, w, h, c);
    }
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
        for (dx, dy) in [(3, 1), (-24, 10), (52, -14), (-170, 22), (210, 0)] {
            let a = Source::new(shifted(640, 360, 0, 0));
            let b = Source::new(shifted(640, 360, dx, dy));
            let f = find_flow(a.pyr(), b.pyr(), pan(a.pyr(), b.pyr()).unwrap_or_default());
            // Blocks whose match is still on screen.
            let mut good = 0;
            let mut all = 0;
            for gy in 20..f.gh - 20 {
                for gx in 20..f.gw - 20 {
                    let v = f.v[gy * f.gw + gx];
                    if !(20..620).contains(&(gx as i32 * STEP as i32 + dx)) {
                        continue;
                    }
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
        let out = motion_blur(&[&p], &c, &[&n], 1.0, None).unwrap();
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
        let d = |a| detail(&motion_blur(&[&p], &c, &[&n], a, None).unwrap()).0;
        assert!(d(0.5) > d(1.0) && d(1.0) > d(1.8));
    }

    #[test]
    fn standing_still_and_cuts_are_left_alone() {
        let a = Source::new(shifted(640, 360, 0, 0));
        let same = Source::new(shifted(640, 360, 0, 0));
        assert!(motion_blur(&[&same], &a, &[&same], 1.0, None).is_none());
        let mut inv = shifted(640, 360, 0, 0);
        for (i, p) in inv.data[..640 * 360].iter_mut().enumerate() {
            *p = texture((i % 640) as i32 * 3 + 5000, (i / 640) as i32 * 3 + 900).wrapping_mul(1).min(900) / 2 + 400;
        }
        let other = Source::new(inv);
        assert!(motion_blur(&[&other], &a, &[&other], 1.0, None).is_none(), "a hard cut must not smear");
    }

    #[test]
    fn repeated_frame_does_not_drop_the_blur() {
        let s = |d| Source::new(shifted(640, 360, d, 0));
        let (c, dup, n) = (s(0), s(0), s(20));
        let full = detail(&motion_blur(&[&s(-20)], &c, &[&n], 1.0, None).unwrap()).0;
        let with_dup = detail(&motion_blur(&[&dup], &c, &[&n], 1.0, None).unwrap()).0;
        assert!((with_dup - full).abs() < full * 0.15, "{full} vs {with_dup}");
    }

    #[test]
    fn streaks_stay_straight_where_the_picture_has_little_to_follow() {
        // A fast pan; the lower half is nearly flat and grainy, like snow, with fresh grain each frame.
        let s = |d: i32, seed: u32| {
            let mut f = shifted(640, 360, d, 0);
            for y in 180..360 {
                for x in 0..640 {
                    let g = ((y * 640 + x) as u32 ^ seed).wrapping_mul(2654435761).rotate_left(11).wrapping_mul(1597334677) >> 27;
                    let p = &mut f.data[y * 640 + x];
                    *p = 600 + *p / 40 + g as u16;
                }
            }
            Source::new(f)
        };
        let (p, c, n) = (s(-30, 77), s(0, 5), s(30, 1234));
        let m = paths(Some(&p), &c, Some(&n), 1.0).unwrap();
        for (i, v) in m.v.iter().enumerate() {
            let off = len(v[0] - 15.0, v[1]).max(len(v[2] + 15.0, v[3]));
            assert!(off < 1.5, "block {},{} goes its own way: {v:?}", i % m.gw, i / m.gw);
        }
    }

    #[test]
    fn area_is_filled_for_any_four_corners() {
        let count = |c: Corners| {
            let mut m = vec![0u8; 200 * 100];
            protect(&mut m, 200, 100, &c);
            m.iter().filter(|v| **v == 255).count()
        };
        assert_eq!(count([[0.25, 0.25], [0.75, 0.25], [0.75, 0.75], [0.25, 0.75]]), 5000);
        assert_eq!(count([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]), 20000);
        // a diamond is half its box, and corners dragged across each other must not panic
        assert!((count([[0.5, 0.0], [1.0, 0.5], [0.5, 1.0], [0.0, 0.5]]) as i32 - 10000).abs() < 150);
        assert!(count([[0.0, 0.0], [1.0, 1.0], [1.0, 0.0], [0.0, 1.0]]) > 0);
        assert_eq!(count([[0.5, 0.5]; 4]), 0);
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
        let out = motion_blur(&[&p], &c, &[&n], 1.0, None).unwrap();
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
        let spec = DecodeSpec { path: clip.as_ref(), src_fps: 60.0, from: at, len: 0.3, speed: 1.0, fps: 60.0, w, h, sharpen: None, gpu: true };
        let out = crate::ff::cmd(crate::ff::ffmpeg()).args(["-v", "error"]).args(decode_args(&spec)).output().unwrap();
        let mut r = &out.stdout[..];
        let mut src = Vec::new();
        while let Some(f) = Frame::read(&mut r, w as usize, h as usize).unwrap() {
            src.push(Source::new(f));
        }
        let mut f = std::fs::File::create(std::path::Path::new(&dir).join(format!("blur_{size}_{at}.yuv"))).unwrap();
        let mut masks = var("REDITOR_MASK").map(|p| std::fs::File::create(p).unwrap());
        for i in 1..src.len() - 1 {
            let before: Vec<&Source> = src[i.saturating_sub(REACH)..i].iter().rev().collect();
            let after: Vec<&Source> = src[i + 1..].iter().take(REACH).collect();
            let t = std::time::Instant::now();
            let p = paths(Some(&src[i - 1]), &src[i], Some(&src[i + 1]), 1.3);
            let t1 = t.elapsed();
            let b = motion_blur(&before, &src[i], &after, 1.3, None);
            let max = p.as_ref().map_or(0.0, |p| p.mag.iter().copied().fold(0.0, f32::max));
            let whole = t.elapsed() - t1;
            let t2 = std::time::Instant::now();
            let mask = p.as_ref().map(|p| still_mask(&before, &src[i], &after, p));
            println!("frame {i}: motion {t1:?}, mask {:?}, total {whole:?}, longest half streak {max:.0} px, HUD {:.1}%", t2.elapsed(), mask.as_ref().map_or(0.0, |m| m.iter().filter(|v| **v > 0).count() as f64 * 100.0 / m.len() as f64));
            b.as_ref().unwrap_or(&src[i].frame).write(&mut f).unwrap();
            if let (Some(m), Some(g)) = (&mask, &mut masks) {
                use std::io::Write;
                g.write_all(m).unwrap();
            }
        }
    }
}