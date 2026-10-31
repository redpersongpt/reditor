//! Turns the timeline into one ffmpeg filter graph and encodes it.

use crate::ff;
use crate::model::*;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    /// Two-pass x264 that fits a target file size (Discord, WhatsApp...).
    Size,
    HighQuality,
    Lossless,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Res {
    Auto,
    Source,
    P1080,
    P720,
    P480,
}

impl Res {
    pub const ALL: [Res; 5] = [Res::Auto, Res::Source, Res::P1080, Res::P720, Res::P480];
    pub fn label(self) -> &'static str {
        match self {
            Res::Auto => "Otomatik",
            Res::Source => "Kaynak",
            Res::P1080 => "1080p",
            Res::P720 => "720p",
            Res::P480 => "480p",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub mode: Mode,
    pub target_mb: f64,
    pub res: Res,
    /// 0 = source (max 60).
    pub fps: f64,
    /// Interpolated sub-frames per output frame for optical-flow motion blur.
    pub blur_samples: u32,
    pub out: String,
}

impl Settings {
    pub fn ext(&self) -> &'static str {
        "mp4"
    }
    pub fn out_path(&self) -> PathBuf {
        PathBuf::from(&self.out).with_extension(self.ext())
    }
}

fn even(x: f64) -> u32 {
    (((x / 2.0).round() * 2.0) as u32).max(2)
}

/// (video kbps, audio kbps) that fit `mb` megabytes over `dur` seconds, with container headroom.
pub fn bitrates(dur: f64, mb: f64) -> (f64, f64) {
    let total = mb * 1_000_000.0 * 8.0 / 1000.0 / dur.max(0.1) * 0.96;
    let audio = if total > 1200.0 {
        128.0
    } else if total > 500.0 {
        96.0
    } else {
        64.0
    };
    (total - audio, audio)
}

/// Output width, height and fps. `vkbps` lets `Res::Auto` pick a resolution the bitrate can carry.
pub fn output_format(p: &Project, s: &Settings, vkbps: Option<f64>) -> (u32, u32, f64) {
    let (sw, sh, sfps) = p.source_format();
    let short = sw.min(sh) as f64;
    let target: f64 = match s.res {
        Res::Source => short,
        Res::P1080 => 1080.0,
        Res::P720 => 720.0,
        Res::P480 => 480.0,
        Res::Auto => match vkbps {
            Some(k) if k < 900.0 => 480.0,
            Some(k) if k < 2500.0 => 720.0,
            Some(_) => 1080.0,
            None => short,
        },
    };
    let k = (target / short).min(1.0);
    let fps = if s.fps > 0.0 { s.fps } else { sfps.min(60.0) };
    (even(sw as f64 * k), even(sh as f64 * k), (fps * 1000.0).round() / 1000.0)
}

pub struct Plan {
    pub inputs: Vec<Vec<String>>,
    pub filter: String,
    pub total: f64,
}

fn blur_filters(clip: &Clip, src_fps: f64, out_fps: f64, samples: u32) -> Vec<String> {
    if clip.blur <= 0.01 {
        return vec![];
    }
    let amount = clip.blur as f64;
    let eff = src_fps * clip.speed;
    if eff >= out_fps * 1.5 {
        // High-fps footage: blend real frames, like a long shutter.
        let n = ((eff / out_fps) * amount).round().clamp(2.0, 64.0) as u32;
        vec![format!("fps={eff:.3}"), format!("tmix=frames={n}")]
    } else {
        // RSMB-style: synthesise in-between frames with motion-compensated interpolation, then blend.
        let m = samples.max(2);
        let n = ((m as f64) * amount).round().clamp(2.0, m as f64) as u32;
        vec![
            format!("minterpolate=fps={:.3}:mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1", out_fps * m as f64),
            format!("tmix=frames={n}"),
        ]
    }
}

/// Blurred clips rendered ahead of time: clip id → concat list of its chunk files.
pub type Prerendered = HashMap<u64, PathBuf>;

pub struct Chunk {
    pub args: Vec<String>,
    /// Output frames of this chunk, for progress.
    pub frames: f64,
    pub fps: f64,
}

/// Frames of extra footage around each chunk so the motion search sees the same neighbours
/// it would in a single pass; trimmed off again before joining.
const PAD_FRAMES: i64 = 15;

