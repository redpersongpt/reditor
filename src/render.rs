//! Renders the timeline. Rust produces every output frame itself (decode, motion blur, grade) and
//! feeds the encoder one exact frame after another; ffmpeg mixes the sound and encodes.

use crate::ff;
use crate::flow::{Corners, View, Window};
use crate::frame::{Frame, Grade, PIX_FMT};
use crate::model::*;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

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
    /// Upscales too: YouTube gives 4K uploads far more bitrate, which keeps blur and grain clean.
    P2160,
    P1440,
    P1080,
    P720,
    P480,
}

impl Res {
    pub const ALL: [Res; 7] = [Res::Auto, Res::Source, Res::P2160, Res::P1440, Res::P1080, Res::P720, Res::P480];
    pub fn label(self) -> &'static str {
        match self {
            Res::Auto => "Automatic",
            Res::Source => "Same as source",
            Res::P2160 => "4K (best for YouTube)",
            Res::P1440 => "1440p",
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
    /// Encode on the NVIDIA card (high quality mode only).
    pub gpu: bool,
    pub out: String,
}

/// Adds the extension unless it is there already ("clip v1.2" keeps its ".2").
pub fn with_ext(path: &Path, ext: &str) -> PathBuf {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
        return path.to_path_buf();
    }
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{ext}"));
    PathBuf::from(s)
}

impl Settings {
    pub fn ext(&self) -> &'static str {
        "mp4"
    }
    pub fn out_path(&self) -> PathBuf {
        with_ext(Path::new(self.out.trim()), self.ext())
    }
}

fn even(x: f64) -> u32 {
    (((x / 2.0).round() * 2.0) as u32).max(2)
}

/// (video kbps, audio kbps) that fit `mb` megabytes over `dur` seconds, with container headroom.
pub fn bitrates(dur: f64, mb: f64) -> (f64, f64) {
    let total = mb * 1_000_000.0 * 8.0 / 1000.0 / dur.max(0.1) * 0.96;
    let audio = if total > 6000.0 {
        192.0
    } else if total > 1200.0 {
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
    let (sw, sh, _) = p.source_format();
    let short = sw.min(sh) as f64;
    let target: f64 = match s.res {
        Res::Source => short,
        Res::P2160 => 2160.0,
        Res::P1440 => 1440.0,
        Res::P1080 => 1080.0,
        Res::P720 => 720.0,
        Res::P480 => 480.0,
        Res::Auto => match vkbps {
            Some(k) if k < 900.0 => 480.0,
            Some(k) if k < 3500.0 => 720.0,
            Some(k) if k < 16000.0 => 1080.0,
            _ => short,
        },
    };
    let max = if s.res == Res::P2160 { f64::INFINITY } else { 1.0 };
    let k = (target / short).min(max);
    let fps = if s.fps > 0.0 { s.fps } else { p.fps() };
    (even(sw as f64 * k), even(sh as f64 * k), fps)
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

pub fn threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

// ---------- picture ----------

/// A clip's place in the output, in whole frames.
#[derive(Debug, PartialEq)]
struct Segment {
    clip: u64,
    from: u64,
    to: u64,
}

/// Whole-frame segments in order; frames between them are black. Neighbouring clips share the
/// same rounded boundary, so a cut can never open a gap or show a frame twice.
fn segments(p: &Project, fps: f64) -> Vec<Segment> {
    if p.mute[VIDEO] {
        return vec![];
    }
    let mut out: Vec<Segment> = Vec::new();
    for c in p.track_clips(VIDEO) {
        if !p.media[c.media].has_video {
            continue;
        }
        let from = ((c.start * fps).round() as u64).max(out.last().map_or(0, |s| s.to));
        let to = (c.end() * fps).round() as u64;
        if to > from {
            out.push(Segment { clip: c.id, from, to });
        }
    }
    out
}

pub struct DecodeSpec<'a> {
    pub path: &'a Path,
    pub src_fps: f64,
    /// Source time of the first frame wanted, and how much source to read.
    pub from: f64,
    pub len: f64,
    pub speed: f64,
    /// Rate at which frames come out, in timeline time.
    pub fps: f64,
    pub w: u32,
    pub h: u32,
    pub sharpen: Option<String>,
    /// Decode on the graphics card. Twice as fast for big recordings, but slow to start.
    pub gpu: bool,
}

/// ffmpeg arguments that write a clip's frames as raw 10-bit video to stdout.
pub fn decode_args(d: &DecodeSpec) -> Vec<String> {
    // Aim half a frame early: a cut sits exactly on a frame's timestamp, and rounding must not
    // make the seek skip that frame.
    let ss = (d.from - 0.5 / d.src_fps.max(1.0)).max(0.0);
    let lead = d.from - ss;
    let mut a = if d.gpu { strs(&["-hwaccel", "auto"]) } else { vec![] };
    a.push("-ss".into());
    a.push(format!("{ss:.6}"));
    a.push("-t".into());
    a.push(format!("{:.6}", d.len + lead));
    a.push("-i".into());
    a.push(d.path.to_string_lossy().into_owned());
    let mut f = vec![
        format!("setpts=(PTS-{lead:.6}/TB)/{:.6}", d.speed),
        format!("fps=fps={:.6}:start_time=0", d.fps),
        ff::fit_filter(d.w, d.h),
        format!("format={PIX_FMT}"),
    ];
    f.extend(d.sharpen.clone());
    a.extend(strs(&["-map", "0:v:0", "-an", "-sn", "-vf"]));
    a.push(f.join(","));
    a.extend(strs(&["-f", "rawvideo", "-pix_fmt", PIX_FMT, "pipe:1"]));
    a
}

enum Task {
    Black,
    /// Same picture as the frame before (slow motion, or the source ran out).
    Repeat,
    Work { view: View, blur: f32, keep: Option<Corners>, grade: Option<Arc<Grade>> },
}

fn tail(err: &str) -> String {
    let v: Vec<&str> = err.lines().rev().take(6).collect();
    v.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn drain(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        String::from_utf8_lossy(&v).into_owned()
    })
}

