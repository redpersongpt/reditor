//! Preview decoding: single frames while scrubbing, a frame stream per clip while playing.
//! Uses the render's own decode, motion blur and grade, so the preview shows what comes out.

use crate::ff;
use crate::flow::{Corners, Source, View, Window, REACH};
use crate::frame::{Frame, Grade};
use crate::render::{decode_args, DecodeSpec};
use eframe::egui::{self, ColorImage};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver};
use std::sync::{Arc, Condvar, Mutex};

/// A clip's picture as the preview needs it.
#[derive(Clone)]
pub struct Look {
    pub path: PathBuf,
    pub src_fps: f64,
    pub speed: f64,
    pub w: u32,
    pub h: u32,
    pub sharpen: Option<String>,
    pub grade: Option<Grade>,
    pub blur: f32,
    pub keep: Option<Corners>,
    /// Frame rate the render will use; motion blur exposure is relative to it.
    pub out_fps: f64,
    /// See `DecodeSpec::gpu`.
    pub gpu: bool,
}

impl Look {
    fn spawn(&self, from: f64, len: f64, fps: f64) -> std::io::Result<Child> {
        let spec = DecodeSpec {
            path: &self.path,
            src_fps: self.src_fps,
            from,
            len,
            speed: self.speed,
            fps,
            w: self.w,
            h: self.h,
            sharpen: self.sharpen.clone(),
            gpu: self.gpu,
        };
        ff::cmd(ff::ffmpeg())
            .args(["-v", "error", "-nostdin"])
            .args(decode_args(&spec))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    }

    /// Frames per timeline second that carry new pictures.
    fn rate(&self, max: f64) -> f64 {
        (self.src_fps * self.speed).min(max)
    }

    fn develop(&self, view: &View, blur: f32) -> ColorImage {
        let (cur, blurred) = (view.cur(), view.blurred(blur, self.keep.as_ref()));
        match &self.grade {
            None => blurred.as_ref().unwrap_or(&cur.frame).to_image(),
            Some(g) => {
                let mut f = blurred.unwrap_or_else(|| cur.frame.clone());
                g.apply(&mut f);
                f.to_image()
            }
        }
    }

    /// The finished frame at source time `t`.
    #[cfg(test)]
    pub fn still(&self, t: f64) -> Option<ColorImage> {
        let mut last = None;
        self.still_steps(t, |img| {
            last = Some(img);
            true
        });
        last
    }

