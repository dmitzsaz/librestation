//! In-memory frames for the three LED framebuffers and their byte encodings.
//!
//! Geometry is read from sysfs on the device (`/sys/class/graphics/fbN/{virtual_size,stride}`):
//! fb0 `ambilight` 12×1 48 bpp (72 B), fb1 `YNDX LED screen` 21×12 24 bpp stride 63 (756 B),
//! fb2 `ring` 36×1 24 bpp (108 B).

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
    pub fn put<T>(self, [r, g, b]: [T; 3]) -> [T; 3] {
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

/// Rear ambilight: 12 zones. The Orion framebuffer drives the paired RGB LEDs.
/// The separate white LEDs have no ledfb trigger.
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
    /// Orion ledfb-rgb48: 9 significant bits per little-endian word, gamma 2.
    Rgb9le,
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

    /// None of the framebuffer layouts has a separate W channel.
    fn rgb_of(c: Rgbw) -> [u16; 3] {
        let [r, g, b, w] = c.map(u16::from);
        [(r + w).min(255), (g + w).min(255), (b + w).min(255)]
    }

    // Orion uses gamma 2. Keep the dominant channel visible at night-light levels.
    fn rgb9([r, g, b]: Rgb) -> [u16; 3] {
        let peak = r.max(g).max(b);
        [r, g, b].map(|c| {
            let floor = u16::from(c == peak && c != 0);
            let level = 511 * u32::from(c).pow(2) / (255 * 255);
            (level as u16).max(floor)
        })
    }

    // Split linear drive levels, assuming W matches equal RGB. Preserve the requested
    // white and leave any neutral light that exceeds the pair's capacity on RGB.
    fn orion_pixel([r, g, b, w]: Rgbw) -> ([u16; 3], [u8; 2]) {
        let [r, g, b] = Self::rgb9([r, g, b]);
        let requested = (510 * u32::from(w).pow(2) / (255 * 255)) as u16;
        let requested = requested.max(u16::from(w != 0));
        let common = r.min(g).min(b);
        // Full-scale RGB white (511) maps to the pair's full scale (255 + 255).
        let shared = if w == 0 {
            common
        } else {
            common.min(510 - requested)
        };
        let sum = (requested + shared).min(510);
        let pair = [sum.div_ceil(2) as u8, (sum / 2) as u8];
        ([r - shared, g - shared, b - shared], pair)
    }

    /// Native Orion output, with one white LED pair per framebuffer pixel.
    pub fn encode_orion_rgbw(&self, order: ColorOrder) -> (Vec<u8>, [[u8; 2]; AMBIENT_ZONES]) {
        let mut bytes = Vec::with_capacity(AMBIENT_ZONES * 6);
        let white = self.px.map(|pixel| {
            let (rgb, pair) = Self::orion_pixel(pixel);
            for c in order.put(rgb) {
                bytes.extend_from_slice(&c.to_le_bytes());
            }
            pair
        });
        (bytes, white)
    }

    pub fn encode(&self, fmt: AmbientFormat, order: ColorOrder) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(AMBIENT_ZONES * 6);
        for &p in &self.px {
            let [r, g, b] = Self::rgb_of(p);
            let [c0, c1, c2] = order.put([r as u8, g as u8, b as u8]);
            match fmt {
                AmbientFormat::Unknown => return None,
                AmbientFormat::Rgb9le => {
                    // fbset: rgba 9/32,9/16,9/0,0/0 (order BGR). Quasar truncates
                    // 511 * (c/255)^2 directly to a word, without an 8-bit intermediate.
                    for v in Self::rgb9([c0, c1, c2]) {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                }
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
    fn orion_ambilight_words_match_stock_violet() {
        let mut frame = AmbientFrame::fill([0x6b, 0x0f, 0xff, 0]);
        frame.px[11] = [255, 0, 0, 128];
        let bytes = frame
            .encode(AmbientFormat::Rgb9le, ColorOrder::Bgr)
            .unwrap();
        assert_eq!(bytes.len(), 72);
        assert_eq!(&bytes[..66], [0xff, 1, 1, 0, 89, 0].repeat(11));
        assert_eq!(&bytes[66..], &[128, 0, 128, 0, 0xff, 1]);
    }

    #[test]
    fn orion_mixes_white_in_linear_light_per_zone() {
        let mut frame = AmbientFrame::default();
        frame.px[0] = [255, 170, 84, 0]; // warm white, drive levels 511, 227, 55
        frame.px[1] = [255, 155, 0, 0]; // saturated orange
        frame.px[11] = [220, 180, 140, 220]; // explicit W leaves room for 131
        let (rgb, pairs) = frame.encode_orion_rgbw(ColorOrder::Bgr);
        assert_eq!(&rgb[..6], &[0, 0, 172, 0, 200, 1]);
        assert_eq!(pairs[0], [28, 27]);
        assert_eq!(&rgb[6..12], &[0, 0, 188, 0, 255, 1]);
        assert_eq!(pairs[1], [0, 0]);
        assert_eq!(&rgb[66..], &[23, 0, 123, 0, 249, 0]);
        assert_eq!(pairs[11], [255, 255]);
    }

    #[test]
    fn orion_gray_and_explicit_white_use_balanced_pairs() {
        for value in 0..=255 {
            let (rgb, [a, b]) = AmbientFrame::orion_pixel([value, value, value, 0]);
            assert_eq!(rgb, [0; 3]);
            assert!(a.abs_diff(b) <= 1);
            let (_, [c, d]) = AmbientFrame::orion_pixel([0, 0, 0, value]);
            assert!(c.abs_diff(d) <= 1);
            let sum = u16::from(a) + u16::from(b);
            assert_eq!(sum, AmbientFrame::rgb9([value; 3])[0].min(510));
            assert!(sum.abs_diff(u16::from(c) + u16::from(d)) <= 1);
        }
        assert_eq!(AmbientFrame::orion_pixel([1, 0, 3, 0]), ([0, 0, 1], [0; 2]));
        assert_eq!(AmbientFrame::orion_pixel([1, 1, 1, 0]), ([0; 3], [1, 0]));
        assert_eq!(AmbientFrame::orion_pixel([255; 4]), ([511; 3], [255; 2]));
    }

    #[test]
    fn orion_night_light_and_black_are_distinct() {
        let mut frame = AmbientFrame::default();
        frame.px[0] = [1, 0, 3, 0];
        let bytes = frame
            .encode(AmbientFormat::Rgb9le, ColorOrder::Bgr)
            .unwrap();
        assert_eq!(bytes[0], 1);
        assert!(bytes[1..].iter().all(|&b| b == 0));
    }

    #[test]
    fn ring_order() {
        let f = RingFrame::fill([1, 2, 3]);
        assert_eq!(&f.encode(ColorOrder::Bgr)[..3], &[3, 2, 1]);
        assert_eq!(&f.encode(ColorOrder::Rgb)[..3], &[1, 2, 3]);
    }
}