/// Motion-compensated interpolation is single-threaded, so blurred clips are cut into
/// frame-aligned chunks that can be rendered side by side and joined losslessly.
pub fn blur_chunks(
    p: &Project,
    w: u32,
    h: u32,
    fps: f64,
    samples: u32,
    dir: &Path,
    threads: usize,
) -> Result<(Prerendered, Vec<Chunk>), String> {
    let blurred: Vec<&Clip> = if p.mute[VIDEO] {
        vec![]
    } else {
        p.track_clips(VIDEO).into_iter().filter(|c| c.blur > 0.01 && p.media[c.media].has_video).collect()
    };
    let total: f64 = blurred.iter().map(|c| c.dur()).sum();
    let chunk_len = (total / (threads.max(1) * 2) as f64).max(1.0);
    let mut pre = HashMap::new();
    let mut jobs = Vec::new();
    for c in blurred {
        let m = &p.media[c.media];
        let frames = (c.dur() * fps).round().max(1.0) as i64;
        let n = ((c.dur() / chunk_len).ceil() as i64).clamp(1, frames);
        let mut list = String::new();
        for k in 0..n {
            let (f0, f1) = (frames * k / n, frames * (k + 1) / n);
            // Context before the chunk, limited by how much source exists before it.
            let avail = ((f0 as f64 / fps + c.src_in / c.speed) * fps).floor() as i64;
            let pad = PAD_FRAMES.min(avail).max(0);
            let ss = c.src_in + (f0 - pad) as f64 / fps * c.speed;
            let len = (f1 - f0 + pad + PAD_FRAMES) as f64 / fps * c.speed;
            let mut f = vec![format!("setpts=(PTS-STARTPTS)/{:.6}", c.speed), ff::fit_filter(w, h)];
            if let Some(col) = c.color_filter() {
                f.push(col);
            }
            f.extend(blur_filters(c, m.fps, fps, samples));
            f.push(format!("fps={fps}"));
            f.push(format!("trim=start_frame={pad}:end_frame={}", pad + f1 - f0));
            f.push("setpts=PTS-STARTPTS".into());
            f.push("format=yuv420p".into());
            let name = format!("c{}_{k}.mkv", c.id);
            list.push_str(&format!("file '{name}'\n"));
            let mut args = strs(&["-y", "-hide_banner", "-loglevel", "error", "-nostats", "-ss"]);
            args.extend([
                format!("{ss:.6}"),
                "-t".into(),
                format!("{len:.6}"),
                "-i".into(),
                m.path.to_string_lossy().into_owned(),
                "-an".into(),
                "-vf".into(),
                f.join(","),
            ]);
            args.extend(strs(&["-c:v", "libx264", "-preset", "ultrafast", "-qp", "0"]));
            args.push(dir.join(name).to_string_lossy().into_owned());
            jobs.push(Chunk { args, frames: (f1 - f0) as f64, fps });
        }
        let list_path = dir.join(format!("c{}.txt", c.id));
        std::fs::write(&list_path, list).map_err(|e| format!("Geçici dosya yazılamadı: {e}"))?;
        pre.insert(c.id, list_path);
    }
    Ok((pre, jobs))
}

/// Removes the render's scratch folder however the render ends.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

