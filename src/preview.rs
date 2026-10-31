//! Preview decoding: single frames while scrubbing, a frame stream per clip while playing.

use crate::ff;
use eframe::egui::{self, ColorImage};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::mpsc::{channel, sync_channel, Receiver};
use std::sync::{Arc, Condvar, Mutex};

pub struct FrameReq {
    pub key: u64,
    pub path: PathBuf,
    pub t: f64,
    pub w: u32,
    pub h: u32,
    pub vf: Option<String>,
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
            if let Ok(img) = ff::grab_frame(&req.path, req.t, req.w, req.h, req.vf.as_deref()) {
                if tx.send((req.key, img)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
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
    pub path: PathBuf,
    pub src_start: f64,
    pub src_len: f64,
    pub speed: f64,
    /// Timeline time of the first decoded frame.
    pub tl_start: f64,
    pub w: u32,
    pub h: u32,
    pub fps: f64,
    pub color: Option<String>,
}

pub struct VideoStream {
    pub clip_id: u64,
    pub sig: u64,
    rx: Receiver<(f64, ColorImage)>,
    pending: Option<(f64, ColorImage)>,
    child: Arc<Mutex<Option<Child>>>,
    fps: f64,
}

impl VideoStream {
    pub fn start(ctx: egui::Context, s: StreamSpec) -> Self {
        let mut vf = format!("setpts=(PTS-STARTPTS)/{:.6},fps={},{}", s.speed, s.fps, ff::fit_filter(s.w, s.h));
        if let Some(c) = &s.color {
            vf.push(',');
            vf.push_str(c);
        }
        let spawned = ff::cmd(ff::ffmpeg())
            .args(["-v", "error", "-ss", &format!("{:.3}", s.src_start), "-t", &format!("{:.3}", s.src_len), "-i"])
            .arg(&s.path)
            .args(["-an", "-vf", &vf, "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let (tx, rx) = sync_channel(3);
        let child = Arc::new(Mutex::new(None));
        if let Ok(mut c) = spawned {
            let mut out = c.stdout.take().unwrap();
            *child.lock().unwrap() = Some(c);
            let child2 = child.clone();
            let (w, h, fps, tl) = (s.w as usize, s.h as usize, s.fps, s.tl_start);
            std::thread::spawn(move || {
                let mut buf = vec![0u8; w * h * 4];
                let mut i = 0u64;
                while out.read_exact(&mut buf).is_ok() {
                    let img = ColorImage::from_rgba_unmultiplied([w, h], &buf);
                    if tx.send((tl + i as f64 / fps, img)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                    i += 1;
                }
                if let Some(mut c) = child2.lock().unwrap().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            });
        }
        Self { clip_id: s.clip_id, sig: s.sig, rx, pending: None, child, fps: s.fps }
    }

    /// The newest decoded frame due at timeline time `t`, skipping late ones.
    pub fn frame_for(&mut self, t: f64) -> Option<ColorImage> {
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