/// Decodes one segment and queues its frames. Returns false when the receiver is gone.
fn feed_clip(p: &Project, seg: &Segment, w: u32, h: u32, fps: f64, send: &mut dyn FnMut(Task) -> bool) -> Result<bool, String> {
    let c = p.clip(seg.clip).ok_or("clip not found")?;
    let m = &p.media[c.media];
    // Slow motion is blurred at the rate the frames were filmed, then repeated.
    let src_fps = standard_fps(m.fps);
    let rate = (src_fps * c.speed).min(fps);
    let spec = DecodeSpec {
        path: &m.path,
        src_fps,
        from: c.src_in,
        len: (seg.to - seg.from) as f64 / fps * c.speed + 2.0 / src_fps,
        speed: c.speed,
        fps: rate,
        w,
        h,
        sharpen: c.sharpen_filter(h),
        gpu: m.width >= 1280,
    };
    let mut child = ff::cmd(ff::ffmpeg())
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(decode_args(&spec))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start ffmpeg: {e}"))?;
    let err = drain(child.stderr.take().unwrap());
    let mut out = std::io::BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
    let grade = Grade::of(c).map(Arc::new);
    let mut next = || Frame::read(&mut out, w as usize, h as usize).map_err(|e| e.to_string());

    let mut window = Window::new();
    window.fill(&mut next)?;
    if window.is_empty() {
        drop(next);
        drop(out);
        let _ = child.wait();
        return Err(format!("Could not read {}:\n{}", m.name, tail(&err.join().unwrap_or_default())));
    }
    let (mut at, mut sent) = (0u64, None);
    let mut alive = true;
    for k in 0..seg.to - seg.from {
        let want = (k as f64 * rate / fps + 1e-6) as u64;
        while at < want && window.advance() {
            window.fill(&mut next)?;
            at += 1;
        }
        let task = if sent == Some(at) {
            Task::Repeat
        } else {
            Task::Work { view: window.view(), blur: c.blur, keep: c.keep, grade: grade.clone() }
        };
        sent = Some(at);
        if !send(task) {
            alive = false;
            break;
        }
    }
    drop(next);
    drop(out);
    let _ = child.kill();
    let _ = child.wait();
    Ok(alive)
}

fn develop(view: &View, blur: f32, keep: Option<&Corners>, grade: Option<&Grade>) -> Frame {
    let mut f = view.blurred(blur, keep).unwrap_or_else(|| view.cur().frame.clone());
    if let Some(g) = grade {
        g.apply(&mut f);
    }
    f
}