pub fn build_plan(p: &Project, w: u32, h: u32, fps: f64, blur_samples: u32, pre: &Prerendered) -> Result<Plan, String> {
    let total = p.duration();
    if total < 0.05 {
        return Err("Timeline boş.".into());
    }
    let mut inputs: Vec<Vec<String>> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let input_for = |inputs: &mut Vec<Vec<String>>, c: &Clip| {
        inputs.push(vec![
            "-ss".into(),
            format!("{:.6}", c.src_in),
            "-t".into(),
            format!("{:.6}", c.src_len()),
            "-i".into(),
            p.media[c.media].path.to_string_lossy().into_owned(),
        ]);
        inputs.len() - 1
    };

    // Video: black base, every clip overlaid at its own timestamp (gaps stay black).
    parts.push(format!("color=c=black:s={w}x{h}:r={fps}:d={total:.6},format=yuv420p[base0]"));
    let mut last = "base0".to_string();
    let mut video_input: Vec<(u64, usize)> = Vec::new();
    if !p.mute[VIDEO] {
        for (vi, c) in p.track_clips(VIDEO).into_iter().enumerate() {
            let m = &p.media[c.media];
            if !m.has_video {
                continue;
            }
            let mut f = Vec::new();
            let idx = if let Some(list) = pre.get(&c.id) {
                // Already scaled, coloured and blurred by the parallel pre-pass.
                inputs.push(vec![
                    "-f".into(),
                    "concat".into(),
                    "-safe".into(),
                    "0".into(),
                    "-i".into(),
                    list.to_string_lossy().into_owned(),
                ]);
                f.push("setpts=PTS-STARTPTS".to_string());
                inputs.len() - 1
            } else {
                let idx = input_for(&mut inputs, c);
                video_input.push((c.id, idx));
                f.push(format!("setpts=(PTS-STARTPTS)/{:.6}", c.speed));
                f.push(ff::fit_filter(w, h));
                if let Some(col) = c.color_filter() {
                    f.push(col);
                }
                f.extend(blur_filters(c, m.fps, fps, blur_samples));
                idx
            };
            f.push(format!("fps={fps}"));
            f.push("format=yuv420p".into());
            f.push(format!("setpts=PTS-STARTPTS+{:.6}/TB", c.start));
            parts.push(format!("[{idx}:v:0]{}[v{vi}]", f.join(",")));
            let next = format!("base{}", vi + 1);
            parts.push(format!("[{last}][v{vi}]overlay=eof_action=pass:repeatlast=0[{next}]"));
            last = next;
        }
    }
    parts.push(format!("[{last}]format=yuv420p[vout]"));

    // Audio: every clip's sound delayed to its start, then mixed.
    let mut labels = Vec::new();
    let mut clips: Vec<&Clip> = p.clips.iter().collect();
    clips.sort_by(|a, b| a.start.total_cmp(&b.start));
    for c in clips {
        let m = &p.media[c.media];
        if !m.has_audio || p.mute[c.track] || c.volume <= 0.001 {
            continue;
        }
        let idx = match video_input.iter().find(|(id, _)| *id == c.id) {
            Some((_, i)) => *i,
            None => input_for(&mut inputs, c),
        };
        let mut f = vec!["asetpts=PTS-STARTPTS".to_string()];
        if let Some(t) = atempo_chain(c.speed) {
            f.push(t);
        }
        let ms = (c.start * 1000.0).round() as i64;
        f.push(format!("volume={:.3}", c.volume));
        f.push("aresample=48000".into());
        f.push("aformat=sample_fmts=fltp:channel_layouts=stereo".into());
        f.push(format!("adelay=delays={ms}:all=1"));
        let l = format!("a{}", labels.len());
        parts.push(format!("[{idx}:a:0]{}[{l}]", f.join(",")));
        labels.push(l);
    }
    match labels.len() {
        0 => {
            inputs.push(vec![
                "-f".into(),
                "lavfi".into(),
                "-t".into(),
                format!("{total:.6}"),
                "-i".into(),
                "anullsrc=r=48000:cl=stereo".into(),
            ]);
            parts.push(format!("[{}:a]anull[aout]", inputs.len() - 1));
        }
        1 => parts.push(format!("[{}]apad[aout]", labels[0])),
        n => {
            let ins: String = labels.iter().map(|l| format!("[{l}]")).collect();
            parts.push(format!("{ins}amix=inputs={n}:duration=longest:normalize=0,apad[aout]"));
        }
    }
    Ok(Plan { inputs, filter: parts.join(";"), total })
}

fn ffmpeg_args(plan: &Plan, codec: &[String], out: &str) -> Vec<String> {
    let mut a: Vec<String> = ["-y", "-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for i in &plan.inputs {
        a.extend(i.iter().cloned());
    }
    a.extend([
        "-filter_complex".into(),
        plan.filter.clone(),
        "-map".into(),
        "[vout]".into(),
        "-map".into(),
        "[aout]".into(),
        "-t".into(),
        format!("{:.6}", plan.total),
    ]);
    a.extend(codec.iter().cloned());
    a.push(out.to_string());
    a
}

#[derive(Clone, Default, Debug)]
pub struct Status {
    pub progress: f32,
    pub stage: String,
    pub done: Option<Result<PathBuf, String>>,
}

