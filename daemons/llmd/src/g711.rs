//! G.711 μ-law (PCMU, 8 kHz), what GPT-Live accepts without Opus.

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
}
