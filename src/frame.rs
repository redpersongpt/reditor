//! 10-bit 4:2:0 video frames as they travel between the decoder, motion blur, grading and encoder.
//! Everything is computed at 10 bits so grading and blurring don't add banding.

use crate::model::Clip;
use eframe::egui::ColorImage;
use std::io::{ErrorKind, Read, Write};

/// What ffmpeg calls this layout.
pub const PIX_FMT: &str = "yuv420p10le";

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub w: usize,
    pub h: usize,
    /// Y, then U, then V, tightly packed.
    pub data: Vec<u16>,
}

fn as_bytes_mut(v: &mut [u16]) -> &mut [u8] {
    // SAFETY: u16 has no invalid bit patterns and u8 has weaker alignment; the length covers the same memory.
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), v.len() * 2) }
}

fn as_bytes(v: &[u16]) -> &[u8] {
    // SAFETY: as above, for shared access.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 2) }
}

impl Frame {
    /// `w` and `h` must be even.
    pub fn black(w: usize, h: usize) -> Self {
        let mut data = vec![64u16; w * h];
        data.resize(w * h * 3 / 2, 512);
        Frame { w, h, data }
    }

    /// Reads one frame; `Ok(None)` at the end of the stream (a cut-off last frame counts as the end).
    pub fn read(r: &mut impl Read, w: usize, h: usize) -> std::io::Result<Option<Frame>> {
        let mut data = vec![0u16; w * h * 3 / 2];
        match r.read_exact(as_bytes_mut(&mut data)) {
            Ok(()) => Ok(Some(Frame { w, h, data })),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Towards black: 0 = black, 1 = unchanged.
    pub fn dim(&mut self, level: f32) {
        let k = (level.clamp(0.0, 1.0) * 4096.0) as i32;
        let to = |p: &mut u16, zero: i32| *p = (zero + (((*p as i32 - zero) * k + 2048) >> 12)) as u16;
        let (y, u, v) = self.planes_mut();
        y.iter_mut().for_each(|p| to(p, 64));
        u.iter_mut().chain(v).for_each(|p| to(p, 512));
    }

    pub fn write(&self, w: &mut impl Write) -> std::io::Result<()> {
        w.write_all(as_bytes(&self.data))
    }

    pub fn y(&self) -> &[u16] {
        &self.data[..self.w * self.h]
    }

    /// U and V planes.
    pub fn uv(&self) -> (&[u16], &[u16]) {
        let n = self.w * self.h;
        self.data[n..].split_at(n / 4)
    }

    /// Y, U and V planes for writing.
    pub fn planes_mut(&mut self) -> (&mut [u16], &mut [u16], &mut [u16]) {
        let n = self.w * self.h;
        let (y, c) = self.data.split_at_mut(n);
        let (u, v) = c.split_at_mut(n / 4);
        (y, u, v)
    }

    /// BT.709 to RGB, for the preview.
    pub fn to_image(&self) -> ColorImage {
        let (yp, (up, vp)) = (self.y(), self.uv());
        let cw = self.w / 2;
        let mut rgba = Vec::with_capacity(self.w * self.h * 4);
        for y in 0..self.h {
            for x in 0..self.w {
                let l = (yp[y * self.w + x] as f32 - 64.0) * (255.0 / 876.0);
                let c = (y / 2) * cw + x / 2;
                let u = (up[c] as f32 - 512.0) * (255.0 / 896.0);
                let v = (vp[c] as f32 - 512.0) * (255.0 / 896.0);
                rgba.extend([(l + 1.5748 * v) as u8, (l - 0.1873 * u - 0.4681 * v) as u8, (l + 1.8556 * u) as u8, 255]);
            }
        }
        ColorImage::from_rgba_unmultiplied([self.w, self.h], &rgba)
    }
}

/// Colour grade of a clip. Curves roll off instead of clipping, so highlights, shadows and
/// strongly saturated colours keep their detail.
#[derive(Clone)]
pub struct Grade {
    luma: Vec<u16>,
    saturation: f32,
    vibrance: f32,
}

/// Chroma beyond this fraction of full scale is compressed softly rather than clipped.
const KNEE: f32 = 0.7;

fn tone(x: f32, contrast: f32, brightness: f32, fade: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    // Brightness moves the middle and leaves black and white where they are.
    let x = x.powf((0.5 + brightness.clamp(-0.45, 0.45)).ln() / 0.5f32.ln());
    let t = 2.0 * x - 1.0;
    let t = if contrast >= 1.0 { t * contrast / (1.0 + (contrast - 1.0) * t.abs()) } else { t * contrast };
    let lift = 0.12 * fade;
    lift + (0.5 + 0.5 * t) * (1.0 - lift)
}

impl Grade {
    /// None when the clip's colours are untouched.
    pub fn of(c: &Clip) -> Option<Grade> {
        let near = |a: f32, b: f32| (a - b).abs() < 0.004;
        if near(c.saturation, 1.0) && near(c.contrast, 1.0) && near(c.vibrance, 0.0) && near(c.brightness, 0.0) && near(c.fade, 0.0) {
            return None;
        }
        let luma = (0..1024)
            .map(|i| (64.0 + 876.0 * tone((i as f32 - 64.0) / 876.0, c.contrast, c.brightness, c.fade)).round() as u16)
            .collect();
        Some(Grade { luma, saturation: c.saturation, vibrance: c.vibrance })
    }

    pub fn apply(&self, f: &mut Frame) {
        let (y, u, v) = f.planes_mut();
        for p in y.iter_mut() {
            *p = self.luma[(*p & 1023) as usize];
        }
        if (self.saturation - 1.0).abs() < 0.004 && self.vibrance.abs() < 0.004 {
            return;
        }
        for (pu, pv) in u.iter_mut().zip(v.iter_mut()) {
            let (a, b) = ((*pu as f32 - 512.0) / 448.0, (*pv as f32 - 512.0) / 448.0);
            let r = (a * a + b * b).sqrt();
            // Vibrance pushes dull colours more than ones that are already strong.
            let gain = self.saturation * (1.0 + self.vibrance * (1.0 - (r / 0.6).min(1.0))).max(0.0);
            let mut to = r * gain;
            if gain > 1.0 && to > KNEE {
                to = r.max(KNEE + (1.0 - KNEE) * (1.0 - (-(to - KNEE) / (1.0 - KNEE)).exp()));
            }
            let k = if r > 1e-5 { to / r * 448.0 } else { 0.0 };
            *pu = (512.0 + a * k).round().clamp(64.0, 960.0) as u16;
            *pv = (512.0 + b * k).round().clamp(64.0, 960.0) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip() -> Clip {
        Clip::new(0, 0, 0, 0.0, 1.0)
    }

    #[test]
    fn frame_io_round_trips() {
        let mut f = Frame::black(4, 2);
        f.data[3] = 700;
        let mut buf = Vec::new();
        f.write(&mut buf).unwrap();
        assert_eq!(buf.len(), 4 * 2 * 3);
        let mut r = &buf[..];
        assert_eq!(Frame::read(&mut r, 4, 2).unwrap().unwrap(), f);
        assert!(Frame::read(&mut r, 4, 2).unwrap().is_none());
    }

    #[test]
    fn untouched_clip_has_no_grade() {
        assert!(Grade::of(&clip()).is_none());
    }

    #[test]
    fn contrast_never_clips_or_reverses_tones() {
        let mut c = clip();
        c.contrast = 1.8;
        c.brightness = -0.1;
        let g = Grade::of(&c).unwrap();
        // every step between black and white survives in order, and the ends stay put
        assert!(g.luma[64..=940].windows(2).all(|w| w[1] >= w[0]));
        assert_eq!((g.luma[64], g.luma[940]), (64, 940));
        assert!(g.luma[930] < 940 && g.luma[90] > 64, "detail near white and black is kept");
        assert!(g.luma[300] < 300 && g.luma[800] > 800);
    }

    #[test]
    fn saturation_keeps_differences_between_strong_colours() {
        let mut c = clip();
        c.saturation = 2.25;
        let g = Grade::of(&c).unwrap();
        let mut f = Frame::black(4, 2);
        let n = f.data.len();
        f.data[n - 2] = 512 + 180; // two reds that a plain multiply would clip to the same value
        f.data[n - 1] = 512 + 220;
        g.apply(&mut f);
        let (a, b) = (f.data[n - 2], f.data[n - 1]);
        assert!(a > 512 + 220 && b > a + 5 && b < 960, "{a} {b}");
    }

    #[test]
    fn fade_lifts_blacks_only() {
        let mut c = clip();
        c.fade = 1.0;
        let g = Grade::of(&c).unwrap();
        assert!(g.luma[64] > 150);
        assert_eq!(g.luma[940], 940);
    }
}
