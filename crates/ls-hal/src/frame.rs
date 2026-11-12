//! In-memory frames for the three LED framebuffers and their byte encodings.
//!
//! Geometry is read from sysfs on the device (`/sys/class/graphics/fbN/{virtual_size,stride}`):
//! fb0 `ambilight` 12×1 48 bpp (72 B), fb1 `YNDX LED screen` 21×12 24 bpp stride 63 (756 B),
//! fb2 `ring` 36×1 24 bpp (108 B). Byte order and the meaning of the 48-bpp pixels are
//! **unverified** on Orion, hence the configurable encoders.

use serde::{Deserialize, Serialize};

pub const SCREEN_W: usize = 21;
pub const SCREEN_H: usize = 12;
pub const RING_LEDS: usize = 36;
pub const AMBIENT_ZONES: usize = 12;

pub type Rgb = [u8; 3];
pub type Rgbw = [u8; 4];

/// Monochrome front screen; one brightness byte per segment.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScreenFrame {
    pub px: [u8; SCREEN_W * SCREEN_H],
}

impl Default for ScreenFrame {
    fn default() -> Self {
        ScreenFrame {
            px: [0; SCREEN_W * SCREEN_H],
        }
    }
}

impl ScreenFrame {
    pub fn set(&mut self, x: i32, y: i32, v: u8) {
        if (0..SCREEN_W as i32).contains(&x) && (0..SCREEN_H as i32).contains(&y) {
            self.px[y as usize * SCREEN_W + x as usize] = v;
        }
    }
    pub fn get(&self, x: usize, y: usize) -> u8 {
        self.px[y * SCREEN_W + x]
    }
    pub fn is_blank(&self) -> bool {
        self.px.iter().all(|&v| v == 0)
    }
    /// Builds a frame from 252 bytes (row-major) as sent over IPC.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let px: [u8; SCREEN_W * SCREEN_H] = b.try_into().ok()?;
        Some(ScreenFrame { px })
    }
    /// ASCII art for logs and the simulator (`#` lit, `+` dim, `.` off).
    pub fn to_ascii(&self) -> String {
        let mut s = String::with_capacity((SCREEN_W + 1) * SCREEN_H);
        for y in 0..SCREEN_H {
            for x in 0..SCREEN_W {
                s.push(match self.get(x, y) {
                    0 => '.',
                    1..=127 => '+',
                    _ => '#',
                });
            }
            s.push('\n');
        }
        s
    }
    /// fb1 encoding: 24 bpp, stride 63, the same value in all three bytes (the screen is
    /// monochrome; which byte the driver uses is unverified, so all are set).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; SCREEN_W * SCREEN_H * 3];
        for (i, &v) in self.px.iter().enumerate() {
            out[i * 3..i * 3 + 3].copy_from_slice(&[v, v, v]);
        }
        out
    }
}

/// Order of colour bytes in a 24-bpp LED framebuffer. On the Station Midi ring the order is
/// B, G, R (Pulsar docs); on Orion it is unverified.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ColorOrder {
    #[default]
    Bgr,
    Rgb,
    Grb,
}

impl ColorOrder {
    pub fn put(self, c: Rgb) -> [u8; 3] {
        let [r, g, b] = c;
        match self {
            ColorOrder::Rgb => [r, g, b],
            ColorOrder::Bgr => [b, g, r],
            ColorOrder::Grb => [g, r, b],
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RingFrame {
    pub px: [Rgb; RING_LEDS],
}

impl Default for RingFrame {
    fn default() -> Self {
        RingFrame {
            px: [[0; 3]; RING_LEDS],
        }
    }
}

impl RingFrame {
    pub fn fill(c: Rgb) -> Self {
        RingFrame { px: [c; RING_LEDS] }
    }
    pub fn encode(&self, order: ColorOrder) -> Vec<u8> {
        self.px.iter().flat_map(|&c| order.put(c)).collect()
    }
    pub fn scaled(&self, k: f32) -> Self {
        let mut f = self.clone();
        for p in &mut f.px {
            for c in p.iter_mut() {
                *c = (*c as f32 * k).round().clamp(0.0, 255.0) as u8;
            }
        }
        f
    }
}

/// Rear ambilight: 12 zones. sysfs exposes RGBW LEDs `ambilight{0..11}{a,b}`, but the
/// framebuffer has 6 bytes per zone, so the mapping is one of the [`AmbientFormat`] guesses
/// until verified on the device.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AmbientFrame {
    pub px: [Rgbw; AMBIENT_ZONES],
}

impl Default for AmbientFrame {
    fn default() -> Self {
        AmbientFrame {
            px: [[0; 4]; AMBIENT_ZONES],
        }
    }
}

/// How 48-bpp ambilight pixels are laid out. `Unknown` refuses hardware writes.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AmbientFormat {
    #[default]
    Unknown,
    /// R, G, B as 16-bit little-endian each.
    Rgb16le,
    /// Two sub-LEDs (a, b) per zone, 8-bit R, G, B each, both driven the same.
    AbRgb8,
}

impl AmbientFrame {
    pub fn fill(c: Rgbw) -> Self {
        AmbientFrame {
            px: [c; AMBIENT_ZONES],
        }
    }

    /// White is folded into RGB because neither guessed layout has a W channel.
    fn rgb_of(c: Rgbw) -> [u16; 3] {
        let [r, g, b, w] = c.map(u16::from);
        [(r + w).min(255), (g + w).min(255), (b + w).min(255)]
    }

    pub fn encode(&self, fmt: AmbientFormat, order: ColorOrder) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(AMBIENT_ZONES * 6);
        for &p in &self.px {
            let [r, g, b] = Self::rgb_of(p);
            let [c0, c1, c2] = order.put([r as u8, g as u8, b as u8]);
            match fmt {
                AmbientFormat::Unknown => return None,
                AmbientFormat::Rgb16le => {
                    for c in [c0, c1, c2] {
                        out.extend_from_slice(&(u16::from(c) * 257).to_le_bytes());
                    }
                }
                AmbientFormat::AbRgb8 => out.extend_from_slice(&[c0, c1, c2, c0, c1, c2]),
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_match_device_framebuffers() {
        assert_eq!(ScreenFrame::default().encode().len(), 756);
        assert_eq!(RingFrame::default().encode(ColorOrder::Bgr).len(), 108);
        let a = AmbientFrame::default();
        assert_eq!(
            a.encode(AmbientFormat::Rgb16le, ColorOrder::Rgb)
                .unwrap()
                .len(),
            72
        );
        assert_eq!(
            a.encode(AmbientFormat::AbRgb8, ColorOrder::Rgb)
                .unwrap()
                .len(),
            72
        );
        assert!(a.encode(AmbientFormat::Unknown, ColorOrder::Rgb).is_none());
    }

    #[test]
    fn ring_order() {
        let f = RingFrame::fill([1, 2, 3]);
        assert_eq!(&f.encode(ColorOrder::Bgr)[..3], &[3, 2, 1]);
        assert_eq!(&f.encode(ColorOrder::Rgb)[..3], &[1, 2, 3]);
    }
}
