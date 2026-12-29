//! Main window: media bin, preview, inspector, render dialog. The timeline lives in timeline.rs.

use crate::audio::AudioEngine;
use crate::ff;
use crate::model::*;
use crate::frame::Grade;
use crate::preview::{FrameReq, Look, StillWorker, StreamSpec, VideoStream};
use crate::proxy;
use crate::render::{self, Mode, Res};
use crate::theme;
use crate::timeline::Drag;
use eframe::egui::{self, Color32, ColorImage, RichText, TextureHandle, TextureOptions};
use std::collections::HashMap;
use std::sync::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const VIDEO_EXT: &[&str] = &["mp4", "mov", "mkv", "webm", "avi", "m4v", "flv", "wmv", "ts"];
const AUDIO_EXT: &[&str] = &["mp3", "wav", "m4a", "aac", "ogg", "opus", "flac", "wma"];

/// Results for a media item of the given project load.
pub enum Asset {
    Thumbs(usize, u64, Vec<(f64, ColorImage)>),
    Peaks(usize, u64, Vec<f32>),
    /// Preview stand-in is ready (or not needed).
    Proxy(usize, u64, Option<PathBuf>),
}

/// What undo brings back: the clips and the layers they sit on.
pub type Snap = (Vec<Clip>, Vec<bool>);

pub struct App {
    pub project: Project,
    pub undo: Vec<Snap>,
    pub redo: Vec<Snap>,
    pub selected: Option<u64>,
    pub playhead: f64,
    pub playing: bool,
    play_start: (f64, Instant),
    audio: AudioEngine,
    still: StillWorker,
    still_key: u64,
    streams: Vec<VideoStream>,
    preview_tex: Option<TextureHandle>,
    preview_dims: [u32; 2],
    showing_black: bool,
    pub thumbs: HashMap<usize, Vec<(f64, TextureHandle)>>,
    pub peaks: HashMap<usize, Vec<f32>>,
    /// Finished preview stand-ins; an entry of None means the original is used.
    proxies: HashMap<usize, Option<PathBuf>>,
    proxy_tx: Sender<(usize, u64, Media)>,
    /// Goes up when another project is opened, so late results for the old one are ignored.
    load: u64,
    asset_tx: Sender<Asset>,
    asset_rx: Receiver<Asset>,
    pub pps: f32,
    pub scroll: f64,
    pub drag: Drag,
    pub snap: bool,
    pub lane_width: f32,
    /// Where the timeline was last drawn.
    pub lanes_rect: egui::Rect,
    /// Layer whose right-click menu is open.
    pub menu_track: Option<usize>,
    render_open: bool,
    settings: render::Settings,
    job: Option<render::Job>,
    ffmpeg_ok: bool,
    pub status: String,
    edit_in_progress: bool,
    project_path: Option<PathBuf>,
    /// Corner of the sharp area being dragged; 4 = the whole area.
    area_drag: Option<usize>,
    ctx: egui::Context,
}

fn default_out_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default());
    for d in [home.join("Videos"), home.join("Desktop"), home.clone()] {
        if d.is_dir() {
            return d;
        }
    }
    PathBuf::from(".")
}

fn default_out_name() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    default_out_dir().join(format!("clip_{secs}.mp4")).to_string_lossy().into_owned()
}

impl App {
    pub fn new(ctx: egui::Context, args: Vec<String>) -> Self {
        theme::apply(&ctx);
        ctx.style_mut(|s| {
            s.spacing.item_spacing = egui::vec2(8.0, 6.0);
            s.spacing.button_padding = egui::vec2(8.0, 4.0);
        });
        let (asset_tx, asset_rx) = channel();
        let (tx, cx) = (asset_tx.clone(), ctx.clone());
        let proxy_tx = proxy::start_worker(move |id, load, path| {
            let _ = tx.send(Asset::Proxy(id, load, path));
            cx.request_repaint();
        });
        let mut app = App {
            project: Project::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            selected: None,
            playhead: 0.0,
            playing: false,
            play_start: (0.0, Instant::now()),
            audio: AudioEngine::new(),
            still: StillWorker::new(ctx.clone()),
            still_key: 0,
            streams: Vec::new(),
            preview_tex: None,
            preview_dims: [768, 432],
            showing_black: false,
            thumbs: HashMap::new(),
            peaks: HashMap::new(),
            proxies: HashMap::new(),
            proxy_tx,
            load: 0,
            asset_tx,
            asset_rx,
            pps: 60.0,
            scroll: 0.0,
            drag: Drag::None,
            snap: true,
            lane_width: 1000.0,
            lanes_rect: egui::Rect::NOTHING,
            menu_track: None,
            render_open: false,
            settings: render::Settings {
                mode: Mode::HighQuality,
                target_mb: 8.0,
                res: Res::Auto,
                fps: 0.0,
                gpu: false,
                out: default_out_name(),
            },
            job: None,
            ffmpeg_ok: ff::available(),
            status: String::new(),
            edit_in_progress: false,
            project_path: None,
            area_drag: None,
            ctx,
        };
        // Finding out whether the graphics card can encode takes a moment; have the answer ready.
        std::thread::spawn(render::has_nvenc);
        for a in args {
            if a.ends_with(&format!(".{PROJECT_EXT}")) {
                app.open_project(Path::new(&a));
            } else {
                app.import_and_place(Path::new(&a), false);
            }
        }
        app
    }

    // ---------- editing ----------

    pub fn snap_state(&self) -> Snap {
        (self.project.clips.clone(), self.project.mute.clone())
    }