pub struct Job {
    pub status: Arc<Mutex<Status>>,
    pub cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn start(p: Project, s: Settings, repaint: impl Fn() + Send + 'static) -> Job {
        let status = Arc::new(Mutex::new(Status { stage: "Hazırlanıyor…".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (st, cn) = (status.clone(), cancel.clone());
        std::thread::spawn(move || {
            let r = run(&p, &s, &st, &cn, &repaint);
            st.lock().unwrap().done = Some(r);
            repaint();
        });
        Job { status, cancel }
    }
    pub fn running(&self) -> bool {
        self.status.lock().unwrap().done.is_none()
    }
}

struct Ctx<'a> {
    status: &'a Mutex<Status>,
    cancel: &'a AtomicBool,
    repaint: &'a dyn Fn(),
}

impl Ctx<'_> {
    fn stage(&self, progress: f32, stage: &str) {
        let mut s = self.status.lock().unwrap();
        s.progress = progress;
        s.stage = stage.to_string();
        drop(s);
        (self.repaint)();
    }

    fn ffmpeg(&self, args: &[String], total: f64, base: f32, span: f32, stage: &str) -> Result<(), String> {
        self.stage(base, stage);
        let mut child = ff::cmd(ff::ffmpeg())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("ffmpeg başlatılamadı: {e}"))?;
        let mut stderr = child.stderr.take().unwrap();
        let err_thread = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });
        // Progress is read on its own thread so cancelling works even when ffmpeg goes quiet.
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<f64>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                if let Some(v) = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms=")) {
                    if let Ok(us) = v.trim().parse::<f64>() {
                        let _ = tx.send(us / 1e6);
                    }
                }
            }
        });
        let ok = loop {
            if let Ok(secs) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                let r = (secs / total).clamp(0.0, 1.0) as f32;
                self.status.lock().unwrap().progress = base + span * r;
                (self.repaint)();
            }
            if self.cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("İptal edildi.".into());
            }
            if let Ok(Some(st)) = child.try_wait() {
                break st.success();
            }
        };
        let err = err_thread.join().unwrap_or_default();
        if self.cancel.load(Ordering::Relaxed) {
            return Err("İptal edildi.".into());
        }
        if !ok {
            let tail: Vec<&str> = err.lines().rev().take(6).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            return Err(format!("ffmpeg hatası:\n{}", tail.join("\n")));
        }
        Ok(())
    }
}

impl Ctx<'_> {
    /// Runs chunk jobs `threads` at a time; progress comes from each job's `-progress` file.
    fn pool(&self, jobs: Vec<Chunk>, threads: usize, base: f32, span: f32, stage: &str, dir: &Path) -> Result<(), String> {
        self.stage(base, stage);
        let total: f64 = jobs.iter().map(|j| j.frames).sum::<f64>().max(1.0);
        let mut queue: VecDeque<(usize, Chunk)> = jobs.into_iter().enumerate().collect();
        struct Running {
            child: Child,
            frames: f64,
            fps: f64,
            log: PathBuf,
            progress: PathBuf,
        }
        let mut running: Vec<Running> = Vec::new();
        let kill_all = |running: &mut Vec<Running>| {
            for r in running.iter_mut() {
                let _ = r.child.kill();
                let _ = r.child.wait();
            }
        };
        let mut done = 0.0f64;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                kill_all(&mut running);
                return Err("İptal edildi.".into());
            }
            while running.len() < threads.max(1) {
                let Some((i, job)) = queue.pop_front() else { break };
                let log = dir.join(format!("log{i}.txt"));
                let progress = dir.join(format!("progress{i}.txt"));
                let spawned = std::fs::File::create(&log).map_err(|e| e.to_string()).and_then(|f| {
                    ff::cmd(ff::ffmpeg())
                        .arg("-progress")
                        .arg(&progress)
                        .args(&job.args)
                        .stdout(Stdio::null())
                        .stderr(Stdio::from(f))
                        .spawn()
                        .map_err(|e| format!("ffmpeg başlatılamadı: {e}"))
                });
                match spawned {
                    Ok(child) => running.push(Running { child, frames: job.frames, fps: job.fps, log, progress }),
                    Err(e) => {
                        kill_all(&mut running);
                        return Err(e);
                    }
                }
            }
            if running.is_empty() {
                break;
            }
            let mut k = 0;
            while k < running.len() {
                match running[k].child.try_wait() {
                    Ok(Some(st)) => {
                        let r = running.remove(k);
                        if !st.success() {
                            kill_all(&mut running);
                            let err = std::fs::read_to_string(&r.log).unwrap_or_default();
                            let tail: Vec<&str> = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
                            return Err(format!("ffmpeg hatası (motion blur):\n{}", tail.join("\n")));
                        }
                        done += r.frames;
                    }
                    Ok(None) => k += 1,
                    Err(e) => {
                        kill_all(&mut running);
                        return Err(e.to_string());
                    }
                }
            }
            let partial: f64 = running
                .iter()
                .map(|r| {
                    let text = std::fs::read_to_string(&r.progress).unwrap_or_default();
                    let secs = text
                        .lines()
                        .rev()
                        .find_map(|l| l.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()))
                        .unwrap_or(0.0)
                        / 1e6;
                    (secs * r.fps).clamp(0.0, r.frames)
                })
                .sum();
            self.status.lock().unwrap().progress = base + span * ((done + partial) / total).clamp(0.0, 1.0) as f32;
            (self.repaint)();
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        Ok(())
    }
}

