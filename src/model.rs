//! Project data: imported media, clips on tracks, and the editing operations on them.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

pub const TRACKS: usize = 3;
pub const VIDEO: usize = 0;
pub const TRACK_NAMES: [&str; TRACKS] = ["Video", "Ses 1", "Ses 2"];
pub const MIN_CLIP: f64 = 0.05;
pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 4.0;
const EPS: f64 = 1e-6;

pub fn hash_of<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

pub fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let m = (t / 60.0).floor();
    let s = t - m * 60.0;
    format!("{}:{:05.2}", m as u64, s)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Media {
    pub path: PathBuf,
    pub name: String,
    pub duration: f64,
    pub has_video: bool,
    pub has_audio: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// Video files go on the video track, anything with sound may go on an audio track
/// (a video placed there contributes only its audio).
pub fn accepts(track: usize, m: &Media) -> bool {
    if track == VIDEO {
        m.has_video
    } else {
        m.has_audio
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: u64,
    pub media: usize,
    pub track: usize,
    /// Position on the timeline, seconds.
    pub start: f64,
    /// Used range of the source file, seconds.
    pub src_in: f64,
    pub src_out: f64,
    pub speed: f64,
    pub volume: f32,
    pub saturation: f32,
    pub vibrance: f32,
    pub contrast: f32,
    pub brightness: f32,
    /// Motion blur amount (shutter fraction), 0 = off.
    pub blur: f32,
}

impl Clip {
    pub fn new(id: u64, media: usize, track: usize, start: f64, src_len: f64) -> Self {
        Clip {
            id,
            media,
            track,
            start,
            src_in: 0.0,
            src_out: src_len,
            speed: 1.0,
            volume: 1.0,
            saturation: 1.0,
            vibrance: 0.0,
            contrast: 1.0,
            brightness: 0.0,
            blur: 0.0,
        }
    }
    pub fn src_len(&self) -> f64 {
        self.src_out - self.src_in
    }
    pub fn dur(&self) -> f64 {
        self.src_len() / self.speed
    }
    pub fn end(&self) -> f64 {
        self.start + self.dur()
    }
    pub fn src_at(&self, t: f64) -> f64 {
        self.src_in + (t - self.start) * self.speed
    }
    pub fn contains(&self, t: f64) -> bool {
        t >= self.start - EPS && t < self.end() - EPS
    }
    /// Identity of what plays (not how it looks/sounds), used to restart preview decoders.
    pub fn sig(&self) -> u64 {
        hash_of(&(
            self.media,
            self.track,
            self.start.to_bits(),
            self.src_in.to_bits(),
            self.src_out.to_bits(),
            self.speed.to_bits(),
        ))
    }
    pub fn has_color(&self) -> bool {
        self.color_filter().is_some()
    }
    pub fn reset_color(&mut self) {
        self.saturation = 1.0;
        self.vibrance = 0.0;
        self.contrast = 1.0;
        self.brightness = 0.0;
    }
    pub fn color_filter(&self) -> Option<String> {
        let mut f = Vec::new();
        if (self.saturation - 1.0).abs() > 0.005 || (self.contrast - 1.0).abs() > 0.005 || self.brightness.abs() > 0.005 {
            f.push(format!(
                "eq=saturation={:.3}:contrast={:.3}:brightness={:.3}",
                self.saturation, self.contrast, self.brightness
            ));
        }
        if self.vibrance.abs() > 0.005 {
            f.push(format!("vibrance=intensity={:.3}", self.vibrance));
        }
        (!f.is_empty()).then(|| f.join(","))
    }
}

/// The clip after dragging one of its edges to timeline time `t`. A plain drag trims the used
/// source range; with `stretch` (Ctrl held) the source range stays and the speed changes instead.
/// `prev_end` / `next_start` are the neighbouring clips on the same track.
pub fn drag_edge(orig: &Clip, media_dur: f64, prev_end: f64, next_start: f64, t: f64, left: bool, stretch: bool) -> Clip {
    let mut c = orig.clone();
    let len = orig.src_len();
    match (left, stretch) {
        (false, false) => {
            let max_end = next_start.min(orig.start + (media_dur - orig.src_in) / orig.speed).max(orig.start + MIN_CLIP);
            let end = t.clamp(orig.start + MIN_CLIP, max_end);
            c.src_out = (orig.src_in + (end - orig.start) * orig.speed).min(media_dur);
        }
        (true, false) => {
            let max_start = orig.end() - MIN_CLIP;
            let min_start = prev_end.max(orig.start - orig.src_in / orig.speed).min(max_start);
            let s = t.clamp(min_start, max_start);
            c.start = s;
            c.src_in = (orig.src_in + (s - orig.start) * orig.speed).max(0.0);
        }
        (false, true) => {
            let min_end = orig.start + len / MAX_SPEED;
            let max_end = (orig.start + len / MIN_SPEED).min(next_start).max(min_end);
            let end = t.clamp(min_end, max_end);
            c.speed = (len / (end - orig.start)).clamp(MIN_SPEED, MAX_SPEED);
        }
        (true, true) => {
            let end = orig.end();
            let max_start = end - len / MAX_SPEED;
            let min_start = (end - len / MIN_SPEED).max(prev_end).min(max_start);
            let s = t.clamp(min_start, max_start);
            c.speed = (len / (end - s)).clamp(MIN_SPEED, MAX_SPEED);
            c.start = end - len / c.speed;
        }
    }
    c
}

/// `atempo` only accepts 0.5..2 per instance, so chain it. None when speed is 1.
pub fn atempo_chain(speed: f64) -> Option<String> {
    if (speed - 1.0).abs() < 1e-4 {
        return None;
    }
    let mut s = speed;
    let mut parts = Vec::new();
    while s > 2.0 {
        parts.push("atempo=2.0".to_string());
        s /= 2.0;
    }
    while s < 0.5 {
        parts.push("atempo=0.5".to_string());
        s /= 0.5;
    }
    parts.push(format!("atempo={s:.6}"));
    Some(parts.join(","))
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Project {
    pub media: Vec<Media>,
    pub clips: Vec<Clip>,
    pub next_id: u64,
    pub mute: [bool; TRACKS],
}

pub const PROJECT_EXT: &str = "reditor";

impl Project {
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("Kaydedilemedi: {e}"))
    }
    pub fn load(path: &Path) -> Result<Project, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("Açılamadı: {e}"))?;
        let mut p: Project = serde_json::from_str(&text).map_err(|e| format!("Proje dosyası bozuk: {e}"))?;
        if p.clips.iter().any(|c| c.media >= p.media.len()) {
            return Err("Proje dosyası bozuk: olmayan medyaya bağlı klip".into());
        }
        p.next_id = p.next_id.max(p.clips.iter().map(|c| c.id + 1).max().unwrap_or(0));
        Ok(p)
    }
    pub fn clip(&self, id: u64) -> Option<&Clip> {
        self.clips.iter().find(|c| c.id == id)
    }
    pub fn clip_mut(&mut self, id: u64) -> Option<&mut Clip> {
        self.clips.iter_mut().find(|c| c.id == id)
    }
    pub fn remove(&mut self, id: u64) {
        self.clips.retain(|c| c.id != id);
    }
    pub fn duration(&self) -> f64 {
        self.clips.iter().map(|c| c.end()).fold(0.0, f64::max)
    }
    pub fn track_end(&self, track: usize) -> f64 {
        self.clips.iter().filter(|c| c.track == track).map(|c| c.end()).fold(0.0, f64::max)
    }
    pub fn track_clips(&self, track: usize) -> Vec<&Clip> {
        let mut v: Vec<&Clip> = self.clips.iter().filter(|c| c.track == track).collect();
        v.sort_by(|a, b| a.start.total_cmp(&b.start));
        v
    }
    pub fn clip_at(&self, track: usize, t: f64) -> Option<&Clip> {
        self.clips.iter().find(|c| c.track == track && c.contains(t))
    }
    /// First clip on `track` starting at or after `t`.
    pub fn next_after(&self, track: usize, t: f64) -> Option<&Clip> {
        self.track_clips(track).into_iter().find(|c| c.start >= t - EPS)
    }
    pub fn overlaps(&self, track: usize, start: f64, end: f64, ignore: u64) -> bool {
        self.clips
            .iter()
            .any(|c| c.id != ignore && c.track == track && start < c.end() - EPS && end > c.start + EPS)
    }
    /// End of the previous clip and start of the next one around a clip that starts at `at`.
    pub fn neighbors(&self, track: usize, id: u64, at: f64) -> (f64, f64) {
        let mut prev_end: f64 = 0.0;
        let mut next_start = f64::INFINITY;
        for c in self.clips.iter().filter(|c| c.track == track && c.id != id) {
            if c.start < at - EPS {
                prev_end = prev_end.max(c.end());
            } else {
                next_start = next_start.min(c.start);
            }
        }
        (prev_end, next_start)
    }
    /// Nearest start to `desired` where a clip of length `dur` fits on `track` without overlap.
    pub fn free_position(&self, track: usize, desired: f64, dur: f64, ignore: u64) -> Option<f64> {
        let mut cands = vec![desired.max(0.0)];
        for c in self.clips.iter().filter(|c| c.track == track && c.id != ignore) {
            cands.push(c.end());
            cands.push(c.start - dur);
        }
        cands
            .into_iter()
            .filter(|s| *s >= -EPS && !self.overlaps(track, *s, *s + dur, ignore))
            .min_by(|a, b| (a - desired).abs().total_cmp(&(b - desired).abs()))
            .map(|s| s.max(0.0))
    }
    pub fn add_media(&mut self, m: Media) -> usize {
        self.media.push(m);
        self.media.len() - 1
    }
    pub fn append_clip(&mut self, media: usize, track: usize) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let start = self.track_end(track);
        let len = self.media[media].duration;
        self.clips.push(Clip::new(id, media, track, start, len));
        id
    }
    /// Splits a clip at timeline time `t`; returns the id of the new right-hand part.
    pub fn split(&mut self, id: u64, t: f64) -> Option<u64> {
        let new_id = self.next_id;
        let c = self.clip_mut(id)?;
        if t <= c.start + MIN_CLIP || t >= c.end() - MIN_CLIP {
            return None;
        }
        let cut = c.src_at(t);
        let mut right = c.clone();
        c.src_out = cut;
        right.id = new_id;
        right.start = t;
        right.src_in = cut;
        self.next_id += 1;
        self.clips.push(right);
        Some(new_id)
    }
    /// Width, height and fps of the first video on the timeline.
    pub fn source_format(&self) -> (u32, u32, f64) {
        self.track_clips(VIDEO)
            .first()
            .map(|c| &self.media[c.media])
            .filter(|m| m.width > 0 && m.height > 0)
            .map(|m| (m.width, m.height, m.fps))
            .unwrap_or((1920, 1080, 60.0))
    }
    pub fn snap_points(&self, exclude: u64) -> Vec<f64> {
        let mut v = vec![0.0];
        for c in self.clips.iter().filter(|c| c.id != exclude) {
            v.push(c.start);
            v.push(c.end());
        }
        v
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn media(dur: f64, video: bool) -> Media {
        Media {
            path: PathBuf::from(if video { "v.mp4" } else { "a.mp3" }),
            name: "m".into(),
            duration: dur,
            has_video: video,
            has_audio: true,
            width: if video { 1920 } else { 0 },
            height: if video { 1080 } else { 0 },
            fps: 60.0,
        }
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn append_places_clips_back_to_back() {
        let mut p = Project::default();
        let m = p.add_media(media(10.0, true));
        let a = p.append_clip(m, VIDEO);
        let b = p.append_clip(m, VIDEO);
        assert!(approx(p.clip(a).unwrap().start, 0.0));
        assert!(approx(p.clip(b).unwrap().start, 10.0));
        assert!(approx(p.duration(), 20.0));
    }

    #[test]
    fn split_keeps_source_continuity() {
        let mut p = Project::default();
        let m = p.add_media(media(10.0, true));
        let a = p.append_clip(m, VIDEO);
        p.clip_mut(a).unwrap().speed = 2.0; // 10 s of source plays in 5 s
        let b = p.split(a, 2.0).unwrap();
        let (l, r) = (p.clip(a).unwrap().clone(), p.clip(b).unwrap().clone());
        assert!(approx(l.src_out, 4.0));
        assert!(approx(r.src_in, 4.0));
        assert!(approx(r.start, 2.0));
        assert!(approx(l.end(), r.start));
        assert!(approx(r.end(), 5.0));
        assert!(p.split(a, 0.01).is_none(), "too close to the edge");
    }

    #[test]
    fn overlap_and_free_position() {
        let mut p = Project::default();
        let m = p.add_media(media(4.0, true));
        let a = p.append_clip(m, VIDEO); // 0..4
        let b = p.append_clip(m, VIDEO); // 4..8
        assert!(!p.overlaps(VIDEO, 8.0, 9.0, u64::MAX));
        assert!(p.overlaps(VIDEO, 3.0, 5.0, u64::MAX));
        // moving b onto a snaps it to the nearest free spot
        let pos = p.free_position(VIDEO, 1.0, 4.0, b).unwrap();
        assert!(approx(pos, 4.0));
        let (prev, next) = p.neighbors(VIDEO, a, 0.0);
        assert!(approx(prev, 0.0) && approx(next, 4.0));
    }

    #[test]
    fn ctrl_drag_changes_speed() {
        let c = Clip::new(0, 0, 1, 0.0, 10.0); // 10 s clip
        // right edge pulled out to 20 s: plays at half speed, same source
        let slow = drag_edge(&c, 10.0, 0.0, f64::INFINITY, 20.0, false, true);
        assert!(approx(slow.speed, 0.5) && approx(slow.src_len(), 10.0) && approx(slow.end(), 20.0));
        // pulled in to 5 s: double speed
        let fast = drag_edge(&c, 10.0, 0.0, f64::INFINITY, 5.0, false, true);
        assert!(approx(fast.speed, 2.0) && approx(fast.end(), 5.0));
        // never faster than MAX_SPEED, never runs into the next clip
        assert!(approx(drag_edge(&c, 10.0, 0.0, f64::INFINITY, 0.5, false, true).speed, MAX_SPEED));
        assert!(approx(drag_edge(&c, 10.0, 0.0, 12.0, 30.0, false, true).end(), 12.0));
        // left edge keeps the clip's end in place
        let mut late = c.clone();
        late.start = 10.0;
        let l = drag_edge(&late, 10.0, 0.0, f64::INFINITY, 15.0, true, true);
        assert!(approx(l.speed, 2.0) && approx(l.start, 15.0) && approx(l.end(), 20.0));
    }

    #[test]
    fn plain_drag_trims() {
        let mut c = Clip::new(0, 0, 1, 2.0, 6.0); // source 0..6 at 2..8
        c.src_in = 1.0;
        c.src_out = 7.0;
        // right edge can't go past the end of the file (8 s of media)
        let r = drag_edge(&c, 8.0, 0.0, f64::INFINITY, 50.0, false, false);
        assert!(approx(r.src_out, 8.0) && approx(r.end(), 9.0));
        // left edge stops at source start and at the previous clip
        let l = drag_edge(&c, 8.0, 0.0, f64::INFINITY, -5.0, true, false);
        assert!(approx(l.src_in, 0.0) && approx(l.start, 1.0));
        let l2 = drag_edge(&c, 8.0, 1.5, f64::INFINITY, 0.0, true, false);
        assert!(approx(l2.start, 1.5) && approx(l2.src_in, 0.5));
        // trimming in keeps the content under the playhead where it was
        let l3 = drag_edge(&c, 8.0, 0.0, f64::INFINITY, 4.0, true, false);
        assert!(approx(l3.src_in, 3.0) && approx(l3.end(), c.end()));
    }

    #[test]
    fn atempo_chain_stays_in_range() {
        assert_eq!(atempo_chain(1.0), None);
        assert_eq!(atempo_chain(4.0).unwrap(), "atempo=2.0,atempo=2.000000");
        assert_eq!(atempo_chain(0.25).unwrap(), "atempo=0.5,atempo=0.500000");
        assert_eq!(atempo_chain(1.5).unwrap(), "atempo=1.500000");
    }

    #[test]
    fn color_filter_only_when_changed() {
        let mut c = Clip::new(0, 0, VIDEO, 0.0, 1.0);
        assert!(c.color_filter().is_none());
        c.saturation = 1.5;
        c.vibrance = 0.4;
        let f = c.color_filter().unwrap();
        assert!(f.contains("eq=saturation=1.500"), "{f}");
        assert!(f.contains("vibrance=intensity=0.400"), "{f}");
    }

    #[test]
    fn track_rules() {
        let v = media(1.0, true);
        let a = media(1.0, false);
        assert!(accepts(VIDEO, &v) && !accepts(VIDEO, &a));
        assert!(accepts(1, &a) && accepts(2, &v));
    }

    #[test]
    fn project_round_trips_through_file() {
        let mut p = Project::default();
        let m = p.add_media(media(10.0, true));
        let id = p.append_clip(m, VIDEO);
        p.clip_mut(id).unwrap().blur = 0.5;
        p.mute[2] = true;
        let path = std::env::temp_dir().join("reditor_roundtrip.reditor");
        p.save(&path).unwrap();
        let q = Project::load(&path).unwrap();
        assert_eq!(q.clips, p.clips);
        assert_eq!(q.mute, p.mute);
        assert_eq!(q.next_id, 1);
        assert!(Project::load(Path::new("yok.reditor")).is_err());
    }

    #[test]
    fn time_format() {
        assert_eq!(fmt_time(0.0), "0:00.00");
        assert_eq!(fmt_time(75.5), "1:15.50");
    }
}
