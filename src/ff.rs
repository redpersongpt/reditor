//! ffmpeg / ffprobe helpers: locating the binaries, probing media, grabbing frames.

use anyhow::{anyhow, bail, Result};
use eframe::egui::ColorImage;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Looks next to the executable (and in an `ffmpeg` subfolder) first, then falls back to PATH.
fn find_tool(name: &str) -> PathBuf {
    let exe = exe_name(name);
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(d) = std::env::var("REDITOR_FFMPEG_DIR") {
        dirs.push(PathBuf::from(d));
    }
    if let Ok(me) = std::env::current_exe() {
        for anc in me.ancestors().skip(1).take(4) {
            dirs.push(anc.to_path_buf());
            dirs.push(anc.join("ffmpeg"));
        }
    }
    // Only tests need this; a released program shouldn't carry the path of the build machine.
    #[cfg(test)]
    dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("ffmpeg"));
    for d in dirs {
        let c = d.join(&exe);
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from(name)
}

pub fn ffmpeg() -> &'static Path {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| find_tool("ffmpeg"))
}

pub fn ffprobe() -> &'static Path {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| find_tool("ffprobe"))
}

/// A command that never pops up a console window on Windows.
pub fn cmd(tool: &Path) -> Command {
    let mut c = Command::new(tool);
    c.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// Like `cmd`, but gives way to everything else, so editing stays smooth meanwhile.
pub fn background_cmd(tool: &Path) -> Command {
    let mut c = cmd(tool);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        c.creation_flags(0x0800_0000 | 0x4000);
    }
    c
}

pub fn available() -> bool {
    let ok = |p: &Path| {
        cmd(p)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    ok(ffmpeg()) && ok(ffprobe())
}

#[derive(Clone, Debug)]
pub struct Probe {
    pub duration: f64,
    pub has_video: bool,
    pub has_audio: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

fn parse_rate(s: &str) -> Option<f64> {
    let (a, b) = s.split_once('/')?;
    let a: f64 = a.parse().ok()?;
    let b: f64 = b.parse().ok()?;
    (a > 0.0 && b > 0.0).then(|| a / b)
}

fn num(v: &serde_json::Value) -> Option<f64> {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64())
}

pub fn probe(path: &Path) -> Result<Probe> {
    let out = cmd(ffprobe())
        .args(["-v", "error", "-print_format", "json", "-show_streams", "-show_format"])
        .arg(path)
        .stderr(Stdio::piped())
        .output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let mut p = Probe { duration: 0.0, has_video: false, has_audio: false, width: 0, height: 0, fps: 30.0 };
    let mut stream_dur: f64 = 0.0;
    for s in v["streams"].as_array().into_iter().flatten() {
        if let Some(d) = num(&s["duration"]) {
            stream_dur = stream_dur.max(d);
        }
        match s["codec_type"].as_str() {
            Some("video") if s["disposition"]["attached_pic"].as_i64() != Some(1) && !p.has_video => {
                p.has_video = true;
                p.width = s["width"].as_u64().unwrap_or(0) as u32;
                p.height = s["height"].as_u64().unwrap_or(0) as u32;
                p.fps = s["avg_frame_rate"]
                    .as_str()
                    .and_then(parse_rate)
                    .or_else(|| s["r_frame_rate"].as_str().and_then(parse_rate))
                    .filter(|f| *f > 1.0 && *f < 1000.0)
                    .unwrap_or(30.0);
                let mut rot = s["tags"]["rotate"].as_str().and_then(|r| r.parse::<i64>().ok()).unwrap_or(0);
                for sd in s["side_data_list"].as_array().into_iter().flatten() {
                    if let Some(r) = sd["rotation"].as_i64().or_else(|| sd["rotation"].as_f64().map(|f| f as i64)) {
                        rot = r;
                    }
                }
                if rot.rem_euclid(180) == 90 {
                    std::mem::swap(&mut p.width, &mut p.height);
                }
            }
            Some("audio") => p.has_audio = true,
            _ => {}
        }
    }
    p.duration = num(&v["format"]["duration"]).unwrap_or(stream_dur);
    if !(p.duration > 0.0) {
        bail!("no duration found; still images are not supported");
    }
    if !p.has_video && !p.has_audio {
        return Err(anyhow!("no video or audio in this file"));
    }
    Ok(p)
}

/// Scale into exactly `w`x`h`, letterboxing as needed.
pub fn fit_filter(w: u32, h: u32) -> String {
    format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=lanczos+accurate_rnd:out_color_matrix=bt709:out_range=tv,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1"
    )
}

pub fn grab_frame(path: &Path, t: f64, w: u32, h: u32) -> Result<ColorImage> {
    let vf = fit_filter(w, h);
    let out = cmd(ffmpeg())
        .args(["-v", "error", "-ss", &format!("{:.3}", t.max(0.0)), "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-an", "-vf", &vf, "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stderr(Stdio::null())
        .output()?;
    let need = (w * h * 4) as usize;
    if out.stdout.len() < need {
        bail!("no frame decoded");
    }
    Ok(ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &out.stdout[..need]))
}

/// Peak amplitude per 1/50 s, mono.
pub const PEAKS_PER_SEC: f64 = 50.0;

pub fn peaks(path: &Path) -> Result<Vec<f32>> {
    let mut child = cmd(ffmpeg())
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", "4000", "-f", "s16le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut out = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
    let mut peaks = Vec::new();
    let mut buf = vec![0u8; 16384];
    let mut carry: Vec<u8> = Vec::new();
    let (mut cur, mut n) = (0f32, 0usize);
    loop {
        let k = out.read(&mut buf)?;
        if k == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..k]);
        let usable = carry.len() / 2 * 2;
        for ch in carry[..usable].chunks_exact(2) {
            let s = i16::from_le_bytes([ch[0], ch[1]]) as f32 / 32768.0;
            cur = cur.max(s.abs());
            n += 1;
            if n == 80 {
                peaks.push(cur);
                cur = 0.0;
                n = 0;
            }
        }
        carry.drain(..usable);
    }
    if n > 0 {
        peaks.push(cur);
    }
    let _ = child.wait();
    Ok(peaks)
}
