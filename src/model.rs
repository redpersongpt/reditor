//! Project data: imported media, clips on tracks, and the editing operations on them.

use crate::flow::Corners;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Track 0 is the video; every track after it is audio.
pub const VIDEO: usize = 0;
pub const MAX_AUDIO_TRACKS: usize = 6;
pub const MIN_CLIP: f64 = 1.0 / 60.0;
pub const MAX_BLUR: f32 = 2.0;
pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 4.0;
const EPS: f64 = 1e-6;

pub fn track_name(track: usize) -> String {
    if track == VIDEO {
        "Video".into()
    } else {
        format!("Audio {track}")
    }
}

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
    /// Close and quiet: loud bangs are held down while small sounds stay audible.
    #[serde(default)]
    pub soft: bool,
    pub saturation: f32,
    pub vibrance: f32,
    pub contrast: f32,
    pub brightness: f32,
    /// Lifts blacks for a matte look.
    #[serde(default)]
    pub fade: f32,
    #[serde(default)]
    pub sharpen: f32,
    /// Motion blur exposure in frame intervals, 0 = off.
    pub blur: f32,
    /// Area kept out of the motion blur. An overlay that moves by itself, like a rotating mini
    /// map, can't be told from the picture behind it, so the user marks it.
    #[serde(default, alias = "map", deserialize_with = "read_area")]
    pub keep: Option<Corners>,
}

/// Where a new sharp area starts out: the top left corner, a common place for a mini map.
pub const DEFAULT_AREA: Corners = [[0.02, 0.03], [0.18, 0.03], [0.18, 0.31], [0.02, 0.31]];

/// Also reads projects from before the area could be drawn, which name one of two fixed places.
fn read_area<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Corners>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Area(Corners),
        Named(String),
    }
    let px = |c: Corners| Some(c.map(|[x, y]| [x / 1920.0, y / 1080.0]));
    Ok(match Option::<Saved>::deserialize(d)? {
        Some(Saved::Area(c)) => Some(c),
        Some(Saved::Named(n)) if n == "Multiplayer" => px([[29.0, 25.0], [263.0, 36.0], [263.0, 248.0], [29.0, 241.0]]),
        Some(Saved::Named(n)) if n == "Warzone" => px([[44.0, 56.0], [344.0, 69.0], [344.0, 343.0], [44.0, 337.0]]),
        _ => None,
    })
}

/// A ready-made look: colours, sharpness and motion blur together.
pub struct Preset {
    pub name: &'static str,
    pub hint: &'static str,
    saturation: f32,
    vibrance: f32,
    contrast: f32,
    brightness: f32,
    fade: f32,
    sharpen: f32,
    blur: f32,
}

/// Evens out loud and quiet, and takes the boom off bangs; what clicks and rustles stays crisp.
const SOFT_SOUND: &str = "acompressor=threshold=-30dB:ratio=3:attack=2:release=140:knee=6:makeup=1.5,bass=g=-6:f=120,alimiter=limit=0.5:attack=1:release=60:level=disabled";

/// Longest fade at the start or end of a project, seconds.
pub const MAX_FADE: f64 = 5.0;

/// Just enough to make a recording look crisp without halos.
pub const LIGHT_SHARPEN: f32 = 0.25;

