//! G.711 μ-law (PCMU, 8 kHz) — what GPT-Live accepts without Opus — and the 16 kHz ↔ 8 kHz
//! conversions around it.

const BIAS: i32 = 0x84;
const CLIP: i32 = 32635;

pub fn encode(s: i16) -> u8 {
    let mut v = s as i32;
    let sign = if v < 0 {
        v = -v;
        0x80
    } else {
        0
    };
    v = v.min(CLIP) + BIAS;
    // Segment = position of the highest set bit of v >> 7 (1..=255 here).
    let exp = 7 - ((v >> 7) as u8).leading_zeros() as i32;
    let mant = (v >> (exp + 3)) & 0x0f;
    !(sign | (exp << 4) as u8 | mant as u8)
}

pub fn decode(u: u8) -> i16 {
    let u = !u;
    let sign = u & 0x80;
    let exp = ((u >> 4) & 7) as i32;
    let mant = (u & 0x0f) as i32;
    let v = (((mant << 3) + BIAS) << exp) - BIAS;
    (if sign != 0 { -v } else { v }) as i16
}

/// 16 kHz → 8 kHz with a short low-pass FIR (keeps state across calls).
#[derive(Default)]
pub struct Down2 {
    hist: [f32; 6],
    odd: bool,
}

/// Half-band-ish low-pass taps (sum = 1), cut-off ≈ 3.4 kHz at 16 kHz.
const TAPS: [f32; 7] = [-0.0322, 0.0, 0.2822, 0.5, 0.2822, 0.0, -0.0322];

impl Down2 {
    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for &x in input {
            let mut acc = TAPS[6] * x as f32;
            for (i, h) in self.hist.iter().enumerate() {
                acc += TAPS[5 - i] * h;
            }
            self.hist.rotate_left(1);
            self.hist[5] = x as f32;
            if self.odd {
                out.push(acc.round().clamp(-32768.0, 32767.0) as i16);
            }
            self.odd = !self.odd;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mulaw_roundtrip_and_reference_points() {
        assert_eq!(encode(0), 0xff);
        assert_eq!(decode(0xff), 0);
        assert_eq!(decode(0x7f), 0);
        assert_eq!(decode(0x00), -32124);
        assert_eq!(decode(0x80), 32124);
        for s in [
            -32768i16, -20000, -1000, -100, -5, 0, 5, 100, 1000, 20000, 32767,
        ] {
            let d = decode(encode(s)) as i32;
            // μ-law keeps ~4 bits of mantissa: error grows with magnitude.
            assert!(
                (d - s as i32).abs() <= (s as i32).abs() / 16 + 16,
                "{s} -> {d}"
            );
        }
    }

    #[test]
    fn downsampling_halves_and_keeps_level() {
        let mut d = Down2::default();
        let mut out = Vec::new();
        // 500 Hz tone at 16 kHz.
        let tone: Vec<i16> = (0..1600)
            .map(|i| {
                (10000.0 * (2.0 * std::f32::consts::PI * 500.0 * i as f32 / 16000.0).sin()) as i16
            })
            .collect();
        d.push(&tone, &mut out);
        assert_eq!(out.len(), 800);
        let peak = out[100..].iter().map(|v| v.abs()).max().unwrap();
        assert!((9000..=10500).contains(&peak), "{peak}");
    }
}