/// Produces every frame of the timeline in order, using all cores.
fn frames(p: &Project, w: u32, h: u32, fps: f64, total: u64, cancel: &AtomicBool, mut emit: impl FnMut(u64, &Frame) -> Result<(), String>) -> Result<(), String> {
    let n = threads();
    let stop = AtomicBool::new(false);
    let failed: Mutex<Option<String>> = Mutex::new(None);
    let halted = || stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed);
    std::thread::scope(|sc| {
        let (task_tx, task_rx) = sync_channel::<(u64, Task)>(n);
        let task_rx = Arc::new(Mutex::new(task_rx));
        let (done_tx, done_rx) = sync_channel::<(u64, Option<Frame>)>(n);
        let (failed, halted) = (&failed, &halted);
        sc.spawn(move || {
            let mut i = 0u64;
            let mut send = |t: Task, tx: &SyncSender<(u64, Task)>| {
                let ok = !halted() && tx.send((i, t)).is_ok();
                i += 1;
                ok
            };
            let mut at = 0u64;
            for seg in segments(p, fps) {
                let to = seg.to.min(total);
                while at < seg.from.min(total) {
                    if !send(Task::Black, &task_tx) {
                        return;
                    }
                    at += 1;
                }
                if to <= seg.from {
                    break;
                }
                let seg = Segment { to, ..seg };
                match feed_clip(p, &seg, w, h, fps, &mut |t| send(t, &task_tx)) {
                    Ok(true) => at = to,
                    Ok(false) => return,
                    Err(e) => {
                        *failed.lock().unwrap() = Some(e);
                        return;
                    }
                }
            }
            while at < total && send(Task::Black, &task_tx) {
                at += 1;
            }
        });
        for _ in 0..n {
            let (rx, tx) = (task_rx.clone(), done_tx.clone());
            sc.spawn(move || loop {
                let Ok((i, t)) = rx.lock().unwrap().recv() else { break };
                let f = match t {
                    Task::Black => Some(Frame::black(w as usize, h as usize)),
                    Task::Repeat => None,
                    Task::Work { view, blur, keep, grade } => Some(develop(&view, blur, keep.as_ref(), grade.as_deref())),
                };
                if halted() || tx.send((i, f)).is_err() {
                    break;
                }
            });
        }
        // Only the threads hold these now, so every queue closes when they finish.
        drop((task_rx, done_tx));
        let mut early: BTreeMap<u64, Option<Frame>> = BTreeMap::new();
        let mut want = 0u64;
        let mut last = Frame::black(w as usize, h as usize);
        let mut result = Ok(());
        'recv: while let Ok((i, f)) = done_rx.recv() {
            early.insert(i, f);
            while let Some(f) = early.remove(&want) {
                if let Some(f) = f {
                    last = f;
                }
                if let Err(e) = emit(want, &last) {
                    result = Err(e);
                    break 'recv;
                }
                want += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        drop(done_rx);
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled.".into());
        }
        result?;
        if let Some(e) = failed.lock().unwrap().take() {
            return Err(e);
        }
        if want < total {
            return Err(format!("The export stopped early ({want}/{total} frames)."));
        }
        Ok(())
    })
}

// ---------- sound ----------

pub struct AudioPlan {
    pub inputs: Vec<Vec<String>>,
    pub filter: String,
}

/// Every clip's sound delayed to its start, then mixed into `[aout]`. The picture is input 0.
pub fn audio_plan(p: &Project) -> AudioPlan {
    let mut inputs: Vec<Vec<String>> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut labels = Vec::new();
    let mut clips: Vec<&Clip> = p.clips.iter().collect();
    clips.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut boosted = false;
    for c in clips {
        let m = &p.media[c.media];
        if !m.has_audio || p.mute[c.track] || c.volume <= 0.001 {
            continue;
        }
        inputs.push(vec![
            "-ss".into(),
            format!("{:.6}", c.src_in),
            "-t".into(),
            format!("{:.6}", c.src_len()),
            "-i".into(),
            m.path.to_string_lossy().into_owned(),
        ]);
        let mut f = vec!["asetpts=PTS-STARTPTS".to_string()];
        if let Some(t) = c.sound_filter() {
            f.push(t);
        }
        let ms = (c.start * 1000.0).round() as i64;
        boosted |= c.volume > 1.0;
        f.push(format!("volume={:.3}", c.volume));
        f.push("aresample=48000".into());
        f.push("aformat=sample_fmts=fltp:channel_layouts=stereo".into());
        f.push(format!("adelay=delays={ms}:all=1"));
        let l = format!("a{}", labels.len());
        parts.push(format!("[{}:a:0]{}[{l}]", inputs.len(), f.join(",")));
        labels.push(l);
    }
    // Loud clips on top of each other would otherwise clip and crackle.
    let limit = if labels.len() > 1 || boosted { "alimiter=limit=0.97:level=disabled," } else { "" };
    match labels.len() {
        0 => {
            inputs.push(strs(&["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]));
            parts.push("[1:a]anull[aout]".into());
        }
        1 => parts.push(format!("[a0]{limit}apad[aout]")),
        n => {
            let ins: String = labels.iter().map(|l| format!("[{l}]")).collect();
            parts.push(format!("{ins}amix=inputs={n}:duration=longest:normalize=0,{limit}apad[aout]"));
        }
    }
    let mut filter = parts.join(";");
    let mut fades = String::new();
    if p.fade_in > 0.0 {
        fades += &format!("afade=t=in:d={:.3},", p.fade_in);
    }
    if p.fade_out > 0.0 {
        fades += &format!("afade=t=out:st={:.3}:d={:.3},", (p.duration() - p.fade_out).max(0.0), p.fade_out);
    }
    if !fades.is_empty() {
        filter = filter.replace("apad[aout]", &format!("{fades}apad[aout]"));
    }
    AudioPlan { inputs, filter }
}

// ---------- job ----------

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
        let status = Arc::new(Mutex::new(Status { stage: "Getting ready…".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (st, cn) = (status.clone(), cancel.clone());
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&p, &s, &st, &cn, &repaint)))
                .unwrap_or_else(|_| Err("The export stopped unexpectedly.".into()));
            st.lock().unwrap().done = Some(r);
            repaint();
        });
        Job { status, cancel }
    }
    pub fn running(&self) -> bool {
        self.status.lock().unwrap().done.is_none()
    }
}

