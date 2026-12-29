//! Small stand-ins for recordings, made in the background and used by the preview only.
//! A 300 Mbps 1440p recording takes over half a second to show one frame; its stand-in takes
//! a few hundredths. Renders always read the original.

use crate::ff;
use crate::model::{hash_of, Media};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime};

const WIDTH: f64 = 768.0;
const KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

pub fn dir() -> PathBuf {
    std::env::temp_dir().join("reditor_preview")
}

/// Where the stand-in for this exact version of the file lives.
fn path_for(m: &Media, dir: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(&m.path).ok()?;
    let key = hash_of(&("v1", &m.path, meta.len(), meta.modified().ok()));
    Some(dir.join(format!("{key:016x}.mp4")))
}

fn is_small(m: &Media) -> bool {
    m.width as f64 <= WIDTH * 1.1
}

/// The stand-in if it has been made already.
pub fn ready(m: &Media, dir: &Path) -> Option<PathBuf> {
    let out = path_for(m, dir).filter(|p| p.is_file())?;
    // Mark as used, so the clean-up leaves it alone.
    if let Ok(f) = std::fs::File::options().write(true).open(&out) {
        let _ = f.set_modified(SystemTime::now());
    }
    Some(out)
}

/// Returns the stand-in, making it first if needed. None when the original should be used.
pub fn make(m: &Media, dir: &Path) -> Option<PathBuf> {
    if !m.has_video || is_small(m) {
        return None;
    }
    if let Some(have) = ready(m, dir) {
        return Some(have);
    }
    let out = path_for(m, dir)?;
    std::fs::create_dir_all(dir).ok()?;
    let part = out.with_extension(format!("{}.part", std::process::id()));
    let (w, h) = (WIDTH as u32, ((WIDTH * m.height as f64 / m.width as f64 / 2.0).round() as u32 * 2).max(2));
    let gpu = format!("scale_cuda={w}:{h}:interp_algo=lanczos:format=yuv420p,hwdownload,format=yuv420p");
    let cpu = format!("scale={w}:{h},format=yuv420p");
    let tries: [(&[&str], &str); 2] = [(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"], &gpu), (&["-hwaccel", "auto"], &cpu)];
    for (hw, vf) in tries {
        let ok = ff::background_cmd(ff::ffmpeg())
            .args(["-y", "-v", "error", "-nostdin"])
            .args(hw)
            .arg("-i")
            .arg(&m.path)
            .args(["-map", "0:v:0", "-an", "-sn", "-vf", vf])
            // Frequent keyframes make every seek short; original timestamps keep cuts exact.
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "fastdecode", "-crf", "15", "-g", "10", "-bf", "0"])
            .args(["-fps_mode", "passthrough", "-enc_time_base", "demux", "-video_track_timescale", "90000", "-f", "mp4"])
            .arg(&part)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let whole = ok && ff::probe(&part).is_ok_and(|p| p.has_video && (p.duration - m.duration).abs() < 0.5);
        if whole && std::fs::rename(&part, &out).is_ok() {
            return Some(out);
        }
    }
    let _ = std::fs::remove_file(&part);
    None
}

/// Deletes stand-ins nobody has used for two weeks.
pub fn clean(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let ours = e.path().extension().is_some_and(|x| x == "mp4" || x == "part");
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() > KEEP);
        if ours && old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// One at a time, in the order the files were added.
pub fn start_worker(done: impl Fn(usize, u64, Option<PathBuf>) + Send + 'static) -> Sender<(usize, u64, Media)> {
    let (tx, rx) = std::sync::mpsc::channel::<(usize, u64, Media)>();
    std::thread::spawn(move || {
        clean(&dir());
        while let Ok((id, project, m)) = rx.recv() {
            done(id, project, make(&m, &dir()));
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_in_matches_the_original_frame_for_frame() {
        if !ff::available() {
            return;
        }
        let dir = std::env::temp_dir().join("reditor_test_proxy");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("large.mkv");
        let st = ff::cmd(ff::ffmpeg())
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "color=c=black:s=1280x720:r=60:d=1", "-vf", "geq=lum='20+N*3':cb=128:cr=128"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-pix_fmt", "yuv420p"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());
        let pr = ff::probe(&src).unwrap();
        let m = Media {
            path: src,
            name: "b".into(),
            duration: pr.duration,
            has_video: true,
            has_audio: false,
            width: pr.width,
            height: pr.height,
            fps: pr.fps,
        };
        let out = make(&m, &dir).unwrap();
        assert_eq!(make(&m, &dir).unwrap(), out, "made once, then reused");
        let look = crate::preview::Look {
            path: out,
            src_fps: 60.0,
            speed: 1.0,
            w: 768,
            h: 432,
            sharpen: None,
            grade: None,
            blur: 0.0,
            keep: None,
            out_fps: 60.0,
            gpu: false,
        };
        for f in [0u32, 1, 17, 42, 59] {
            let img = look.still(f as f64 / 60.0).unwrap();
            let want = (20.0 + f as f64 * 3.0 - 16.0) * 255.0 / 219.0;
            let got = img.pixels[768 * 216 + 384].r() as f64;
            assert!((got - want).abs() < 1.8, "frame {f}: {got} instead of {want}");
        }
    }

    #[test]
    fn small_files_and_sounds_need_none() {
        let mut m = crate::model::tests::media(5.0, true);
        m.width = 640;
        assert!(make(&m, Path::new("missing")).is_none());
        assert!(make(&crate::model::tests::media(5.0, false), Path::new("missing")).is_none());
    }
}