pub const MOVEMENT: Preset = Preset {
    name: "YY Movement",
    hint: "Dark, contrasty color, crisp detail and long motion blur in one click",
    saturation: 0.8,
    vibrance: 0.1,
    contrast: 1.25,
    brightness: -0.16,
    fade: 0.5,
    sharpen: LIGHT_SHARPEN,
    blur: 1.0,
};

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
            soft: false,
            saturation: 1.0,
            vibrance: 0.0,
            contrast: 1.0,
            brightness: 0.0,
            fade: 0.0,
            sharpen: 0.0,
            blur: 0.0,
            keep: None,
        }
    }
    pub fn apply(&mut self, p: &Preset) {
        self.saturation = p.saturation;
        self.vibrance = p.vibrance;
        self.contrast = p.contrast;
        self.brightness = p.brightness;
        self.fade = p.fade;
        self.sharpen = p.sharpen;
        self.blur = p.blur;
    }
    pub fn copy_color(&mut self, c: &Clip) {
        self.saturation = c.saturation;
        self.vibrance = c.vibrance;
        self.contrast = c.contrast;
        self.brightness = c.brightness;
        self.fade = c.fade;
        self.sharpen = c.sharpen;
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
            self.soft,
        ))
    }
    /// ffmpeg filters for the clip's sound before its volume: speed, then softening.
    pub fn sound_filter(&self) -> Option<String> {
        let soft = self.soft.then(|| SOFT_SOUND.to_string());
        let parts: Vec<String> = atempo_chain(self.speed).into_iter().chain(soft).collect();
        (!parts.is_empty()).then(|| parts.join(","))
    }
    pub fn has_color(&self) -> bool {
        self.sharpen > 0.005 || crate::frame::Grade::of(self).is_some()
    }
    pub fn reset_color(&mut self) {
        let plain = Clip::new(self.id, self.media, self.track, 0.0, 1.0);
        self.copy_color(&plain);
    }
    /// Identity of how the picture looks, used to refresh the preview.
    pub fn look_sig(&self) -> u64 {
        let v = [self.saturation, self.vibrance, self.contrast, self.brightness, self.fade, self.sharpen, self.blur];
        hash_of(&(v.map(f32::to_bits), self.keep.map(|c| c.map(|p| p.map(f32::to_bits)))))
    }
    /// Fine sharpening plus wide local contrast, sized for a picture `h` pixels high.
    pub fn sharpen_filter(&self, h: u32) -> Option<String> {
        (self.sharpen > 0.005).then(|| {
            let odd = |v: f64| ((v / 2.0).round() as u32 * 2 + 1).clamp(3, 13);
            let k = h as f64 / 1440.0;
            let (a, b) = (odd(4.0 * k), odd(12.0 * k));
            format!("unsharp={a}:{a}:{:.3},unsharp={b}:{b}:{:.3}", 0.7 * self.sharpen, 0.35 * self.sharpen)
        })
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub media: Vec<Media>,
    pub clips: Vec<Clip>,
    pub next_id: u64,
    /// One entry per track, so this is also the number of tracks.
    pub mute: Vec<bool>,
    /// Seconds over which picture and sound come up at the start and go away at the end.
    #[serde(default)]
    pub fade_in: f64,
    #[serde(default)]
    pub fade_out: f64,
}

impl Default for Project {
    fn default() -> Self {
        Project { media: Vec::new(), clips: Vec::new(), next_id: 0, mute: vec![false; 3], fade_in: 0.0, fade_out: 0.0 }
    }
}

/// The frame rate a recording was meant to have. Recorders report averages like 59.9965, which
/// would otherwise end up in the output and make players stutter.
pub fn standard_fps(fps: f64) -> f64 {
    const KNOWN: [f64; 12] = [24000.0 / 1001.0, 24.0, 25.0, 30000.0 / 1001.0, 30.0, 48.0, 50.0, 60000.0 / 1001.0, 60.0, 120.0, 144.0, 240.0];
    KNOWN
        .into_iter()
        .min_by(|a, b| (a - fps).abs().total_cmp(&(b - fps).abs()))
        .filter(|k| (k - fps).abs() < k * 0.004)
        .unwrap_or((fps * 1000.0).round() / 1000.0)
}

pub const PROJECT_EXT: &str = "reditor";

