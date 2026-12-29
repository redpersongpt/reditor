//! Preview audio: one ffmpeg decoder per audible clip, mixed in the output callback.
//! The callback's sample counter is the master clock for playback.

use crate::ff;
use crate::model::*;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Buf = Arc<Mutex<VecDeque<f32>>>;

struct Voice {
    clip: u64,
    sig: u64,
    /// Output-sample range (relative to play start) this voice covers.
    start: u64,
    end: u64,
    gain: f32,
    buf: Buf,
    /// Frames that came due before the decoder delivered them; dropped to stay in sync.
    skip: usize,
    stop: Arc<AtomicBool>,
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Shared {
    playing: AtomicBool,
    pos: AtomicU64,
    voices: Mutex<Vec<Voice>>,
}

pub struct AudioEngine {
    stream: Option<cpal::Stream>,
    shared: Arc<Shared>,
    sr: u32,
    origin: f64,
}

fn on_err(e: cpal::StreamError) {
    eprintln!("sound error: {e}");
}

fn fill(shared: &Shared, data: &mut [f32], ch: usize) {
    data.iter_mut().for_each(|s| *s = 0.0);
    if !shared.playing.load(Ordering::Relaxed) {
        return;
    }
    let n = data.len() / ch;
    let pos = shared.pos.load(Ordering::Relaxed);
    if let Ok(mut voices) = shared.voices.try_lock() {
        for v in voices.iter_mut() {
            let a = v.start.max(pos);
            let b = v.end.min(pos + n as u64);
            if a >= b {
                continue;
            }
            let Ok(mut buf) = v.buf.try_lock() else {
                v.skip += (b - a) as usize;
                continue;
            };
            let drop_n = v.skip.min(buf.len() / 2);
            buf.drain(..drop_n * 2);
            v.skip -= drop_n;
            for f in a..b {
                let i = (f - pos) as usize * ch;
                if v.skip > 0 {
                    v.skip += 1;
                    continue;
                }
                match (buf.pop_front(), buf.pop_front()) {
                    (Some(l), Some(r)) => {
                        if ch >= 2 {
                            data[i] += l * v.gain;
                            data[i + 1] += r * v.gain;
                        } else {
                            data[i] += (l + r) * 0.5 * v.gain;
                        }
                    }
                    _ => v.skip += 1,
                }
            }
        }
    }
    shared.pos.fetch_add(n as u64, Ordering::Relaxed);
    data.iter_mut().for_each(|s| *s = s.clamp(-1.0, 1.0));
}

fn spawn_decoder(path: &Path, src_start: f64, src_len: f64, filter: Option<String>, sr: u32) -> (Buf, Arc<AtomicBool>) {
    let buf: Buf = Arc::new(Mutex::new(VecDeque::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let af = filter.unwrap_or_else(|| "anull".into());
    let child = ff::cmd(ff::ffmpeg())
        .args(["-v", "error", "-ss", &format!("{src_start:.4}"), "-t", &format!("{src_len:.4}"), "-i"])
        .arg(path)
        .args(["-vn", "-af", &af, "-ac", "2", "-ar", &sr.to_string(), "-f", "f32le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        let (b, st) = (buf.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut out = child.stdout.take().unwrap();
            let cap = sr as usize * 2 * 3;
            let mut chunk = vec![0u8; 16384];
            let mut carry: Vec<u8> = Vec::new();
            while !st.load(Ordering::Relaxed) {
                let k = match out.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => k,
                };
                carry.extend_from_slice(&chunk[..k]);
                let usable = carry.len() / 4 * 4;
                {
                    let mut g = b.lock().unwrap();
                    g.extend(carry[..usable].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])));
                }
                carry.drain(..usable);
                while b.lock().unwrap().len() > cap && !st.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
    (buf, stop)
}

impl AudioEngine {
    pub fn new() -> Self {
        let shared = Arc::new(Shared { playing: AtomicBool::new(false), pos: AtomicU64::new(0), voices: Mutex::new(Vec::new()) });
        let (stream, sr) = match Self::open(shared.clone()) {
            Ok((s, sr)) => (Some(s), sr),
            Err(e) => {
                eprintln!("could not open the sound device: {e}");
                (None, 48000)
            }
        };
        Self { stream, shared, sr, origin: 0.0 }
    }

    fn open(shared: Arc<Shared>) -> anyhow::Result<(cpal::Stream, u32)> {
        let host = cpal::default_host();
        let dev = host.default_output_device().ok_or_else(|| anyhow::anyhow!("no output device"))?;
        let sup = dev.default_output_config()?;
        let fmt = sup.sample_format();
        let cfg: cpal::StreamConfig = sup.into();
        let sr = cfg.sample_rate.0;
        let ch = cfg.channels as usize;
        let stream = match fmt {
            cpal::SampleFormat::F32 => dev.build_output_stream(
                &cfg,
                move |d: &mut [f32], _: &cpal::OutputCallbackInfo| fill(&shared, d, ch),
                on_err,
                None,
            )?,
            cpal::SampleFormat::I16 => {
                let mut tmp: Vec<f32> = Vec::new();
                dev.build_output_stream(
                    &cfg,
                    move |d: &mut [i16], _: &cpal::OutputCallbackInfo| {
                        tmp.resize(d.len(), 0.0);
                        fill(&shared, &mut tmp, ch);
                        for (o, s) in d.iter_mut().zip(&tmp) {
                            *o = (s * 32767.0) as i16;
                        }
                    },
                    on_err,
                    None,
                )?
            }
            other => anyhow::bail!("unsupported sample format {other:?}"),
        };
        stream.play()?;
        Ok((stream, sr))
    }

    pub fn available(&self) -> bool {
        self.stream.is_some()
    }

    pub fn play(&mut self, origin: f64) {
        self.shared.playing.store(false, Ordering::Relaxed);
        self.shared.voices.lock().unwrap().clear();
        self.shared.pos.store(0, Ordering::Relaxed);
        self.origin = origin;
        self.shared.playing.store(true, Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        self.shared.playing.store(false, Ordering::Relaxed);
        self.shared.voices.lock().unwrap().clear();
    }

    /// Current playback position on the timeline, driven by the sound card.
    pub fn clock(&self) -> Option<f64> {
        self.stream.as_ref()?;
        Some(self.origin + self.shared.pos.load(Ordering::Relaxed) as f64 / self.sr as f64)
    }

    /// Starts decoders for clips that are playing or about to, drops stale ones, applies volume.
    pub fn sync(&mut self, p: &Project, t: f64) {
        if self.stream.is_none() {
            return;
        }
        let sr = self.sr as f64;
        let pos = self.shared.pos.load(Ordering::Relaxed);
        let gain = |c: &Clip| if p.mute[c.track] { 0.0 } else { c.volume };
        let level = p.level(t);
        let mut voices = self.shared.voices.lock().unwrap();
        voices.retain(|v| v.end > pos && p.clip(v.clip).is_some_and(|c| c.sig() == v.sig));
        for v in voices.iter_mut() {
            if let Some(c) = p.clip(v.clip) {
                v.gain = gain(c) * level;
            }
        }
        for c in &p.clips {
            let m = &p.media[c.media];
            if !m.has_audio || gain(c) <= 0.0 || c.end() <= t || c.start > t + 2.0 {
                continue;
            }
            if voices.iter().any(|v| v.clip == c.id) {
                continue;
            }
            let tl_start = c.start.max(t);
            let src_start = c.src_at(tl_start);
            let src_len = c.src_out - src_start;
            if src_len < 0.01 {
                continue;
            }
            let (buf, stop) = spawn_decoder(&m.path, src_start, src_len, c.sound_filter(), self.sr);
            voices.push(Voice {
                clip: c.id,
                sig: c.sig(),
                start: ((tl_start - self.origin) * sr).max(0.0) as u64,
                end: ((c.end() - self.origin) * sr).max(0.0) as u64,
                gain: gain(c) * level,
                buf,
                skip: 0,
                stop,
            });
        }
    }
}
