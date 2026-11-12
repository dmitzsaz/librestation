//! Stock Quasar LED animations (`/system/vendor/quasar/ledpatterns/**.led`), read at run time
//! from the device; nothing is copied into this repository.
//!
//! Text format: an optional header line (`no_size_optimization`), then one frame per line:
//! `W×H` pixels as `RRGGBB` hex tokens (row-major) and, usually, the frame duration in ms as the
//! last token. Screen clips are 21×12 grey; we keep one brightness byte per pixel (max channel).

use crate::frame::{ScreenFrame, SCREEN_H, SCREEN_W};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct ScreenClip {
    pub frames: Vec<ScreenFrame>,
    pub ms: Vec<u32>,
}

fn hex6(t: &str) -> Option<u8> {
    if t.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(t, 16).ok()?;
    Some(((v >> 16) & 0xff).max((v >> 8) & 0xff).max(v & 0xff) as u8)
}

impl ScreenClip {
    pub fn parse(text: &str) -> Result<ScreenClip, String> {
        let n = SCREEN_W * SCREEN_H;
        let mut clip = ScreenClip {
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
            let mut f = ScreenFrame::default();
            for (i, tok) in t[..n].iter().enumerate() {
                f.px[i] = hex6(tok).ok_or_else(|| format!("line {}: bad pixel {tok:?}", no + 1))?;
            }
            clip.frames.push(f);
            clip.ms.push(ms);
        }
        if clip.frames.is_empty() {
            return Err("no frames".into());
        }
        Ok(clip)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<ScreenClip, String> {
        let p = path.as_ref();
        let text = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        ScreenClip::parse(&text).map_err(|e| format!("{}: {e}", p.display()))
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