/// Whether this machine can encode on an NVIDIA card. Checked once.
pub fn has_nvenc() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        ff::cmd(ff::ffmpeg())
            .args(["-v", "error", "-f", "lavfi", "-i", "color=s=640x360:r=30:d=0.1", "-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Removes the render's scratch folder however the render ends.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Deletes the unfinished file unless the render got to the end.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Encoder {
    child: Child,
    stdin: Option<std::io::BufWriter<ChildStdin>>,
    err: Option<std::thread::JoinHandle<String>>,
}

impl Encoder {
    fn start(args: &[String]) -> Result<Encoder, String> {
        let mut child = ff::cmd(ff::ffmpeg())
            .args(["-y", "-hide_banner", "-loglevel", "error", "-nostats"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start ffmpeg: {e}"))?;
        let stdin = child.stdin.take().map(|s| std::io::BufWriter::with_capacity(1 << 20, s));
        let err = child.stderr.take().map(drain);
        Ok(Encoder { child, stdin, err })
    }
    fn error(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        format!("ffmpeg error:\n{}", tail(&self.err.take().and_then(|e| e.join().ok()).unwrap_or_default()))
    }
    fn finish(mut self, cancel: &AtomicBool) -> Result<(), String> {
        use std::io::Write;
        if let Some(mut s) = self.stdin.take() {
            if s.flush().is_err() {
                return Err(self.error());
            }
        }
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled.".into());
            }
            match self.child.try_wait() {
                Ok(Some(st)) if st.success() => return Ok(()),
                Ok(Some(_)) | Err(_) => return Err(self.error()),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Harmless after a normal exit; stops the encoder when a render fails or is cancelled.
        let _ = self.child.kill();
        let _ = self.child.wait();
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

    /// Runs an ffmpeg command whose output is `total` seconds long, moving the bar over `base..base+span`.
    fn ffmpeg(&self, args: &[String], total: f64, base: f32, span: f32, stage: &str) -> Result<(), String> {
        self.stage(base, stage);
        let mut child = ff::cmd(ff::ffmpeg())
            .args(["-y", "-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start ffmpeg: {e}"))?;
        let err = drain(child.stderr.take().unwrap());
        // Progress is read on its own thread so cancelling works even when ffmpeg goes quiet.
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<f64>();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                    let _ = tx.send(us / 1e6);
                }
            }
        });
        let ok = loop {
            if let Ok(secs) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                self.status.lock().unwrap().progress = base + span * (secs / total).clamp(0.0, 1.0) as f32;
                (self.repaint)();
            }
            if self.cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Cancelled.".into());
            }
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) => {}
                Err(e) => return Err(e.to_string()),
            }
        };
        if !ok {
            return Err(format!("ffmpeg error:\n{}", tail(&err.join().unwrap_or_default())));
        }
        Ok(())
    }
}

/// Keeps players from guessing the colours wrong.
const COLOR: [&str; 8] = ["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"];