/// Command-line rendering: `reditor --render proje.reditor --out video.mp4 [--mode size|hq|lossless]
/// [--mb 8] [--samples 4] [--res auto|source|1080|720|480] [--fps 60]`. Returns the exit code.
pub fn cli(args: &[String]) -> i32 {
    let mut project = None;
    let mut s = Settings { mode: Mode::Size, target_mb: 8.0, res: Res::Auto, fps: 0.0, blur_samples: 4, out: String::new() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().unwrap_or_default();
        match a.as_str() {
            "--out" => s.out = val(),
            "--mode" => {
                s.mode = match val().as_str() {
                    "hq" => Mode::HighQuality,
                    "lossless" => Mode::Lossless,
                    _ => Mode::Size,
                }
            }
            "--mb" => s.target_mb = val().parse().unwrap_or(8.0),
            "--samples" => s.blur_samples = val().parse().unwrap_or(4),
            "--fps" => s.fps = val().parse().unwrap_or(0.0),
            "--res" => {
                s.res = match val().as_str() {
                    "source" => Res::Source,
                    "1080" => Res::P1080,
                    "720" => Res::P720,
                    "480" => Res::P480,
                    _ => Res::Auto,
                }
            }
            other => project = Some(PathBuf::from(other)),
        }
    }
    let p = match project.as_deref().map(Project::load) {
        Some(Ok(p)) => p,
        Some(Err(e)) => {
            eprintln!("{e}");
            return 2;
        }
        None => {
            eprintln!("kullanım: reditor --render proje.reditor --out video.mp4");
            return 2;
        }
    };
    if s.out.is_empty() {
        s.out = project.unwrap().with_extension("mp4").to_string_lossy().into_owned();
    }
    let status = Arc::new(Mutex::new(Status::default()));
    let cancel = AtomicBool::new(false);
    let started = std::time::Instant::now();
    let st = status.clone();
    let last = Mutex::new(String::new());
    let report = move || {
        let s = st.lock().unwrap();
        let line = format!("{:>3.0}% {}", s.progress * 100.0, s.stage);
        let mut l = last.lock().unwrap();
        if *l != line {
            println!("{line}");
            *l = line;
        }
    };
    match run(&p, &s, &status, &cancel, &report) {
        Ok(out) => {
            println!("BİTTİ {} ({:.1} sn)", out.display(), started.elapsed().as_secs_f64());
            0
        }
        Err(e) => {
            eprintln!("HATA: {e}");
            1
        }
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

pub fn run(
    p: &Project,
    s: &Settings,
    status: &Mutex<Status>,
    cancel: &AtomicBool,
    repaint: &dyn Fn(),
) -> Result<PathBuf, String> {
    let cx = Ctx { status, cancel, repaint };
    let total = p.duration();
    if total < 0.05 {
        return Err("Timeline boş.".into());
    }
    let out = s.out_path();
    if let Some(dir) = out.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Klasör oluşturulamadı: {e}"))?;
        }
    }
    let out_s = out.to_string_lossy().into_owned();

    let (mut vk, ak) = bitrates(total, s.target_mb);
    if s.mode == Mode::Size && vk < 60.0 {
        return Err(format!(
            "{total:.0} saniyelik video {} MB'a sığmıyor. Daha kısa kes ya da hedefi büyüt.",
            s.target_mb
        ));
    }
    let (w, h, fps) = output_format(p, s, (s.mode == Mode::Size).then_some(vk));

    // Motion blur first, once, spread over every core; the encode then reads finished frames.
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = TempDir(std::env::temp_dir().join(format!("reditor_render_{}_{nanos}", std::process::id())));
    std::fs::create_dir_all(&tmp.0).map_err(|e| format!("Geçici klasör oluşturulamadı: {e}"))?;
    let threads = threads();
    let (pre, chunks) = blur_chunks(p, w, h, fps, s.blur_samples, &tmp.0, threads)?;
    let mut base = 0.0f32;
    if !chunks.is_empty() {
        let stage = format!("Motion blur · {} parça, {threads} çekirdek", chunks.len());
        cx.pool(chunks, threads, 0.0, 0.75, &stage, &tmp.0)?;
        base = 0.75;
    }
    let span = 1.0 - base;
    let plan = build_plan(p, w, h, fps, s.blur_samples, &pre)?;

    match s.mode {
        Mode::Size => {
            let target = s.target_mb * 1_000_000.0;
            let log = tmp.0.join("pass");
            let log_s = log.to_string_lossy().into_owned();
            let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
            let pass1 = [
                strs(&["-c:v", "libx264", "-preset", "medium", "-b:v"]),
                vec![format!("{vk:.0}k")],
                strs(&["-pass", "1", "-passlogfile", &log_s, "-c:a", "aac", "-b:a", "64k", "-f", "null"]),
            ]
            .concat();
            cx.ffmpeg(&ffmpeg_args(&plan, &pass1, null), total, base, span * 0.4, &format!("1. geçiş · {w}x{h} {fps}fps"))?;
            let mut result = Err("Hedef boyuta sığdırılamadı.".to_string());
            for attempt in 0..3 {
                let pass2 = [
                    strs(&["-c:v", "libx264", "-preset", "medium", "-b:v"]),
                    vec![format!("{vk:.0}k")],
                    strs(&["-pass", "2", "-passlogfile", &log_s, "-c:a", "aac", "-b:a"]),
                    vec![format!("{ak:.0}k")],
                    strs(&["-movflags", "+faststart"]),
                ]
                .concat();
                let label = if attempt == 0 {
                    format!("2. geçiş · {vk:.0} kbps")
                } else {
                    format!("Boyut aşıldı, tekrar · {vk:.0} kbps")
                };
                cx.ffmpeg(&ffmpeg_args(&plan, &pass2, &out_s), total, base + span * 0.4, span * 0.6, &label)?;
                let size = std::fs::metadata(&out).map(|m| m.len() as f64).unwrap_or(f64::MAX);
                if size <= target {
                    result = Ok(());
                    break;
                }
                vk *= target / size * 0.95;
            }
            result?;
        }
        Mode::HighQuality => {
            let codec = strs(&[
                "-c:v", "libx264", "-preset", "slow", "-crf", "18", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart",
            ]);
            cx.ffmpeg(&ffmpeg_args(&plan, &codec, &out_s), total, base, span, &format!("Kodlanıyor · {w}x{h} {fps}fps"))?;
        }
        Mode::Lossless => {
            let codec = strs(&[
                "-c:v", "libx264", "-preset", "veryfast", "-qp", "0", "-c:a", "aac", "-b:a", "320k", "-movflags", "+faststart",
            ]);
            cx.ffmpeg(&ffmpeg_args(&plan, &codec, &out_s), total, base, span, &format!("Kayıpsız · {w}x{h} {fps}fps"))?;
        }
    }
    cx.stage(1.0, "Bitti");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::media;

    fn settings(mode: Mode) -> Settings {
        Settings { mode, target_mb: 8.0, res: Res::Auto, fps: 0.0, blur_samples: 4, out: "x".into() }
    }

    #[test]
    fn bitrate_fits_target() {
        let (v, a) = bitrates(30.0, 8.0);
        let bytes = (v + a) * 1000.0 / 8.0 * 30.0;
        assert!(bytes < 8_000_000.0 * 0.97, "{bytes}");
        assert!(v > 1800.0, "{v}");
    }

    #[test]
    fn auto_resolution_follows_bitrate() {
        let mut p = Project::default();
        let m = p.add_media(media(10.0, true));
        p.append_clip(m, VIDEO);
        let s = settings(Mode::Size);
        assert_eq!(output_format(&p, &s, Some(5000.0)), (1920, 1080, 60.0));
        assert_eq!(output_format(&p, &s, Some(1500.0)), (1280, 720, 60.0));
        assert_eq!(output_format(&p, &s, Some(500.0)).1, 480);
        // never upscales
        let mut s2 = settings(Mode::HighQuality);
        s2.res = Res::P1080;
        p.media[m].width = 1280;
        p.media[m].height = 720;
        assert_eq!(output_format(&p, &s2, None), (1280, 720, 60.0));
    }

    #[test]
    fn plan_positions_clips_and_mixes_audio() {
        let mut p = Project::default();
        let v = p.add_media(media(10.0, true));
        let a = p.add_media(media(30.0, false));
        let c1 = p.append_clip(v, VIDEO);
        let c2 = p.append_clip(v, VIDEO);
        p.clip_mut(c2).unwrap().speed = 2.0;
        // 60 fps footage at 60 fps output: blur needs synthesised in-between frames
        p.clip_mut(c1).unwrap().blur = 0.5;
        p.clip_mut(c1).unwrap().saturation = 1.4;
        let song = p.append_clip(a, 1);
        p.clip_mut(song).unwrap().volume = 0.5;
        let plan = build_plan(&p, 1280, 720, 60.0, 4, &HashMap::new()).unwrap();
        let f = &plan.filter;
        assert_eq!(plan.inputs.len(), 3, "two video clips reuse their input for audio, plus the song");
        assert!(f.contains("setpts=PTS-STARTPTS+10.000000/TB"), "{f}");
        assert!(f.contains("setpts=(PTS-STARTPTS)/2.000000"), "{f}");
        assert!(f.contains("minterpolate"), "{f}");
        assert!(f.contains("eq=saturation=1.400"), "{f}");
        assert!(f.contains("atempo=2.0"), "{f}");
        assert!(f.contains("adelay=delays=10000:all=1"), "{f}");
        assert!(f.contains("volume=0.500"), "{f}");
        assert!(f.contains("amix=inputs=3"), "{f}");
        assert!((plan.total - 30.0).abs() < 1e-9);
    }

    #[test]
    fn muted_track_is_left_out() {
        let mut p = Project::default();
        let v = p.add_media(media(5.0, true));
        p.append_clip(v, VIDEO);
        p.mute[VIDEO] = true;
        let plan = build_plan(&p, 640, 360, 30.0, 4, &HashMap::new()).unwrap();
        assert!(!plan.filter.contains("overlay"));
        assert!(plan.inputs.last().unwrap().contains(&"anullsrc=r=48000:cl=stereo".to_string()));
    }

    #[test]
    fn blur_chunks_cover_every_frame_once() {
        let mut p = Project::default();
        let v = p.add_media(media(30.0, true));
        let a = p.append_clip(v, VIDEO);
        let b = p.append_clip(v, VIDEO);
        p.clip_mut(a).unwrap().blur = 0.5;
        p.clip_mut(a).unwrap().src_in = 2.0; // 28 s used
        p.clip_mut(b).unwrap().blur = 0.0; // unblurred clips are left to the main graph
        let dir = std::env::temp_dir().join("reditor_chunks_test");
        std::fs::create_dir_all(&dir).unwrap();
        let (pre, jobs) = blur_chunks(&p, 1280, 720, 60.0, 4, &dir, 8).unwrap();
        assert_eq!(pre.len(), 1);
        assert!(jobs.len() >= 8, "{} chunks", jobs.len());
        let frames: f64 = jobs.iter().map(|j| j.frames).sum();
        assert_eq!(frames, (28.0f64 * 60.0).round());
        // the first chunk gets the full lead-in because the clip starts 2 s into the file
        let vf = &jobs[0].args[jobs[0].args.iter().position(|x| x == "-vf").unwrap() + 1];
        assert!(vf.contains(&format!("trim=start_frame={PAD_FRAMES}:")), "{vf}");
        let list = std::fs::read_to_string(&pre[&a]).unwrap();
        assert_eq!(list.lines().count(), jobs.len());
        // the main graph reads the joined chunks instead of re-running the blur
        let plan = build_plan(&p, 1280, 720, 60.0, 4, &pre).unwrap();
        assert!(!plan.filter.contains("minterpolate"), "{}", plan.filter);
        assert!(plan.inputs[0].contains(&"concat".to_string()));
    }

    #[test]
    fn high_fps_footage_uses_frame_blending() {
        let mut c = Clip::new(0, 0, VIDEO, 0.0, 1.0);
        c.blur = 0.5;
        let f = blur_filters(&c, 240.0, 60.0, 4);
        assert_eq!(f, vec!["fps=240.000".to_string(), "tmix=frames=2".to_string()]);
        c.blur = 1.0;
        assert_eq!(blur_filters(&c, 240.0, 60.0, 4)[1], "tmix=frames=4");
    }

    // ---- End-to-end tests against a real ffmpeg (skipped when it is missing). ----

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join("reditor_test");
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    fn make_source(path: &PathBuf, args: &[&str]) {
        let st = ff::cmd(ff::ffmpeg()).args(["-y", "-v", "error"]).args(args).arg(path).status().unwrap();
        assert!(st.success());
    }

    /// `tag` keeps parallel tests from writing the same source files.
    fn sample_project(tag: &str) -> Option<Project> {
        if !ff::available() {
            eprintln!("ffmpeg yok, test atlandı");
            return None;
        }
        let vid = tmp(&format!("src_video_{tag}.mp4"));
        let song = tmp(&format!("src_song_{tag}.m4a"));
        make_source(
            &vid,
            &[
                "-f", "lavfi", "-i", "testsrc2=s=640x360:r=60:d=6", "-f", "lavfi", "-i", "sine=f=440:d=6",
                "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest",
            ],
        );
        make_source(&song, &["-f", "lavfi", "-i", "sine=f=660:d=10", "-c:a", "aac"]);
        let mut p = Project::default();
        for path in [&vid, &song] {
            let pr = ff::probe(path).unwrap();
            p.add_media(Media {
                path: path.clone(),
                name: "t".into(),
                duration: pr.duration,
                has_video: pr.has_video,
                has_audio: pr.has_audio,
                width: pr.width,
                height: pr.height,
                fps: pr.fps,
            });
        }
        assert_eq!(p.media[0].width, 640);
        assert!(p.media[0].has_audio && !p.media[1].has_video);
        // video split in two, second half at 2x with motion blur + colour, song under it at half volume
        let c = p.append_clip(0, VIDEO);
        let right = p.split(c, 3.0).unwrap();
        {
            let r = p.clip_mut(right).unwrap();
            r.speed = 2.0;
            r.blur = 0.5;
            r.saturation = 1.6;
            r.vibrance = 0.5;
        }
        p.clip_mut(c).unwrap().volume = 0.3;
        p.clip_mut(c).unwrap().blur = 0.5; // 1x: optical-flow path; the 2x half uses frame blending
        let s = p.append_clip(1, 1);
        p.clip_mut(s).unwrap().volume = 0.5;
        p.clip_mut(s).unwrap().src_out = 4.5; // trimmed song
        Some(p)
    }

    fn render_to(p: &Project, s: &Settings) -> PathBuf {
        let status = Mutex::new(Status::default());
        let cancel = AtomicBool::new(false);
        run(p, s, &status, &cancel, &|| {}).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn e2e_size_target_render() {
        let Some(p) = sample_project("size") else { return };
        let mut s = settings(Mode::Size);
        s.target_mb = 1.0;
        s.out = tmp("out_small").to_string_lossy().into_owned();
        let out = render_to(&p, &s);
        let size = std::fs::metadata(&out).unwrap().len();
        assert!(size <= 1_000_000, "{size} bytes");
        let pr = ff::probe(&out).unwrap();
        // 3 s at 1x + 3 s of source at 2x = 4.5 s
        assert!((pr.duration - 4.5).abs() < 0.15, "duration {}", pr.duration);
        assert!(pr.has_audio && pr.has_video);
    }

    #[test]
    fn e2e_lossless_and_hq_render() {
        let Some(p) = sample_project("quality") else { return };
        for mode in [Mode::Lossless, Mode::HighQuality] {
            let mut s = settings(mode);
            s.out = tmp(&format!("out_{mode:?}")).to_string_lossy().into_owned();
            let out = render_to(&p, &s);
            assert_eq!(out.extension().unwrap(), "mp4");
            let pr = ff::probe(&out).unwrap();
            assert!((pr.duration - 4.5).abs() < 0.15, "{mode:?} duration {}", pr.duration);
            assert_eq!((pr.width, pr.height), (640, 360));
        }
    }
}