    pub fn push_undo(&mut self, before: Snap) {
        self.undo.push(before);
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub fn snapshot(&mut self) {
        let s = self.snap_state();
        self.push_undo(s);
    }

    fn restore(&mut self, s: Snap) -> Snap {
        let now = self.snap_state();
        self.project.clips = s.0;
        // Muting isn't an edit; only bring the layers back when their number changed.
        if s.1.len() != self.project.mute.len() {
            self.project.mute = s.1;
        }
        if self.selected.is_some_and(|id| self.project.clip(id).is_none()) {
            self.selected = None;
        }
        self.playhead = self.playhead.min(self.project.duration());
        now
    }

    pub fn do_undo(&mut self) {
        if let Some(prev) = self.undo.pop() {
            let now = self.restore(prev);
            self.redo.push(now);
        }
    }

    pub fn do_redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            let now = self.restore(next);
            self.undo.push(now);
        }
    }

    /// Cuts at the playhead: the selected clip; if the playhead isn't on it, whatever is under the
    /// playhead on the same layer; with nothing selected, every layer.
    pub fn split(&mut self) {
        let t = self.project.on_frame(self.playhead);
        let under = |p: &Project, track: Option<usize>| -> Vec<u64> {
            p.clips.iter().filter(|c| c.contains(t) && track.map_or(true, |tr| c.track == tr)).map(|c| c.id).collect()
        };
        let targets = match self.selected.and_then(|id| self.project.clip(id)) {
            Some(c) if c.contains(t) => vec![c.id],
            Some(c) => under(&self.project, Some(c.track)),
            None => under(&self.project, None),
        };
        let before = self.snap_state();
        let mut any = false;
        for id in targets {
            any |= self.project.split(id, t).is_some();
        }
        if any {
            self.push_undo(before);
            self.status = format!("Split at {}", fmt_time(t));
        } else {
            self.status = "Nothing to split here. Move the playhead over a clip first.".into();
        }
    }

    pub fn delete_selected(&mut self, close_gap: bool) {
        if let Some(id) = self.selected.take() {
            self.snapshot();
            if close_gap {
                self.project.ripple_remove(id);
            } else {
                self.project.remove(id);
            }
        }
    }

    pub fn add_track(&mut self) {
        let before = self.snap_state();
        match self.project.add_audio_track() {
            Some(t) => {
                self.push_undo(before);
                self.status = format!("Added {}", track_name(t));
            }
            None => self.status = format!("You can have up to {MAX_AUDIO_TRACKS} audio tracks."),
        }
    }

    pub fn remove_track(&mut self, track: usize) {
        let before = self.snap_state();
        if self.project.remove_audio_track(track) {
            self.push_undo(before);
            self.selected = None;
        }
    }

    fn import(&mut self, path: &Path) -> Result<usize, String> {
        let pr = ff::probe(path).map_err(|e| e.to_string())?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let id = self.project.add_media(Media {
            path: path.to_path_buf(),
            name,
            duration: pr.duration,
            has_video: pr.has_video,
            has_audio: pr.has_audio,
            width: pr.width,
            height: pr.height,
            fps: pr.fps,
        });
        self.spawn_assets(id);
        Ok(id)
    }

    /// Thumbnails and waveform for a media item, made in the background.
    fn spawn_assets(&self, id: usize) {
        let (tx, ctx, p) = (self.asset_tx.clone(), self.ctx.clone(), self.project.media[id].clone());
        if p.has_video {
            let _ = self.proxy_tx.send((id, self.load, p.clone()));
        }
        let (path, load) = (p.path.clone(), self.load);
        std::thread::spawn(move || {
            // A project can hold dozens of recordings; reading them all at once would choke the machine.
            static SLOTS: [Mutex<()>; 2] = [Mutex::new(()), Mutex::new(())];
            let _slot = SLOTS[id % SLOTS.len()].lock();
            if p.has_audio {
                if let Ok(pk) = ff::peaks(&path) {
                    let _ = tx.send(Asset::Peaks(id, load, pk));
                    ctx.request_repaint();
                }
            }
            if p.has_video {
                let path = proxy::ready(&p, &proxy::dir()).unwrap_or(path);
                let th = 54u32;
                let tw = ((th as f64 * p.width as f64 / p.height.max(1) as f64 / 2.0).round() as u32 * 2).clamp(24, 160);
                let n = ((p.duration / 1.5).ceil() as usize).clamp(4, 40);
                let mut out = Vec::new();
                for k in 0..n {
                    let t = p.duration * (k as f64 + 0.5) / n as f64;
                    if let Ok(img) = ff::grab_frame(&path, t, tw, th) {
                        out.push((t, img));
                    }
                }
                let _ = tx.send(Asset::Thumbs(id, load, out));
                ctx.request_repaint();
            }
        });
    }

    fn save_project(&mut self, ask: bool) {
        let path = match (&self.project_path, ask) {
            (Some(p), false) => Some(p.clone()),
            _ => rfd::FileDialog::new()
                .add_filter("Reditor project", &[PROJECT_EXT])
                .set_directory(default_out_dir())
                .set_file_name(format!("project.{PROJECT_EXT}"))
                .save_file(),
        };
        let Some(path) = path else { return };
        let path = render::with_ext(&path, PROJECT_EXT);
        match self.project.save(&path) {
            Ok(()) => {
                self.status = format!("Saved: {}", path.display());
                self.project_path = Some(path);
            }
            Err(e) => self.status = e,
        }
    }

    pub fn open_project(&mut self, path: &Path) {
        match Project::load(path) {
            Ok(p) => {
                self.stop_play();
                self.project = p;
                self.undo.clear();
                self.redo.clear();
                self.selected = None;
                self.playhead = 0.0;
                self.thumbs.clear();
                self.peaks.clear();
                self.proxies.clear();
                self.load += 1;
                for id in 0..self.project.media.len() {
                    self.spawn_assets(id);
                }
                self.project_path = Some(path.to_path_buf());
                self.status = format!("Opened: {}", path.display());
            }
            Err(e) => self.status = e,
        }
    }

    fn pick_open_project(&mut self) {
        if let Some(p) = rfd::FileDialog::new().add_filter("Reditor project", &[PROJECT_EXT]).pick_file() {
            self.open_project(&p);
        }
    }

    /// Imports a file and puts it on the timeline: video after the last clip, sound at the playhead.
    pub fn import_and_place(&mut self, path: &Path, prefer_audio: bool) {
        match self.import(path) {
            Ok(m) => {
                let audio = prefer_audio || !self.project.media[m].has_video;
                self.place(m, audio);
                self.status = format!("Added: {}", self.project.media[m].name);
            }
            Err(e) => self.status = format!("Could not open {} ({e})", path.display()),
        }
    }

    pub fn place(&mut self, m: usize, audio: bool) {
        if audio && !self.project.media[m].has_audio {
            self.status = "This file has no sound.".into();
            return;
        }
        self.snapshot();
        let id = if audio {
            let t = self.project.on_frame(self.playhead);
            // At the very end there is nothing left to play along with.
            let t = if t >= self.project.duration() - 0.05 { 0.0 } else { t };
            self.project.place_audio(m, t)
        } else {
            self.project.append_clip(m, VIDEO)
        };
        self.selected = Some(id);
    }
    fn pick_import(&mut self, song: bool) {
        let mut dlg = rfd::FileDialog::new();
        dlg = if song {
            dlg.add_filter("Audio", AUDIO_EXT).add_filter("All files", &["*"])
        } else {
            let all: Vec<&str> = VIDEO_EXT.iter().chain(AUDIO_EXT).copied().collect();
            dlg.add_filter("Video and audio", &all).add_filter("All files", &["*"])
        };
        if let Some(files) = dlg.pick_files() {
            for f in files {
                self.import_and_place(&f, song);
            }
        }
    }

    // ---------- playback ----------

    pub fn toggle_play(&mut self) {
        if self.playing {
            self.stop_play();
        } else {
            self.start_play();
        }
    }

    fn start_play(&mut self) {
        if self.project.clips.is_empty() {
            return;
        }
        if self.playhead >= self.project.duration() - 0.02 {
            self.playhead = 0.0;
        }
        self.playing = true;
        self.play_start = (self.playhead, Instant::now());
        self.streams.clear();
        self.audio.play(self.playhead);
        self.audio.sync(&self.project, self.playhead);
    }

    pub fn stop_play(&mut self) {
        self.playing = false;
        self.audio.stop();
        self.streams.clear();
        self.still_key = 0;
    }

    pub fn seek(&mut self, t: f64) {
        self.playhead = self.project.on_frame(t).clamp(0.0, self.project.duration());
        if self.playing {
            self.start_play();
        }
    }

    fn tick_playback(&mut self) {
        if !self.playing {
            return;
        }
        let t = self.audio.clock().unwrap_or_else(|| self.play_start.0 + self.play_start.1.elapsed().as_secs_f64());
        let dur = self.project.duration();
        if t >= dur {
            self.stop_play();
            self.playhead = dur;
        } else {
            self.playhead = t;
            self.audio.sync(&self.project, t);
        }
        self.ctx.request_repaint();
    }

    fn set_preview(&mut self, img: ColorImage) {
        match &mut self.preview_tex {
            Some(t) => t.set(img, TextureOptions::LINEAR),
            None => self.preview_tex = Some(self.ctx.load_texture("preview", img, TextureOptions::LINEAR)),
        }
    }

    fn proxy(&self, media: usize) -> Option<&Path> {
        self.proxies.get(&media)?.as_deref()
    }

    fn look(&self, c: &Clip) -> Look {
        let [w, h] = self.preview_dims;
        let m = &self.project.media[c.media];
        Look {
            path: self.proxy(c.media).unwrap_or(&m.path).to_path_buf(),
            src_fps: standard_fps(m.fps),
            speed: c.speed,
            w,
            h,
            sharpen: c.sharpen_filter(h),
            grade: Grade::of(c),
            blur: c.blur,
            keep: c.keep,
            out_fps: if self.settings.fps > 0.0 { self.settings.fps } else { self.project.fps() },
            gpu: self.proxy(c.media).is_none() && m.width >= 1280,
        }
    }

    fn stream_spec(&self, c: &Clip, from: f64, sig: u64) -> StreamSpec {
        StreamSpec {
            clip_id: c.id,
            sig,
            look: self.look(c),
            src_start: c.src_at(from),
            src_len: c.src_out - c.src_at(from),
            tl_start: from,
            // Straight from a heavy recording 60 fps would stutter; its stand-in handles it easily.
            fps: if self.proxies.contains_key(&c.media) { 60.0 } else { 30.0 },
        }
    }
    fn update_preview(&mut self) {
        // Preview canvas follows the project's aspect ratio.
        let (sw, sh, _) = self.project.source_format();
        let aspect = sw as f64 / sh.max(1) as f64;
        let dims = if aspect >= 16.0 / 9.0 {
            [768, ((768.0 / aspect / 2.0).round() as u32 * 2).max(2)]
        } else {
            [((432.0 * aspect / 2.0).round() as u32 * 2).max(2), 432]
        };
        if dims != self.preview_dims {
            self.preview_dims = dims;
            self.preview_tex = None;
            self.streams.clear();
            self.still_key = 0;
            self.showing_black = false;
        }
        let [pw, ph] = self.preview_dims;
        // Parked at the very end, show the last frame rather than black.
        let end = self.project.track_end(VIDEO);
        let t = if !self.playing && end > 0.0 && (self.playhead - end).abs() < 1e-3 { end - 0.5 / self.project.fps() } else { self.playhead };
        let current = if self.project.mute[VIDEO] { None } else { self.project.clip_at(VIDEO, t).cloned() };
        let ready: HashMap<usize, bool> = self.proxies.keys().map(|k| (*k, true)).collect();
        let sig_of = |c: &Clip| hash_of(&(c.sig(), c.look_sig(), pw, ph, ready.contains_key(&c.media)));

        if self.playing {
            let mut keep: Vec<(u64, u64)> = Vec::new();
            if let Some(c) = &current {
                let sig = sig_of(c);
                if !self.streams.iter().any(|s| s.clip_id == c.id && s.sig == sig) {
                    self.streams.retain(|s| s.clip_id != c.id);
                    let spec = self.stream_spec(c, t, sig);
                    self.streams.push(VideoStream::start(self.ctx.clone(), spec));
                }
                keep.push((c.id, sig));
            }
            // Start the next clip's decoder a little early so cuts don't stall.
            let after = current.as_ref().map(|c| c.end()).unwrap_or(t);
            if let Some(n) = self.project.next_after(VIDEO, after).filter(|n| n.start - t < 0.8).cloned() {
                if Some(n.id) != current.as_ref().map(|c| c.id) && !self.project.mute[VIDEO] {
                    let sig = sig_of(&n);
                    if !self.streams.iter().any(|s| s.clip_id == n.id && s.sig == sig) {
                        self.streams.retain(|s| s.clip_id != n.id);
                        let spec = self.stream_spec(&n, n.start, sig);
                        self.streams.push(VideoStream::start(self.ctx.clone(), spec));
                    }
                    keep.push((n.id, sig));
                }
            }
            self.streams.retain(|s| keep.contains(&(s.clip_id, s.sig)));
            match &current {
                Some(c) => {
                    let frame = self.streams.iter_mut().find(|s| s.clip_id == c.id).and_then(|s| s.frame_for(t));
                    if let Some(img) = frame {
                        self.set_preview(img);
                        self.showing_black = false;
                    }
                }
                None => self.show_black(),
            }
        } else {
            self.streams.clear();
            match &current {
                Some(c) => {
                    let m = &self.project.media[c.media];
                    let src = c.src_at(t).min(m.duration - 1.0 / m.fps.max(1.0)).max(0.0);
                    let key = hash_of(&(sig_of(c), (src * 10000.0) as i64));
                    if key != self.still_key {
                        self.still_key = key;
                        self.still.request(FrameReq { key, look: self.look(c), t: src });
                    }
                }
                None => self.show_black(),
            }
        }
        while let Ok((key, img)) = self.still.rx.try_recv() {
            if key == self.still_key && !self.playing {
                self.set_preview(img);
                self.showing_black = false;
            }
        }
    }

    fn show_black(&mut self) {
        if !self.showing_black || self.preview_tex.is_none() {
            let [w, h] = self.preview_dims;
            self.set_preview(ColorImage::new([w as usize, h as usize], Color32::BLACK));
            self.showing_black = true;
            self.still_key = 0;
        }
    }

    // ---------- input ----------

    fn poll_assets(&mut self) {
        while let Ok(a) = self.asset_rx.try_recv() {
            match a {
                Asset::Proxy(id, load, path) if load == self.load => {
                    self.proxies.insert(id, path);
                }
                Asset::Peaks(id, load, p) if load == self.load => {
                    self.peaks.insert(id, p);
                }
                Asset::Proxy(..) | Asset::Peaks(..) => {}
                Asset::Thumbs(_, load, _) if load != self.load => {}
                Asset::Thumbs(id, _, imgs) => {
                    let texs = imgs
                        .into_iter()
                        .enumerate()
                        .map(|(k, (t, img))| (t, self.ctx.load_texture(format!("th{id}_{k}"), img, TextureOptions::LINEAR)))
                        .collect();
                    self.thumbs.insert(id, texs);
                }
            }
        }
    }

    fn handle_dropped(&mut self, ctx: &egui::Context) {
        let files: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        for f in files {
            self.import_and_place(&f, false);
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        // Mid-drag, a delete or undo would pull the clip out from under the pointer.
        if ctx.wants_keyboard_input() || !matches!(self.drag, Drag::None) {
            return;
        }
        use egui::{Key, Modifiers};
        let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        // Shifted variants first: a plain pattern may also match a shifted key press.
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
            self.save_project(false);
        }
        let ripple = ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Delete) || i.consume_key(Modifiers::SHIFT, Key::Backspace));
        if ripple {
            self.delete_selected(true);
        }
        let (redo, undo, redo_y, play, split, del, bksp, home, end, sleft, sright, left, right) = ctx.input_mut(|i| {
            (
                i.consume_key(cmd_shift, Key::Z),
                i.consume_key(Modifiers::COMMAND, Key::Z),
                i.consume_key(Modifiers::COMMAND, Key::Y),
                i.consume_key(Modifiers::NONE, Key::Space),
                i.consume_key(Modifiers::NONE, Key::S),
                i.consume_key(Modifiers::NONE, Key::Delete),
                i.consume_key(Modifiers::NONE, Key::Backspace),
                i.consume_key(Modifiers::NONE, Key::Home),
                i.consume_key(Modifiers::NONE, Key::End),
                i.consume_key(Modifiers::SHIFT, Key::ArrowLeft),
                i.consume_key(Modifiers::SHIFT, Key::ArrowRight),
                i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                i.consume_key(Modifiers::NONE, Key::ArrowRight),
            )
        });
        if redo || redo_y {
            self.do_redo();
        } else if undo {
            self.do_undo();
        }
        if play {
            self.toggle_play();
        }
        if split {
            self.split();
        }
        if del || bksp {
            self.delete_selected(false);
        }
        if home {
            self.seek(0.0);
        }
        if end {
            self.seek(self.project.duration());
        }
        let step = if sleft || sright { 1.0 } else { 1.0 / self.project.fps() };
        if left || sleft {
            self.seek(self.playhead - step);
        }
        if right || sright {
            self.seek(self.playhead + step);
        }
    }

    // ---------- panels ----------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.label(RichText::new("RED").strong().size(20.0).color(theme::RED));
                ui.label(RichText::new("ITOR").size(20.0).color(theme::TEXT));
                ui.label(RichText::new("  \\\\\\\\").size(12.0).color(theme::RED));
            });
            ui.separator();
            if ui.button("📂 Import").clicked() {
                self.pick_import(false);
            }
            if ui.button("🎵 Add music").clicked() {
                self.pick_import(true);
            }
            ui.separator();
            if ui.button("💾 Save").on_hover_text("Ctrl+S").clicked() {
                self.save_project(false);
            }
            if ui.button("📁 Open project").clicked() {
                self.pick_open_project();
            }
            ui.separator();
            if ui.add_enabled(!self.undo.is_empty(), egui::Button::new("⟲ Undo")).on_hover_text("Ctrl+Z").clicked() {
                self.do_undo();
            }
            if ui.add_enabled(!self.redo.is_empty(), egui::Button::new("⟳ Redo")).on_hover_text("Ctrl+Y").clicked() {
                self.do_redo();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let btn = egui::Button::new(RichText::new("🎬 Export").size(16.0).strong().color(Color32::WHITE))
                    .fill(theme::RED);
                if ui.add_enabled(!self.project.clips.is_empty(), btn).clicked() {
                    self.open_export();
                }
                if let Some(j) = &self.job {
                    let st = j.status.lock().unwrap().clone();
                    if st.done.is_none() {
                        ui.add(egui::ProgressBar::new(st.progress).desired_width(140.0).show_percentage());
                    }
                }
                ui.weak(&self.status);
            });
        });
    }

    pub fn open_export(&mut self) {
        self.render_open = true;
    }

    fn bin_ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Media");
        ui.horizontal(|ui| {
            if ui.button("📂 Import").clicked() {
                self.pick_import(false);
            }
            if ui.button("🎵 Music").clicked() {
                self.pick_import(true);
            }
        });
        ui.weak("You can also drop files anywhere in the window.");
        ui.separator();
        let mut add: Option<(usize, bool)> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, m) in self.project.media.iter().enumerate() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if let Some((_, tex)) = self.thumbs.get(&i).and_then(|t| t.first()) {
                        let s = tex.size_vec2();
                        let h = 54.0;
                        ui.image((tex.id(), egui::vec2(s.x / s.y * h, h)));
                    }
                    ui.label(RichText::new(&m.name).strong());
                    if m.has_video {
                        ui.weak(format!("{} · {}x{} · {:.0} fps", fmt_time(m.duration), m.width, m.height, m.fps));
                    } else {
                        ui.weak(format!("{} · audio", fmt_time(m.duration)));
                    }
                    if m.has_video && !self.proxies.contains_key(&i) {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.weak("preparing a fast preview");
                        });
                    }
                    ui.horizontal(|ui| {
                        if m.has_video && ui.small_button("+ Video").clicked() {
                            add = Some((i, false));
                        }
                        if m.has_audio && ui.small_button("+ Audio").on_hover_text("Adds only the sound, at the playhead, on a free audio track").clicked() {
                            add = Some((i, true));
                        }
                    });
                });
            }
        });
        if let Some((m, audio)) = add {
            self.place(m, audio);
        }
    }

    fn inspector_ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Clip settings");
        let Some(idx) = self.selected.and_then(|id| self.project.clips.iter().position(|c| c.id == id)) else {
            self.selected = None;
            ui.weak("Click a clip on the timeline to change its settings.");
            if self.project.clips.iter().any(|c| c.track == VIDEO) {
                ui.add_space(8.0);
                let b = egui::Button::new(RichText::new(format!("⚡ {} · all videos", MOVEMENT.name)).strong().color(Color32::WHITE)).fill(theme::RED);
                if ui.add(b).on_hover_text(MOVEMENT.hint).clicked() {
                    self.snapshot();
                    self.project.clips.iter_mut().filter(|c| c.track == VIDEO).for_each(|c| c.apply(&MOVEMENT));
                }
                if ui.button("Light sharpening · all videos").on_hover_text("Makes the picture slightly crisper").clicked() {
                    self.snapshot();
                    self.project.clips.iter_mut().filter(|c| c.track == VIDEO).for_each(|c| c.sharpen = LIGHT_SHARPEN);
                }
            }
            if !self.project.clips.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new("Fade (picture and all sound)").strong());
                ui.add(egui::Slider::new(&mut self.project.fade_in, 0.0..=MAX_FADE).step_by(0.1).suffix(" s").text("At the start"));
                ui.add(egui::Slider::new(&mut self.project.fade_out, 0.0..=MAX_FADE).step_by(0.1).suffix(" s").text("At the end"));
            }
            ui.add_space(12.0);
            ui.label(RichText::new("Shortcuts").strong());
            for (k, v) in [
                ("Space", "play / pause"),
                ("S", "split at the playhead"),
                ("Del", "delete the selected clip"),
                ("Shift+Del", "delete and close the gap"),
                ("Ctrl+Z / Ctrl+Y", "undo / redo"),
                ("Drag an edge", "trim"),
                ("Ctrl + drag an edge", "speed up / slow down"),
                ("Ctrl + wheel", "zoom"),
                ("← →", "one frame back / forward"),
            ] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(k).monospace().color(theme::RED));
                    ui.weak(v);
                });
            }
            return;
        };
        let before = self.snap_state();
        let c0 = self.project.clips[idx].clone();
        let media = self.project.media[c0.media].clone();
        let (_, next_start) = self.project.neighbors(c0.track, c0.id, c0.start);
        let mut apply_color_all = false;
        let mut apply_blur_all = false;
        let mut apply_area_all = false;
        let mut apply_sound_all = false;
        let mut apply_preset_all = false;
        {
            let c = &mut self.project.clips[idx];
            ui.label(RichText::new(&media.name).strong());
            ui.weak(format!("{} · starts at {} · lasts {}", track_name(c.track), fmt_time(c.start), fmt_time(c.dur())));
            ui.separator();

            if media.has_audio {
                ui.label(RichText::new("🔊 Volume").strong());
                let mut pct = c.volume * 100.0;
                if ui.add(egui::Slider::new(&mut pct, 0.0..=200.0).suffix(" %")).changed() {
                    c.volume = pct / 100.0;
                }
                ui.horizontal(|ui| {
                    if ui.button(if c.volume <= 0.0 { "🔈 Unmute" } else { "🔇 Mute" }).clicked() {
                        c.volume = if c.volume <= 0.0 { 1.0 } else { 0.0 };
                    }
                    if ui.button("100 %").clicked() {
                        c.volume = 1.0;
                    }
                });
                ui.horizontal(|ui| {
                    ui.checkbox(&mut c.soft, "Soft sound (ASMR)").on_hover_text("Holds down loud bangs and keeps small, quiet sounds audible");
                    if c.track == VIDEO && ui.button("All videos").on_hover_text("Uses this volume and soft sound setting on every video clip").clicked() {
                        apply_sound_all = true;
                    }
                });
                ui.separator();
            }

            ui.label(RichText::new("⏩ Speed").strong());
            let mut sp = c.speed;
            ui.add(egui::Slider::new(&mut sp, MIN_SPEED..=MAX_SPEED).logarithmic(true).suffix("x"));
            ui.horizontal(|ui| {
                for v in [0.5, 1.0, 1.5, 2.0] {
                    if ui.small_button(format!("{v}x")).clicked() {
                        sp = v;
                    }
                }
            });
            if (sp - c.speed).abs() > 1e-9 {
                // A slower clip gets longer; never let it run into the next one.
                let max_len = next_start - c.start;
                c.speed = sp.max(c.src_len() / max_len).clamp(MIN_SPEED, MAX_SPEED);
            }
            ui.weak("Tip: hold Ctrl and drag a clip's edge.");

            if c.track == VIDEO {
                ui.separator();
                ui.label(RichText::new("⚡ Preset").strong());
                ui.horizontal(|ui| {
                    let b = egui::Button::new(RichText::new(MOVEMENT.name).strong().color(Color32::WHITE)).fill(theme::RED);
                    if ui.add(b).on_hover_text(MOVEMENT.hint).clicked() {
                        c.apply(&MOVEMENT);
                    }
                    if ui.button("All videos").on_hover_text(MOVEMENT.hint).clicked() {
                        apply_preset_all = true;
                    }
                });
                ui.separator();
                ui.label(RichText::new("🎨 Color").strong());
                ui.add(egui::Slider::new(&mut c.saturation, 0.0..=3.0).text("Saturation"));
                ui.add(egui::Slider::new(&mut c.vibrance, -1.0..=2.0).text("Vibrance"));
                ui.add(egui::Slider::new(&mut c.contrast, 0.5..=2.0).text("Contrast"));
                ui.add(egui::Slider::new(&mut c.brightness, -0.3..=0.3).text("Brightness"));
                ui.add(egui::Slider::new(&mut c.fade, 0.0..=1.0).text("Matte blacks"));
                ui.horizontal(|ui| {
                    ui.add(egui::Slider::new(&mut c.sharpen, 0.0..=1.0).step_by(0.05).text("Sharpness"));
                    if ui.small_button("Light").on_hover_text("Makes the picture slightly crisper").clicked() {
                        c.sharpen = LIGHT_SHARPEN;
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("Reset").clicked() {
                        c.reset_color();
                    }
                    if ui.button("Apply to all videos").clicked() {
                        apply_color_all = true;
                    }
                });

                ui.separator();
                ui.label(RichText::new("💨 Motion blur").strong());
                let mut on = c.blur > 0.0;
                if ui.checkbox(&mut on, "On").changed() {
                    c.blur = if on { 1.0 } else { 0.0 };
                }
                if on {
                    ui.add(egui::Slider::new(&mut c.blur, 0.1..=MAX_BLUR).text("Amount"));
                    let mut area = c.keep.is_some();
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut area, "Keep an area sharp").on_hover_text("For overlays that move by themselves, like a rotating mini map").changed() {
                            c.keep = area.then_some(DEFAULT_AREA);
                        }
                        if area && ui.button("All videos").on_hover_text("Uses the same area on every video clip").clicked() {
                            apply_area_all = true;
                        }
                    });
                    if area {
                        ui.weak("Drag the corners on the preview. The playhead has to be on this clip.");
                    }
                }
                if ui.button("Apply to all videos").clicked() {
                    apply_blur_all = true;
                }
                ui.weak(
                    "Blurs along the real movement in the picture. Text and overlays that stay in place remain sharp. \
                     1.0 = the movement of one whole frame.",
                );
            }
        }
        if apply_preset_all {
            self.project.clips.iter_mut().filter(|c| c.track == VIDEO).for_each(|c| c.apply(&MOVEMENT));
        }
        if apply_color_all || apply_blur_all || apply_area_all || apply_sound_all {
            let src = self.project.clips[idx].clone();
            for c in self.project.clips.iter_mut().filter(|c| c.track == VIDEO) {
                if apply_color_all {
                    c.copy_color(&src);
                }
                if apply_blur_all {
                    c.blur = src.blur;
                }
                if apply_area_all {
                    c.keep = src.keep;
                }
                if apply_sound_all {
                    (c.volume, c.soft) = (src.volume, src.soft);
                }
            }
        }
        ui.separator();
        let delete = ui.button("🗑 Delete clip").clicked();
        // One undo step per slider drag, not one per frame.
        let pointer_down = ui.input(|i| i.pointer.any_down());
        if self.project.clips != before.0 {
            if !self.edit_in_progress {
                self.push_undo(before);
            }
            self.edit_in_progress = pointer_down;
        } else if !pointer_down {
            self.edit_in_progress = false;
        }
        if delete {
            self.delete_selected(false);
        }
    }

    fn preview_ui(&mut self, ui: &mut egui::Ui) {
        let avail = ui.available_size();
        let [pw, ph] = self.preview_dims;
        let aspect = pw as f32 / ph as f32;
        let max_h = (avail.y - 30.0).max(50.0);
        let mut size = egui::vec2(avail.x, avail.x / aspect);
        if size.y > max_h {
            size = egui::vec2(max_h * aspect, max_h);
        }
        ui.vertical_centered(|ui| {
            if self.project.clips.is_empty() {
                let (r, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                // Empty state in the style of the banner: hatching either side, RED / ITOR in the middle.
                let p = ui.painter();
                p.rect_filled(r, 6.0, theme::BG_DEEP);
                let band = r.shrink2(egui::vec2(r.width() * 0.06, r.height() * 0.3));
                let side = band.width() * 0.26;
                let lines = Color32::from_gray(150);
                theme::hatch(p, egui::Rect::from_min_size(band.min, egui::vec2(side, band.height())), 7, side / 9.0, lines);
                theme::hatch(
                    p,
                    egui::Rect::from_min_size(egui::pos2(band.right() - side, band.top()), egui::vec2(side, band.height())),
                    7,
                    side / 9.0,
                    lines,
                );
                let c = r.center();
                p.text(c + egui::vec2(0.0, -34.0), egui::Align2::CENTER_CENTER, "RED", egui::FontId::proportional(44.0), theme::RED);
                p.text(c + egui::vec2(0.0, 8.0), egui::Align2::CENTER_CENTER, "ITOR", egui::FontId::proportional(40.0), theme::TEXT);
                p.text(
                    c + egui::vec2(0.0, 50.0),
                    egui::Align2::CENTER_CENTER,
                    "drop your clips here",
                    egui::FontId::proportional(14.0),
                    theme::TEXT_DIM,
                );
            } else if let Some(tex) = &self.preview_tex {
                let level = Color32::from_gray((self.project.level(self.playhead) * 255.0) as u8);
                let r = ui.add(egui::Image::new((tex.id(), size)).tint(level)).rect;
                self.area_handles(ui, r);
            }
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() - 260.0).max(0.0) / 2.0);
                if ui.button(if self.playing { "⏸" } else { "▶" }).clicked() {
                    self.toggle_play();
                }
                ui.label(
                    RichText::new(format!("{} / {}", fmt_time(self.playhead), fmt_time(self.project.duration())))
                        .monospace()
                        .size(15.0),
                );
                if !self.audio.available() {
                    ui.weak("(no sound device)");
                }
            });
        });
    }

    /// Lets the area kept out of the motion blur be dragged on the preview, by a corner or as a whole.
    fn area_handles(&mut self, ui: &mut egui::Ui, r: egui::Rect) {
        let shown = self.selected.and_then(|id| self.project.clip(id)).filter(|c| c.track == VIDEO && c.blur > 0.0 && c.contains(self.playhead));
        let Some((id, area)) = shown.and_then(|c| Some((c.id, c.keep?))).filter(|_| !self.playing) else {
            self.area_drag = None;
            return;
        };
        let at = |p: [f32; 2]| r.min + egui::vec2(p[0] * r.width(), p[1] * r.height());
        let grab = |pos: egui::Pos2| {
            let near = (0..4).min_by(|a, b| at(area[*a]).distance(pos).total_cmp(&at(area[*b]).distance(pos)));
            let inside = egui::Rect::from_points(&area.map(at)).contains(pos);
            near.filter(|i| at(area[*i]).distance(pos) < 14.0).or(inside.then_some(4))
        };
        let resp = ui.interact(r, ui.id().with("sharp area"), egui::Sense::drag());
        if resp.drag_started() {
            self.area_drag = ui.input(|i| i.pointer.press_origin()).and_then(grab);
            if self.area_drag.is_some() {
                self.snapshot();
            }
        }
        let mut now = area;
        // The first frame's movement is the pointer's way to the press, not part of the drag.
        if let Some(i) = self.area_drag.filter(|_| resp.dragged() && !resp.drag_started()) {
            let by = resp.drag_delta() / r.size();
            if let Some(p) = now.get_mut(i) {
                *p = [(p[0] + by.x).clamp(0.0, 1.0), (p[1] + by.y).clamp(0.0, 1.0)];
            } else {
                // The whole area stops at the edge of the picture instead of being squashed.
                for (k, by) in [by.x, by.y].into_iter().enumerate() {
                    let (lo, hi) = area.iter().fold((1.0f32, 0.0f32), |(lo, hi), p| (lo.min(p[k]), hi.max(p[k])));
                    let by = by.clamp(-lo, 1.0 - hi);
                    now.iter_mut().for_each(|p| p[k] += by);
                }
            }
            if let Some(c) = self.project.clip_mut(id) {
                c.keep = Some(now);
            }
        }
        if resp.drag_stopped() {
            self.area_drag = None;
        }
        if resp.hover_pos().and_then(grab).is_some() || self.area_drag.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        let p = ui.painter_at(r.expand(8.0));
        p.add(egui::Shape::closed_line(now.map(at).to_vec(), egui::Stroke::new(2.0_f32, theme::RED)));
        for c in now {
            p.circle(at(c), 5.0, Color32::WHITE, egui::Stroke::new(2.0_f32, theme::RED));
        }
    }

    fn render_window(&mut self, ctx: &egui::Context) {
        if !self.render_open {
            return;
        }
        let mut open = true;
        let running = self.job.as_ref().is_some_and(|j| j.running());
        let dur = self.project.duration();
        let mut start = false;
        egui::Window::new("🎬 Export")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                let s = &mut self.settings;
                ui.add_enabled_ui(!running, |ui| {
                    ui.label(RichText::new("What is it for?").strong());
                    ui.radio_value(&mut s.mode, Mode::HighQuality, "✨ High quality (YouTube, X, TikTok)");
                    if s.mode == Mode::HighQuality {
                        ui.indent("hq", |ui| {
                            ui.weak("No visible loss. The file is large, but these sites compress it again anyway.");
                            if render::has_nvenc() {
                                ui.checkbox(&mut s.gpu, "Encode on the graphics card (NVIDIA: faster, larger file)");
                            }
                        });
                    }
                    ui.radio_value(&mut s.mode, Mode::Size, "📦 Fit a file size (Discord, WhatsApp…) · lower quality");
                    if s.mode == Mode::Size {
                        ui.indent("mb", |ui| {
                            ui.horizontal(|ui| {
                                for mb in [8.0, 10.0, 25.0, 50.0] {
                                    if ui.selectable_label((s.target_mb - mb).abs() < 1e-6, format!("{mb} MB")).clicked() {
                                        s.target_mb = mb;
                                    }
                                }
                                ui.add(egui::DragValue::new(&mut s.target_mb).range(1.0..=4000.0).suffix(" MB").speed(0.5));
                            });
                            let (vk, ak) = render::bitrates(dur, s.target_mb);
                            if vk < 60.0 {
                                ui.colored_label(Color32::LIGHT_RED, "The video is too long for this size.");
                            } else {
                                let (w, h, fps) = render::output_format(&self.project, s, Some(vk));
                                ui.weak(format!("≈ {vk:.0} kbps video + {ak:.0} kbps audio → {w}x{h} @ {fps} fps, two-pass x264"));
                            }
                        });
                    }
                    ui.radio_value(&mut s.mode, Mode::Lossless, "💎 Lossless video (very large, not every player opens it)");
                    ui.add_space(6.0);
                    egui::Grid::new("rset").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label("Resolution");
                        egui::ComboBox::from_id_salt("res").selected_text(s.res.label()).show_ui(ui, |ui| {
                            for r in Res::ALL {
                                ui.selectable_value(&mut s.res, r, r.label());
                            }
                        });
                        ui.end_row();
                        ui.label("FPS");
                        let fps_label = if s.fps <= 0.0 { "Same as source (max 60)".to_string() } else { format!("{}", s.fps) };
                        egui::ComboBox::from_id_salt("fps").selected_text(fps_label).show_ui(ui, |ui| {
                            ui.selectable_value(&mut s.fps, 0.0, "Same as source (max 60)");
                            for f in [30.0, 60.0, 120.0, 144.0] {
                                ui.selectable_value(&mut s.fps, f, format!("{f}"));
                            }
                        });
                        ui.end_row();
                    });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Save to").strong());
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut s.out).desired_width(320.0));
                        if ui.button("Browse…").clicked() {
                            let ext = s.ext();
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter(ext, &[ext])
                                .set_directory(default_out_dir())
                                .set_file_name(format!("clip.{ext}"))
                                .save_file()
                            {
                                s.out = p.to_string_lossy().into_owned();
                            }
                        }
                    });
                    ui.weak(format!("File: {}", s.out_path().display()));
                });
                ui.separator();
                if let Some(job) = &self.job {
                    let st = job.status.lock().unwrap().clone();
                    match &st.done {
                        None => {
                            ui.add(egui::ProgressBar::new(st.progress).show_percentage());
                            ui.weak(&st.stage);
                        }
                        Some(Ok(path)) => {
                            let mb = std::fs::metadata(path).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0);
                            ui.colored_label(Color32::LIGHT_GREEN, format!("✅ Done: {} ({mb:.2} MB)", path.display()));
                            if ui.button("📁 Show in folder").clicked() {
                                let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
                            }
                        }
                        Some(Err(e)) => {
                            ui.colored_label(Color32::LIGHT_RED, e);
                        }
                    }
                }
                ui.horizontal(|ui| {
                    if running {
                        if ui.button("⛔ Cancel").clicked() {
                            if let Some(j) = &self.job {
                                j.cancel.store(true, Ordering::Relaxed);
                            }
                        }
                    } else if ui
                        .add(egui::Button::new(RichText::new("▶ Start export").strong()).fill(theme::RED))
                        .clicked()
                    {
                        start = true;
                    }
                    if self.project.clips.iter().any(|c| c.blur > 0.0) {
                        ui.weak("Motion blur is on, so this takes longer.");
                    }
                });
            });
        if start {
            if self.settings.out.trim().is_empty() {
                self.settings.out = default_out_name();
            }
            // Rendering again: keep the earlier video and number the new one.
            let first = self.settings.out_path();
            let mut n = 2;
            while self.settings.out_path().exists() {
                let stem = first.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                self.settings.out = first.with_file_name(format!("{stem} ({n}).mp4")).to_string_lossy().into_owned();
                n += 1;
            }
            let ctx2 = self.ctx.clone();
            self.job = Some(render::Job::start(self.project.clone(), self.settings.clone(), move || ctx2.request_repaint()));
        }
        self.render_open = open;
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.show(ctx);
    }
}

