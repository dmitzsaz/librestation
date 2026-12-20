//! Stock Quasar LED animations (`/system/vendor/quasar/ledpatterns/**.led`), read at run time
//! from the device; nothing is copied into this repository.
//!
//! Text format: an optional header line (`no_size_optimization`), then one frame per line:
//! `W×H` pixels as `RRGGBB` hex tokens (row-major) and, usually, the frame duration in ms as the
//! last token. Screen clips are 21×12 grey; we keep one brightness byte per pixel (max channel).

use crate::frame::{Rgb, RingFrame, ScreenFrame, RING_LEDS, SCREEN_H, SCREEN_W};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Clip<F> {
    pub frames: Vec<F>,
    pub ms: Vec<u32>,
}

pub type ScreenClip = Clip<ScreenFrame>;
pub type RingClip = Clip<RingFrame>;

fn hex6(t: &str) -> Option<Rgb> {
    if t.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(t, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

pub trait LedFrame: Default {
    const PIXELS: usize;
    fn put(&mut self, i: usize, rgb: Rgb);
}

impl LedFrame for ScreenFrame {
    const PIXELS: usize = SCREEN_W * SCREEN_H;
    fn put(&mut self, i: usize, [r, g, b]: Rgb) {
        self.px[i] = r.max(g).max(b);
    }
}

impl LedFrame for RingFrame {
    const PIXELS: usize = RING_LEDS;
    fn put(&mut self, i: usize, rgb: Rgb) {
        self.px[i] = rgb;
    }
}

impl<F: LedFrame> Clip<F> {
    pub fn parse(text: &str) -> Result<Self, String> {
        let n = F::PIXELS;
        let mut clip = Self {
            frames: Vec::new(),
            ms: Vec::new(),
        };
        for (no, line) in text.lines().enumerate() {
            let t: Vec<&str> = line.split_whitespace().collect();
            if t.is_empty() || hex6(t[0]).is_none() {
                continue; // header or blank
            }
            let ms = match t.len() {
                l if l == n => 20,
                l if l == n + 1 => t[n]
                    .parse()
                    .map_err(|_| format!("line {}: bad duration {:?}", no + 1, t[n]))?,
                l => {
                    return Err(format!(
                        "line {}: {l} tokens, expected {n} or {}",
                        no + 1,
                        n + 1
                    ))
                }
            };
            let mut f = F::default();
            for (i, tok) in t[..n].iter().enumerate() {
                f.put(
                    i,
                    hex6(tok).ok_or_else(|| format!("line {}: bad pixel {tok:?}", no + 1))?,
                );
            }
            clip.frames.push(f);
            clip.ms.push(ms);
        }
        if clip.frames.is_empty() {
            return Err("no frames".into());
        }
        Ok(clip)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let p = path.as_ref();
        let text = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        Self::parse(&text).map_err(|e| format!("{}: {e}", p.display()))
    }

    /// One pass in wall-clock time, with no hold on the final frame.
    pub fn frame_at(&self, mut elapsed_ms: u64) -> Option<&F> {
        for (frame, &ms) in self.frames.iter().zip(&self.ms) {
            if elapsed_ms < ms as u64 {
                return Some(frame);
            }
            elapsed_ms -= ms as u64;
        }
        None
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn duration_ms(&self) -> u64 {
        self.ms.iter().map(|&m| m as u64).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(v: &str, ms: Option<u32>) -> String {
        let mut s = vec![v; SCREEN_W * SCREEN_H].join(" ");
        if let Some(m) = ms {
            s.push_str(&format!(" {m}"));
        }
        s
    }

    #[test]
    fn ring_preserves_rgb_and_timing() {
        let row = vec!["a315f7"; RING_LEDS].join(" ");
        let c = RingClip::parse(&format!("{row} 10\n{row} 30")).unwrap();
        assert_eq!(c.frame_at(39).unwrap().px[35], [163, 21, 247]);
        assert!(c.frame_at(40).is_none());
        assert!(ScreenClip::parse(&row).is_err());
    }

    #[test]
    fn parses_with_and_without_header_and_duration() {
        let text = format!(
            "no_size_optimization\n{}\n{}\n",
            line("000000", Some(40)),
            line("10a0ff", None)
        );
        let c = ScreenClip::parse(&text).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c.ms, vec![40, 20]);
        assert_eq!(c.frames[0].px[0], 0);
        assert_eq!(c.frames[1].px[5], 0xff);
        assert_eq!(c.duration_ms(), 60);
        assert!(ScreenClip::parse("000000 000000 20\n").is_err());
    }
}