    /// Hands over the frame at source time `t` as soon as it is decoded, then again with motion
    /// blur unless `show` says something newer is wanted.
    fn still_steps(&self, t: f64, mut show: impl FnMut(ColorImage) -> bool) -> Option<()> {
        let rate = self.rate(self.out_fps);
        let step = self.speed / rate;
        // Motion blur looks at the frames on either side.
        let blur = self.blur > 0.01;
        let lead = if blur { ((t / step + 1e-6) as usize).min(REACH) } else { 0 };
        let count = if blur { lead + 1 + REACH } else { 1 };
        let mut child = self.spawn(t - lead as f64 * step, (count as f64 + 0.5) * step, rate).ok()?;
        let mut out = child.stdout.take()?;
        let mut got: Vec<Arc<Source>> = Vec::new();
        let mut wanted = true;
        while wanted && got.len() < count {
            match Frame::read(&mut out, self.w as usize, self.h as usize) {
                Ok(Some(f)) => got.push(Arc::new(Source::new(f))),
                _ => break,
            }
            if got.len() == lead + 1 {
                wanted = show(self.develop(&View::new(got.clone(), lead), 0.0));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        let last = got.len().checked_sub(1)?;
        if last < lead {
            wanted = show(self.develop(&View::new(got.clone(), last), 0.0));
        }
        if wanted && blur {
            show(self.develop(&View::new(got, lead.min(last)), self.blur));
        }
        Some(())
    }
}

pub struct FrameReq {
    pub key: u64,
    pub look: Look,
    pub t: f64,
}
/// Decodes the most recently requested still frame; older pending requests are dropped.
pub struct StillWorker {
    slot: Arc<(Mutex<Option<FrameReq>>, Condvar)>,
    pub rx: Receiver<(u64, ColorImage)>,
}

impl StillWorker {
    pub fn new(ctx: egui::Context) -> Self {
        let slot = Arc::new((Mutex::new(None::<FrameReq>), Condvar::new()));
        let (tx, rx) = channel();
        let s2 = slot.clone();
        std::thread::spawn(move || loop {
            let req = {
                let (m, cv) = &*s2;
                let mut g = m.lock().unwrap();
                while g.is_none() {
                    g = cv.wait(g).unwrap();
                }
                g.take().unwrap()
            };
            req.look.still_steps(req.t, |img| {
                let _ = tx.send((req.key, img));
                ctx.request_repaint();
                s2.0.lock().unwrap().is_none()
            });
        });
        Self { slot, rx }
    }

    pub fn request(&self, r: FrameReq) {
        let (m, cv) = &*self.slot;
        *m.lock().unwrap() = Some(r);
        cv.notify_one();
    }
}

pub struct StreamSpec {
    pub clip_id: u64,
    pub sig: u64,
    pub look: Look,
    pub src_start: f64,
    pub src_len: f64,
    /// Timeline time of the first decoded frame.
    pub tl_start: f64,
    pub fps: f64,
}

pub struct VideoStream {
    pub clip_id: u64,
    pub sig: u64,
    rx: Receiver<(f64, ColorImage)>,
    pending: Option<(f64, ColorImage)>,
    child: Arc<Mutex<Option<Child>>>,
    fps: f64,
    /// Timeline time being shown, so frames that are already too late are not worked on.
    now: Arc<AtomicU64>,
}

/// Frames are blurred side by side on this many threads during playback.
const BLUR_THREADS: usize = 5;

impl VideoStream {
    pub fn start(ctx: egui::Context, s: StreamSpec) -> Self {
        let rate = s.look.rate(s.fps);
        let (tx, rx) = sync_channel(4);
        let now = Arc::new(AtomicU64::new(s.tl_start.to_bits()));
        let child = Arc::new(Mutex::new(None));
        if let Ok(mut c) = s.look.spawn(s.src_start, s.src_len, rate) {
            let mut out = c.stdout.take().unwrap();
            *child.lock().unwrap() = Some(c);
            let child2 = child.clone();
            // The preview shows fewer frames, each covering more motion than a rendered one.
            let blur = s.look.blur * (rate / s.look.rate(s.look.out_fps)) as f32;
            let (look, tl) = (s.look, s.tl_start);
            let (w, h) = (look.w as usize, look.h as usize);
            let (raw_tx, raw_rx) = sync_channel::<(u64, View)>(2);
            std::thread::spawn(move || {
                let mut read = || Frame::read(&mut out, w, h);
                let mut window = Window::new();
                let mut i = 0u64;
                while window.fill(&mut read).is_ok() && !window.is_empty() {
                    if raw_tx.send((i, window.view())).is_err() || !window.advance() {
                        break;
                    }
                    i += 1;
                }
                if let Some(mut c) = child2.lock().unwrap().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            });
            let raw_rx = Arc::new(Mutex::new(raw_rx));
            let (done_tx, done_rx) = sync_channel::<(u64, Option<ColorImage>)>(BLUR_THREADS);
            let look = Arc::new(look);
            for _ in 0..if blur > 0.01 { BLUR_THREADS } else { 1 } {
                let (rx, tx, look, now) = (raw_rx.clone(), done_tx.clone(), look.clone(), now.clone());
                std::thread::spawn(move || loop {
                    let Ok((i, view)) = rx.lock().unwrap().recv() else { break };
                    let late = f64::from_bits(now.load(Ordering::Relaxed)) - (tl + i as f64 / rate);
                    // Falling behind: skip most frames outright and show the odd one without blur,
                    // so the picture catches up with the sound instead of trailing further and further.
                    let img = if late > 2.0 / rate {
                        (i % 4 == 0).then(|| look.develop(&view, 0.0))
                    } else {
                        Some(look.develop(&view, blur))
                    };
                    if tx.send((i, img)).is_err() {
                        break;
                    }
                });
            }
            drop(done_tx);
            std::thread::spawn(move || {
                let mut early = BTreeMap::new();
                let mut want = 0u64;
                while let Ok((i, img)) = done_rx.recv() {
                    early.insert(i, img);
                    while let Some(img) = early.remove(&want) {
                        if let Some(img) = img {
                            if tx.send((tl + want as f64 / rate, img)).is_err() {
                                return;
                            }
                            ctx.request_repaint();
                        }
                        want += 1;
                    }
                }
            });
        }
        Self { clip_id: s.clip_id, sig: s.sig, rx, pending: None, child, fps: rate, now }
    }
    /// The newest decoded frame due at timeline time `t`, skipping late ones.
    pub fn frame_for(&mut self, t: f64) -> Option<ColorImage> {
        self.now.store(t.to_bits(), Ordering::Relaxed);
        let mut out = None;
        loop {
            if self.pending.is_none() {
                match self.rx.try_recv() {
                    Ok(f) => self.pending = Some(f),
                    Err(_) => break,
                }
            }
            match &self.pending {
                Some((ts, _)) if *ts <= t + 0.5 / self.fps => out = self.pending.take().map(|p| p.1),
                _ => break,
            }
        }
        out
    }
}

impl Drop for VideoStream {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Plays a real file against a clock and reports how smooth it was.
    /// `REDITOR_CLIP=x.mp4 REDITOR_AT=20`; `REDITOR_PROXY=1` plays the stand-in.
    #[test]
    #[ignore]
    fn playback_on_real_footage() {
        let var = |k: &str| std::env::var(k).ok();
        let Some(clip) = var("REDITOR_CLIP") else { return };
        let at: f64 = var("REDITOR_AT").and_then(|v| v.parse().ok()).unwrap_or(10.0);
        let mut p = crate::model::Project::default();
        let pr = ff::probe(clip.as_ref()).unwrap();
        let m = crate::model::Media {
            path: clip.into(),
            name: String::new(),
            duration: pr.duration,
            has_video: true,
            has_audio: false,
            width: pr.width,
            height: pr.height,
            fps: pr.fps,
        };
        let path = match var("REDITOR_PROXY") {
            Some(_) => {
                let t = Instant::now();
                let x = crate::proxy::make(&m, &crate::proxy::dir()).unwrap();
                println!("proxy {:.1} s", t.elapsed().as_secs_f64());
                x
            }
            None => m.path.clone(),
        };
        let id = p.add_media(m);
        p.append_clip(id, 0);
        let mut c = p.clips[0].clone();
        for (name, fps) in [("plain", 60.0), ("preset", 60.0)] {
            if name == "preset" {
                c.apply(&crate::model::MOVEMENT);
            }
            let look = Look {
                path: path.clone(),
                src_fps: 60.0,
                speed: 1.0,
                w: 768,
                h: 432,
                sharpen: c.sharpen_filter(432),
                grade: Grade::of(&c),
                blur: c.blur,
                keep: None,
                out_fps: 60.0,
                gpu: var("REDITOR_PROXY").is_none(),
            };
            let mut times = Vec::new();
            for k in 0..4 {
                let t = Instant::now();
                let mut first = None;
                look.still_steps(at + k as f64 * 1.7, |_| {
                    first.get_or_insert(t.elapsed().as_millis());
                    true
                });
                times.push((first.unwrap(), t.elapsed().as_millis()));
            }
            println!("{name}: single frame (first, blurred) ms: {times:?}");
            let spec = StreamSpec { clip_id: 0, sig: 0, look, src_start: at, src_len: 6.0, tl_start: 0.0, fps };
            let t0 = Instant::now();
            let mut s = VideoStream::start(egui::Context::default(), spec);
            let (mut shown, mut first, mut last, mut worst) = (0, None, t0, Duration::ZERO);
            while t0.elapsed().as_secs_f64() < 5.0 {
                if s.frame_for(t0.elapsed().as_secs_f64()).is_some() {
                    shown += 1;
                    if first.is_none() {
                        first = Some(t0.elapsed());
                    } else {
                        worst = worst.max(last.elapsed());
                    }
                    last = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            println!("{name}: first frame {:?}, {:.0} fps, longest stall {worst:?}", first.unwrap(), shown as f64 / 5.0);
        }
    }
}