impl Project {
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("Could not save: {e}"))
    }
    pub fn load(path: &Path) -> Result<Project, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("Could not open the project: {e}"))?;
        let mut p: Project = serde_json::from_str(&text).map_err(|e| format!("The project file is damaged: {e}"))?;
        if p.clips.iter().any(|c| c.media >= p.media.len()) {
            return Err("The project file is damaged: a clip refers to missing media".into());
        }
        if p.clips.iter().any(|c| c.track > MAX_AUDIO_TRACKS || !(c.speed > 0.0) || !(c.src_out > c.src_in) || !c.start.is_finite()) {
            return Err("The project file is damaged: invalid clip".into());
        }
        p.next_id = p.next_id.max(p.clips.iter().map(|c| c.id + 1).max().unwrap_or(0));
        let tracks = p.clips.iter().map(|c| c.track + 1).max().unwrap_or(0).max(p.mute.len()).clamp(2, MAX_AUDIO_TRACKS + 1);
        p.mute.resize(tracks, false);
        Ok(p)
    }
    pub fn tracks(&self) -> usize {
        self.mute.len()
    }
    /// Adds an empty audio layer at the bottom; None when there are enough already.
    pub fn add_audio_track(&mut self) -> Option<usize> {
        (self.tracks() <= MAX_AUDIO_TRACKS).then(|| {
            self.mute.push(false);
            self.tracks() - 1
        })
    }
    /// Removes an audio layer with its clips; layers below move up. The last one stays.
    pub fn remove_audio_track(&mut self, track: usize) -> bool {
        if track == VIDEO || track >= self.tracks() || self.tracks() <= 2 {
            return false;
        }
        self.mute.remove(track);
        self.clips.retain(|c| c.track != track);
        for c in self.clips.iter_mut().filter(|c| c.track > track) {
            c.track -= 1;
        }
        true
    }
    /// Timeline frames per second: the first video's rate, as the render uses it.
    pub fn fps(&self) -> f64 {
        standard_fps(self.source_format().2).clamp(10.0, 60.0)
    }
    /// The nearest whole frame. Everything on the timeline sits on this grid, so what is cut in
    /// the preview is exactly what is rendered.
    pub fn on_frame(&self, t: f64) -> f64 {
        let fps = self.fps();
        (t * fps).round() / fps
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
    /// 0 = black and silent, 1 = untouched: where the fades stand at time `t`.
    pub fn level(&self, t: f64) -> f32 {
        let up = if self.fade_in > 0.0 { t / self.fade_in } else { 1.0 };
        let down = if self.fade_out > 0.0 { (self.duration() - t) / self.fade_out } else { 1.0 };
        up.min(down).clamp(0.0, 1.0) as f32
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
    /// Puts sound at `t` on the first audio layer with room, adding a layer when all are taken.
    pub fn place_audio(&mut self, media: usize, t: f64) -> u64 {
        let len = self.media[media].duration;
        let free = (1..self.tracks()).find(|tr| !self.overlaps(*tr, t, t + len, u64::MAX));
        match free.or_else(|| self.add_audio_track()) {
            Some(track) => {
                let id = self.append_clip(media, track);
                self.clip_mut(id).unwrap().start = t;
                id
            }
            None => self.append_clip(media, self.tracks() - 1),
        }
    }
    /// Removes a clip and pulls the later ones on its track back over the hole.
    pub fn ripple_remove(&mut self, id: u64) {
        let Some(c) = self.clip(id).cloned() else { return };
        self.remove(id);
        for o in self.clips.iter_mut().filter(|o| o.track == c.track && o.start >= c.start) {
            o.start = (o.start - c.dur()).max(0.0);
        }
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
    /// Nothing happens on (or within half a frame of) the clip's edges.
    pub fn split(&mut self, id: u64, t: f64) -> Option<u64> {
        let new_id = self.next_id;
        let c = self.clip_mut(id)?;
        if t < c.start + MIN_CLIP * 0.5 || t > c.end() - MIN_CLIP * 0.5 {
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
        assert!(p.split(a, 0.005).is_none(), "too close to the edge");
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
    fn preset_sets_the_whole_look_and_resets() {
        let mut c = Clip::new(0, 0, VIDEO, 0.0, 1.0);
        assert!(!c.has_color() && c.sharpen_filter(1080).is_none());
        let plain = c.clone();
        c.apply(&MOVEMENT);
        assert!(c.has_color() && c.blur >= 1.0);
        assert_ne!(c.look_sig(), plain.look_sig());
        assert_eq!(c.sig(), plain.sig(), "a look change must not restart the sound");
        c.reset_color();
        c.blur = 0.0;
        assert_eq!(c, plain);
    }

    #[test]
    fn audio_layers_come_and_go() {
        let mut p = Project::default();
        let v = p.add_media(media(20.0, true));
        let s = p.add_media(media(10.0, false));
        p.append_clip(v, VIDEO);
        // three sounds at the same moment end up on three layers; the third layer is new
        let ids: Vec<u64> = (0..3).map(|_| p.place_audio(s, 2.0)).collect();
        assert_eq!(ids.iter().map(|i| p.clip(*i).unwrap().track).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(ids.iter().all(|i| approx(p.clip(*i).unwrap().start, 2.0)));
        assert_eq!(p.tracks(), 4);
        assert!(p.remove_audio_track(2));
        assert_eq!(p.tracks(), 3);
        assert!(p.clip(ids[1]).is_none());
        assert_eq!(p.clip(ids[2]).unwrap().track, 2);
        assert!(!p.remove_audio_track(VIDEO));
        while p.add_audio_track().is_some() {}
        assert_eq!(p.tracks(), MAX_AUDIO_TRACKS + 1);
    }

    #[test]
    fn ripple_remove_closes_the_gap() {
        let mut p = Project::default();
        let m = p.add_media(media(4.0, true));
        let ids: Vec<u64> = (0..3).map(|_| p.append_clip(m, VIDEO)).collect();
        p.ripple_remove(ids[1]);
        assert!(approx(p.clip(ids[0]).unwrap().start, 0.0));
        assert!(approx(p.clip(ids[2]).unwrap().start, 4.0));
    }

    #[test]
    fn recorder_frame_rates_are_cleaned_up() {
        assert_eq!(standard_fps(5415600.0 / 90259.0), 60.0); // ShadowPlay's average
        assert_eq!(standard_fps(59.94), 60000.0 / 1001.0);
        assert_eq!(standard_fps(37.5), 37.5);
        let mut p = Project::default();
        let m = p.add_media(media(4.0, true));
        p.append_clip(m, VIDEO);
        assert!(approx(p.on_frame(1.2345), 74.0 / 60.0));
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
        assert!(Project::load(Path::new("missing.reditor")).is_err());
        // projects saved by the first version have no fade/sharpen
        let text: String = std::fs::read_to_string(&path).unwrap().lines().filter(|l| !l.contains("\"fade\"") && !l.contains("\"sharpen\"")).collect();
        std::fs::write(&path, text).unwrap();
        assert_eq!(Project::load(&path).unwrap().clips, p.clips);
    }

    #[test]
    fn sharp_area_is_saved_and_old_names_still_open() {
        let mut c = Clip::new(0, 0, 0, 0.0, 1.0);
        c.keep = Some(DEFAULT_AREA);
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(serde_json::from_str::<Clip>(&json).unwrap(), c);
        let area = serde_json::to_string(&DEFAULT_AREA).unwrap();
        let old = |name: &str| serde_json::from_str::<Clip>(&json.replace(&format!("\"keep\":{area}"), &format!("\"map\":\"{name}\""))).unwrap().keep;
        assert!(json.contains(&area));
        assert_eq!(old("None"), None);
        assert_eq!(old("Warzone").unwrap()[2], [344.0 / 1920.0, 343.0 / 1080.0]);
        assert!(old("Multiplayer").is_some());
    }

    #[test]
    fn time_format() {
        assert_eq!(fmt_time(0.0), "0:00.00");
        assert_eq!(fmt_time(75.5), "1:15.50");
    }

    #[test]
    fn fades_and_soft_sound() {
        let mut p = Project::default();
        p.media.push(media(10.0, true));
        p.clips.push(Clip::new(0, 0, 0, 0.0, 10.0));
        assert_eq!((p.level(0.0), p.level(10.0)), (1.0, 1.0));
        (p.fade_in, p.fade_out) = (1.0, 2.0);
        assert_eq!([0.0, 0.5, 1.0, 5.0, 9.0, 10.0].map(|t| p.level(t)), [0.0, 0.5, 1.0, 1.0, 0.5, 0.0]);
        let mut c = p.clips[0].clone();
        assert!(c.sound_filter().is_none());
        c.soft = true;
        assert!(c.sound_filter().unwrap().contains("acompressor"));
        assert_ne!(c.sig(), p.clips[0].sig(), "the preview has to decode it anew");
    }
}