impl App {
    /// One frame of the whole window.
    pub fn show(&mut self, ctx: &egui::Context) {
        self.poll_assets();
        self.handle_dropped(ctx);
        self.handle_keys(ctx);
        self.tick_playback();

        if !self.ffmpeg_ok {
            egui::TopBottomPanel::top("warn").show(ctx, |ui| {
                ui.colored_label(
                    Color32::LIGHT_RED,
                    "ffmpeg was not found. Put ffmpeg.exe and ffprobe.exe next to Reditor.exe, or install ffmpeg, then restart.",
                );
            });
        }
        egui::TopBottomPanel::top("top").show(ctx, |ui| self.top_bar(ui));
        egui::TopBottomPanel::bottom("timeline")
            .resizable(true)
            .default_height(310.0)
            .min_height(220.0)
            .show(ctx, |ui| self.timeline_ui(ui));
        egui::SidePanel::left("bin").default_width(230.0).show(ctx, |ui| self.bin_ui(ui));
        egui::SidePanel::right("inspector").default_width(280.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.inspector_ui(ui));
        });
        self.update_preview();
        egui::CentralPanel::default().show(ctx, |ui| self.preview_ui(ui));
        self.render_window(ctx);

        if self.job.as_ref().is_some_and(|j| j.running()) {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, Event, PointerButton, Pos2, Rect};

    #[test]
    fn sharp_area_follows_the_pointer() {
        let ctx = egui::Context::default();
        let mut app = App::new(ctx.clone(), vec![]);
        let m = app.project.add_media(crate::model::tests::media(10.0, true));
        let id = app.project.append_clip(m, VIDEO);
        app.selected = Some(id);
        let c = app.project.clip_mut(id).unwrap();
        (c.blur, c.keep) = (1.0, Some([[0.1, 0.1], [0.3, 0.1], [0.3, 0.3], [0.1, 0.3]]));
        let view = Rect::from_min_size(pos2(100.0, 50.0), vec2(1000.0, 500.0));
        let mut time = 0.0;
        let mut frame = |app: &mut App, events: Vec<Event>| {
            time += 1.0 / 60.0;
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 700.0)));
            let input = egui::RawInput { screen_rect, time: Some(time), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.area_handles(ui, view));
            });
        };
        let mut drag = |app: &mut App, from: Pos2, to: Pos2| {
            let press = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(app, vec![]);
            frame(app, vec![Event::PointerMoved(from), press(from, true)]);
            for k in 1..=10 {
                frame(app, vec![Event::PointerMoved(from + (to - from) * (k as f32 / 10.0))]);
            }
            frame(app, vec![press(to, false)]);
            frame(app, vec![]);
            app.project.clip(id).unwrap().keep.unwrap()
        };
        let near = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).abs() < 0.01 && (a[1] - b[1]).abs() < 0.02;
        // the corner at (0.3, 0.3) alone
        let a = drag(&mut app, pos2(400.0, 200.0), pos2(500.0, 250.0));
        assert!(near(a[2], [0.4, 0.4]) && near(a[0], [0.1, 0.1]) && near(a[1], [0.3, 0.1]), "{a:?}");
        // the middle takes all of it along and stops at the edge of the picture
        let b = drag(&mut app, pos2(300.0, 150.0), pos2(50.0, 200.0));
        assert!(near(b[0], [0.0, 0.2]) && near(b[1], [0.2, 0.2]) && near(b[2], [0.3, 0.5]), "{b:?}");
        // elsewhere on the picture nothing happens
        assert_eq!(drag(&mut app, pos2(900.0, 400.0), pos2(800.0, 300.0)), b);
        // one undo step per drag
        app.do_undo();
        assert_eq!(app.project.clip(id).unwrap().keep.unwrap(), a);
    }
}