pub fn run(p: &Project, s: &Settings, status: &Mutex<Status>, cancel: &AtomicBool, repaint: &dyn Fn()) -> Result<PathBuf, String> {
    let cx = Ctx { status, cancel, repaint };
    let dur = p.duration();
    if dur < 0.05 {
        return Err("The timeline is empty.".into());
    }
    let out = s.out_path();
    if out.file_stem().is_none() || s.out.trim().is_empty() {
        return Err("Choose where to save the video.".into());
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("Could not create the folder: {e}"))?;
    }
    // Never write over a recording that is being edited.
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    if let Some(o) = real(&out) {
        if p.media.iter().any(|m| real(&m.path).as_ref() == Some(&o)) {
            return Err("This file is one of the clips in the project. Choose another name.".into());
        }
    }

    let (mut vk, ak) = bitrates(dur, s.target_mb);
    if s.mode == Mode::Size && vk < 60.0 {
        return Err(format!("A {dur:.0} second video does not fit in {} MB. Make it shorter or allow a larger file.", s.target_mb));
    }
    let (w, h, fps) = output_format(p, s, (s.mode == Mode::Size).then_some(vk));
    let total = ((dur * fps).round() as u64).max(1);
    let secs = total as f64 / fps;
    // Upscaling happens in the encoder; blur and grade run at the size the footage really has.
    let (sw, sh, _) = p.source_format();
    let (pw, ph) = if w > sw { (even(sw as f64), even(sh as f64)) } else { (w, h) };

    // Written under another name first, so a cancelled render never leaves a broken video behind.
    let part = Partial(out.with_file_name(format!("{}.partial.mp4", out.file_stem().unwrap().to_string_lossy())));
    let part_s = part.0.to_string_lossy().into_owned();
    let audio = audio_plan(p);
    let sound = |abps: &str| {
        let mut a: Vec<String> = Vec::new();
        a.extend(audio.inputs.iter().flatten().cloned());
        let mut b = vec!["-filter_complex".to_string(), audio.filter.clone()];
        b.extend(strs(&["-map", "0:v", "-map", "[aout]", "-c:a", "aac", "-b:a", abps, "-t"]));
        b.push(format!("{secs:.6}"));
        (a, b)
    };
    let raw_in = [
        strs(&["-f", "rawvideo", "-pix_fmt", PIX_FMT, "-video_size"]),
        vec![format!("{pw}x{ph}"), "-framerate".into(), format!("{fps:.6}")],
        strs(&COLOR),
        strs(&["-i", "pipe:0"]),
    ]
    .concat();
    let picture = |args: Vec<String>, base: f32, span: f32, stage: &str| -> Result<(), String> {
        cx.stage(base, stage);
        let mut enc = Encoder::start(&args)?;
        let t0 = Instant::now();
        let r = frames(p, pw, ph, fps, total, cancel, |i, f| {
            let level = p.level(i as f64 / fps);
            let written = if level < 1.0 {
                let mut f = f.clone();
                f.dim(level);
                f.write(enc.stdin.as_mut().unwrap())
            } else {
                f.write(enc.stdin.as_mut().unwrap())
            };
            if written.is_err() {
                return Err(enc.error());
            }
            if i % 5 == 4 {
                let rate = (i + 1) as f64 / t0.elapsed().as_secs_f64().max(0.01);
                let left = (total - i - 1) as f64 / rate;
                let line = format!("{stage} · {}/{total} frames · {rate:.0} fps · {} left", i + 1, fmt_time(left).trim_end_matches(|c| c != '.').trim_end_matches('.'));
                cx.stage(base + span * (i + 1) as f32 / total as f32, &line);
            }
            Ok(())
        });
        r?;
        cx.stage(base + span, "Finishing the file…");
        enc.finish(cancel)
    };
    let scale = if (pw, ph) == (w, h) { String::new() } else { format!("scale={w}:{h}:flags=lanczos+accurate_rnd,") };
    let finish = strs(&["-movflags", "+faststart"]);

    match s.mode {
        Mode::Size => {
            // The frames are made once and kept losslessly, because the encoder reads them twice.
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let tmp = TempDir(std::env::temp_dir().join(format!("reditor_render_{}_{nanos}", std::process::id())));
            std::fs::create_dir_all(&tmp.0).map_err(|e| format!("Could not create a temporary folder: {e}"))?;
            let master = tmp.0.join("frames.mkv").to_string_lossy().into_owned();
            let args = [raw_in, strs(&["-c:v", "libx264", "-preset", "ultrafast", "-qp", "0"]), strs(&COLOR), vec![master.clone()]].concat();
            picture(args, 0.0, 0.5, &format!("{w}x{h} {fps:.0}fps"))?;

            let log = tmp.0.join("pass").to_string_lossy().into_owned();
            let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
            let x264 = |pass: &str, vk: f64| {
                [
                    strs(&["-vf", "format=yuv420p", "-c:v", "libx264", "-preset", "slower", "-aq-mode", "3", "-b:v"]),
                    vec![format!("{vk:.0}k")],
                    strs(&["-pass", pass, "-passlogfile", &log]),
                    strs(&COLOR),
                ]
                .concat()
            };
            let input = strs(&["-i", &master]);
            let pass1 = [input.clone(), x264("1", vk), strs(&["-an", "-f", "null", null])].concat();
            cx.ffmpeg(&pass1, secs, 0.5, 0.2, "Pass 1")?;
            let target = s.target_mb * 1_000_000.0;
            let mut fits = false;
            for attempt in 0..4 {
                let (ain, amap) = sound(&format!("{ak:.0}k"));
                let args = [input.clone(), ain, amap, x264("2", vk), finish.clone(), vec![part_s.clone()]].concat();
                let label = if attempt == 0 { format!("Pass 2 · {vk:.0} kbps") } else { format!("Too large, trying again · {vk:.0} kbps") };
                cx.ffmpeg(&args, secs, 0.7, 0.3, &label)?;
                let size = std::fs::metadata(&part.0).map(|m| m.len() as f64).unwrap_or(f64::MAX);
                if size <= target {
                    fits = true;
                    break;
                }
                vk *= target / size * 0.96;
            }
            if !fits {
                return Err("Could not reach the requested file size.".into());
            }
        }
        Mode::HighQuality | Mode::Lossless => {
            let codec = if s.mode == Mode::Lossless {
                strs(&["-c:v", "libx264", "-preset", "veryfast", "-qp", "0"])
            } else if s.gpu && has_nvenc() {
                strs(&[
                    "-c:v", "h264_nvenc", "-preset", "p7", "-tune", "hq", "-rc", "vbr", "-cq", "16", "-b:v", "0", "-maxrate", "400M",
                    "-bufsize", "800M", "-multipass", "fullres", "-spatial-aq", "1", "-temporal-aq", "1", "-profile:v", "high",
                ])
            } else {
                strs(&["-c:v", "libx264", "-preset", "medium", "-crf", "13", "-aq-mode", "3", "-profile:v", "high"])
            };
            let (ain, amap) = sound("320k");
            let vf = vec!["-vf".into(), format!("{scale}format=yuv420p")];
            let args = [raw_in, ain, amap, vf, codec, strs(&COLOR), finish, vec![part_s]].concat();
            picture(args, 0.0, 0.99, &format!("{w}x{h} {fps:.0}fps"))?;
        }
    }
    std::fs::rename(&part.0, &out).map_err(|e| format!("Could not write the file (is it open somewhere?): {e}"))?;
    cx.stage(1.0, "Done");
    Ok(out)
}
/// Command-line rendering: `reditor --render project.reditor --out video.mp4 [--mode size|hq|lossless]
/// [--mb 8] [--gpu] [--res auto|source|2160|1440|1080|720|480] [--fps 60]`. Returns the exit code.
pub fn cli(args: &[String]) -> i32 {
    let mut project = None;
    let mut s = Settings { mode: Mode::HighQuality, target_mb: 8.0, res: Res::Auto, fps: 0.0, gpu: false, out: String::new() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().unwrap_or_default();
        match a.as_str() {
            "--out" => s.out = val(),
            "--mode" => {
                s.mode = match val().as_str() {
                    "size" => Mode::Size,
                    "lossless" => Mode::Lossless,
                    _ => Mode::HighQuality,
                }
            }
            "--mb" => s.target_mb = val().parse().unwrap_or(8.0),
            "--gpu" => s.gpu = true,
            "--fps" => s.fps = val().parse().unwrap_or(0.0),
            "--res" => {
                s.res = match val().as_str() {
                    "source" => Res::Source,
                    "2160" => Res::P2160,
                    "1440" => Res::P1440,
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
            eprintln!("usage: reditor --render project.reditor --out video.mp4 [--mode hq|size|lossless] [--mb 8] [--res 1440] [--fps 60] [--gpu]");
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
            println!("DONE {} ({:.1} s)", out.display(), started.elapsed().as_secs_f64());
            0
        }
        Err(e) => {
            eprintln!("ERROR: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::media;

    fn settings(mode: Mode) -> Settings {
        Settings { mode, target_mb: 8.0, res: Res::Auto, fps: 0.0, gpu: false, out: "x".into() }
    }

    #[test]
    fn bitrate_fits_target() {
        let (v, a) = bitrates(30.0, 8.0);
        let bytes = (v + a) * 1000.0 / 8.0 * 30.0;
        assert!(bytes < 8_000_000.0 * 0.97, "{bytes}");
        assert!(v > 1800.0, "{v}");
    }

    #[test]
    fn output_name_keeps_dots() {
        let mut s = settings(Mode::HighQuality);
        s.out = "C:/v/clip v1.2".into();
        assert_eq!(s.out_path(), PathBuf::from("C:/v/clip v1.2.mp4"));
        s.out = "a.MP4".into();
        assert_eq!(s.out_path(), PathBuf::from("a.MP4"));
    }

    #[test]
    fn resolution_follows_bitrate_and_only_4k_upscales() {
        let mut p = Project::default();
        let m = p.add_media(media(10.0, true));
        p.append_clip(m, VIDEO);
        let s = settings(Mode::Size);
        assert_eq!(output_format(&p, &s, Some(5000.0)), (1920, 1080, 60.0));
        assert_eq!(output_format(&p, &s, Some(1500.0)), (1280, 720, 60.0));
        assert_eq!(output_format(&p, &s, Some(500.0)).1, 480);
        p.media[m].width = 1280;
        p.media[m].height = 720;
        p.media[m].fps = 59.9965;
        let mut s2 = settings(Mode::HighQuality);
        s2.res = Res::P1080;
        assert_eq!(output_format(&p, &s2, None), (1280, 720, 60.0));
        s2.res = Res::P2160;
        assert_eq!(output_format(&p, &s2, None), (3840, 2160, 60.0));
    }

    #[test]
    fn cuts_share_a_frame_boundary() {
        let mut p = Project::default();
        let m = p.add_media(media(20.0, true));
        let mut id = p.append_clip(m, VIDEO);
        for t in [1.2345, 3.3333, 7.0071, 11.119] {
            id = p.split(id, t).unwrap();
        }
        let segs = segments(&p, 60.0);
        assert_eq!(segs.len(), 5);
        assert!(segs.windows(2).all(|w| w[0].to == w[1].from));
        assert_eq!((segs[0].from, segs[4].to), (0, 1200));
        p.mute[VIDEO] = true;
        assert!(segments(&p, 60.0).is_empty());
    }

    #[test]
    fn sound_is_placed_and_mixed() {
        let mut p = Project::default();
        let v = p.add_media(media(10.0, true));
        let a = p.add_media(media(30.0, false));
        p.append_clip(v, VIDEO);
        let c2 = p.append_clip(v, VIDEO);
        p.clip_mut(c2).unwrap().speed = 2.0;
        let song = p.append_clip(a, 1);
        p.clip_mut(song).unwrap().volume = 0.5;
        let plan = audio_plan(&p);
        let f = &plan.filter;
        assert_eq!(plan.inputs.len(), 3);
        assert!(f.contains("atempo=2.0") && f.contains("adelay=delays=10000:all=1") && f.contains("volume=0.500"), "{f}");
        assert!(f.contains("amix=inputs=3") && f.contains("alimiter"), "{f}");
        p.mute = vec![true; 3];
        assert!(audio_plan(&p).inputs[0].contains(&"anullsrc=r=48000:cl=stereo".to_string()));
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

    fn import(p: &mut Project, path: &Path) -> usize {
        let pr = ff::probe(path).unwrap();
        p.add_media(Media {
            path: path.to_path_buf(),
            name: "t".into(),
            duration: pr.duration,
            has_video: pr.has_video,
            has_audio: pr.has_audio,
            width: pr.width,
            height: pr.height,
            fps: pr.fps,
        })
    }

    /// `tag` keeps parallel tests from writing the same source files.
    fn sample_project(tag: &str) -> Option<Project> {
        if !ff::available() {
            eprintln!("ffmpeg not found, test skipped");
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
        import(&mut p, &vid);
        import(&mut p, &song);
        assert_eq!(p.media[0].width, 640);
        assert!(p.media[0].has_audio && !p.media[1].has_video);
        // video split in two, second half at 2x with the preset, song under it at half volume
        let c = p.append_clip(0, VIDEO);
        let right = p.split(c, 3.0).unwrap();
        {
            let r = p.clip_mut(right).unwrap();
            r.apply(&MOVEMENT);
            r.speed = 2.0;
        }
        p.clip_mut(c).unwrap().volume = 0.3;
        p.clip_mut(c).unwrap().blur = 0.5;
        let s = p.append_clip(1, 1);
        p.clip_mut(s).unwrap().volume = 0.5;
        p.clip_mut(s).unwrap().src_out = 4.5; // trimmed song
        Some(p)
    }

    fn render(p: &Project, s: &Settings) -> Result<PathBuf, String> {
        run(p, s, &Mutex::new(Status::default()), &AtomicBool::new(false), &|| {})
    }

    #[test]
    fn e2e_size_target_render() {
        let Some(p) = sample_project("size") else { return };
        let mut s = settings(Mode::Size);
        s.target_mb = 1.0;
        s.out = tmp("out_small").to_string_lossy().into_owned();
        let out = render(&p, &s).unwrap();
        let size = std::fs::metadata(&out).unwrap().len();
        assert!(size <= 1_000_000, "{size} bytes");
        let pr = ff::probe(&out).unwrap();
        // 3 s at 1x + 3 s of source at 2x = 4.5 s
        assert!((pr.duration - 4.5).abs() < 0.05, "duration {}", pr.duration);
        assert!(pr.has_audio && pr.has_video);
    }

    #[test]
    fn e2e_lossless_and_hq_render() {
        let Some(p) = sample_project("quality") else { return };
        for mode in [Mode::Lossless, Mode::HighQuality] {
            let mut s = settings(mode);
            s.out = tmp(&format!("out_{mode:?}")).to_string_lossy().into_owned();
            let out = render(&p, &s).unwrap();
            assert_eq!(out.extension().unwrap(), "mp4");
            let pr = ff::probe(&out).unwrap();
            assert!((pr.duration - 4.5).abs() < 0.05, "{mode:?} duration {}", pr.duration);
            assert_eq!((pr.width, pr.height, pr.fps), (640, 360, 60.0));
        }
    }

    /// A video whose every frame has its own brightness, so output frames can be identified.
    fn numbered(tag: &str, frames: u32) -> PathBuf {
        let path = tmp(&format!("numbered_{tag}.mp4"));
        make_source(
            &path,
            &[
                "-f", "lavfi", "-i", &format!("color=c=black:s=64x64:r=60:d={}", frames as f64 / 60.0),
                "-vf", "geq=lum='20+N*2':cb=128:cr=128", "-c:v", "libx264", "-qp", "0", "-g", "30", "-pix_fmt", "yuv420p",
            ],
        );
        path
    }

    #[test]
    fn e2e_fades_picture_and_sound() {
        if !ff::available() {
            return;
        }
        let dir = std::env::temp_dir().join("reditor_test_fade");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("source.mp4");
        make_source(&src, &["-f", "lavfi", "-i", "color=c=white:s=320x180:r=30:d=4", "-f", "lavfi", "-i", "sine=f=440:d=4", "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest"]);
        let mut p = Project::default();
        let pr = ff::probe(&src).unwrap();
        p.media.push(crate::model::Media { path: src, name: "k".into(), duration: pr.duration, has_video: true, has_audio: true, width: 320, height: 180, fps: 30.0 });
        p.clips.push(Clip::new(0, 0, 0, 0.0, 4.0));
        p.clips[0].soft = true;
        (p.fade_in, p.fade_out) = (1.0, 1.0);
        let plan = audio_plan(&p).filter;
        assert!(plan.contains("acompressor") && plan.contains("afade=t=in:d=1.000,afade=t=out:st=3.000:d=1.000,apad[aout]"), "{plan}");
        let mut s = settings(Mode::HighQuality);
        s.out = tmp("out_fade").to_string_lossy().into_owned();
        let out = render(&p, &s).unwrap();
        let read = |args: &[&str]| ff::cmd(ff::ffmpeg()).args(["-v", "error", "-i"]).arg(&out).args(args).arg("-").output().unwrap().stdout;
        // One grey byte per frame, 30 fps.
        let y = read(&["-an", "-vf", "scale=1:1", "-pix_fmt", "gray", "-f", "rawvideo"]);
        assert_eq!(y.len(), 120);
        assert!(y[0] < 5 && y[60] > 245 && y[119] < 15, "{} {} {}", y[0], y[60], y[119]);
        assert!((115..=140).contains(&y[15]) && (115..=140).contains(&y[105]), "{} {}", y[15], y[105]);
        let pcm = read(&["-vn", "-ac", "1", "-ar", "8000", "-f", "f32le"]);
        let x: Vec<f32> = pcm.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let loud = |t: f64| {
            let i = (t * 8000.0) as usize;
            (x[i..i + 400].iter().map(|v| v * v).sum::<f32>() / 400.0).sqrt()
        };
        let mid = loud(2.0);
        assert!(mid > 0.01 && loud(0.0) < mid * 0.2 && loud(3.94) < mid * 0.2, "{} {mid} {}", loud(0.0), loud(3.94));
        assert!((0.3..0.7).contains(&(loud(3.48) / mid)), "{}", loud(3.48) / mid);
    }
    /// Which source frame each output frame shows (None = black).
    fn shown(p: &Project, fps: f64) -> Vec<Option<u32>> {
        let total = (p.duration() * fps).round() as u64;
        let mut out = Vec::new();
        frames(p, 64, 64, fps, total, &AtomicBool::new(false), |i, f| {
            assert_eq!(i, out.len() as u64);
            let y = f.y()[32 * 64 + 32] as f32 / 4.0;
            out.push((y > 18.0).then(|| ((y - 20.0) / 2.0).round() as u32));
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn e2e_cuts_are_frame_exact() {
        if !ff::available() {
            return;
        }
        let mut p = Project::default();
        let m = import(&mut p, &numbered("cuts", 100));
        let whole = p.append_clip(m, VIDEO);
        assert_eq!(shown(&p, 60.0), (0..100).map(Some).collect::<Vec<_>>());
        // cutting a clip into pieces must not change a single frame
        let mut id = whole;
        for f in [7.0, 8.0, 31.0, 59.0, 83.0] {
            id = p.split(id, f / 60.0).unwrap();
        }
        assert_eq!(shown(&p, 60.0), (0..100).map(Some).collect::<Vec<_>>());
        // removing a piece leaves exactly that hole
        let hole = p.track_clips(VIDEO)[3].id; // frames 31..59
        p.remove(hole);
        let want: Vec<Option<u32>> = (0..100).map(|f| (!(31..59).contains(&f)).then_some(f)).collect();
        assert_eq!(shown(&p, 60.0), want);
    }

    #[test]
    fn e2e_speed_changes_are_even() {
        if !ff::available() {
            return;
        }
        let mut p = Project::default();
        let m = import(&mut p, &numbered("speed", 80));
        let c = p.append_clip(m, VIDEO);
        p.clip_mut(c).unwrap().speed = 0.5;
        let slow = shown(&p, 60.0);
        assert_eq!(slow.len(), 160);
        assert!(slow.iter().enumerate().all(|(i, f)| *f == Some(i as u32 / 2)), "{slow:?}");
        p.clip_mut(c).unwrap().speed = 2.0;
        let fast: Vec<u32> = shown(&p, 60.0).into_iter().flatten().collect();
        assert_eq!(fast.len(), 40);
        assert!(fast.windows(2).all(|w| w[1] - w[0] == 2), "{fast:?}");
    }

    #[test]
    fn e2e_refuses_to_overwrite_its_own_source() {
        if !ff::available() {
            return;
        }
        let path = numbered("guard", 10);
        let before = std::fs::read(&path).unwrap();
        let mut p = Project::default();
        let m = import(&mut p, &path);
        p.append_clip(m, VIDEO);
        let mut s = settings(Mode::HighQuality);
        s.out = path.to_string_lossy().into_owned();
        assert!(render(&p, &s).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn e2e_cancel_and_failure_leave_no_file() {
        let Some(mut p) = sample_project("cancel") else { return };
        let mut s = settings(Mode::HighQuality);
        s.out = tmp("out_cancel.mp4").to_string_lossy().into_owned();
        let _ = std::fs::remove_file(s.out_path());
        let r = run(&p, &s, &Mutex::new(Status::default()), &AtomicBool::new(true), &|| {});
        assert!(r.is_err());
        p.media[0].path = "missing.mp4".into();
        let e = render(&p, &s).unwrap_err();
        assert!(e.contains("Could not read"), "{e}");
        assert!(!s.out_path().exists() && !tmp("out_cancel.partial.mp4").exists());
    }
}