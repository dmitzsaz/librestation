//! Tiny raster helpers for the 21×12 screen and the 36-LED ring.

use crate::frame::{Rgb, RingFrame, ScreenFrame, RING_LEDS, SCREEN_H, SCREEN_W};

/// 4×7 glyphs, one byte per row, bit 3 = leftmost column.
fn glyph(c: char) -> Option<(u8, [u8; 7])> {
    // (width, rows)
    Some(match c {
        '0' => (4, [0b0110, 0b1001, 0b1001, 0b1001, 0b1001, 0b1001, 0b0110]),
        '1' => (4, [0b0010, 0b0110, 0b0010, 0b0010, 0b0010, 0b0010, 0b0111]),
        '2' => (4, [0b0110, 0b1001, 0b0001, 0b0010, 0b0100, 0b1000, 0b1111]),
        '3' => (4, [0b1110, 0b0001, 0b0001, 0b0110, 0b0001, 0b0001, 0b1110]),
        '4' => (4, [0b0010, 0b0110, 0b1010, 0b1010, 0b1111, 0b0010, 0b0010]),
        '5' => (4, [0b1111, 0b1000, 0b1110, 0b0001, 0b0001, 0b1001, 0b0110]),
        '6' => (4, [0b0110, 0b1000, 0b1000, 0b1110, 0b1001, 0b1001, 0b0110]),
        '7' => (4, [0b1111, 0b0001, 0b0010, 0b0010, 0b0100, 0b0100, 0b0100]),
        '8' => (4, [0b0110, 0b1001, 0b1001, 0b0110, 0b1001, 0b1001, 0b0110]),
        '9' => (4, [0b0110, 0b1001, 0b1001, 0b0111, 0b0001, 0b0001, 0b0110]),
        '-' => (4, [0, 0, 0, 0b1111, 0, 0, 0]),
        ':' => (1, [0, 0b1000, 0b1000, 0, 0b1000, 0b1000, 0]),
        ' ' => (1, [0; 7]),
        _ => return None,
    })
}

pub const GLYPH_H: i32 = 7;

/// Width in columns of `text` with one blank column between glyphs.
pub fn text_width(text: &str) -> i32 {
    let ws: Vec<i32> = text
        .chars()
        .filter_map(glyph)
        .map(|(w, _)| w as i32)
        .collect();
    if ws.is_empty() {
        0
    } else {
        ws.iter().sum::<i32>() + ws.len() as i32 - 1
    }
}

/// Draws `text` with its top-left corner at (x, y). Unknown characters are skipped.
pub fn draw_text(f: &mut ScreenFrame, mut x: i32, y: i32, text: &str, v: u8) {
    for c in text.chars() {
        let Some((w, rows)) = glyph(c) else { continue };
        for (dy, row) in rows.iter().enumerate() {
            for dx in 0..w {
                if row & (1 << (w.max(4) - 1 - dx)) != 0 {
                    f.set(x + dx as i32, y + dy as i32, v);
                }
            }
        }
        x += w as i32 + 1;
    }
}

pub fn draw_centered(f: &mut ScreenFrame, y: i32, text: &str, v: u8) {
    let x = (SCREEN_W as i32 - text_width(text)) / 2;
    draw_text(f, x, y, text, v);
}

/// Stock clock font (docs/research/orion-clock.md: recovered from the stock `maind` and checked
/// against a capture of the stock screen): 4×7, bit 3 = leftmost column.
const CLOCK_DIGITS: [[u8; 7]; 10] = [
    [0b1111, 0b1001, 0b1001, 0b1001, 0b1001, 0b1001, 0b1111], // 0
    [0b0011, 0b0001, 0b0001, 0b0001, 0b0001, 0b0001, 0b0001], // 1
    [0b1111, 0b0001, 0b0001, 0b1111, 0b1000, 0b1000, 0b1111], // 2
    [0b1111, 0b0001, 0b0001, 0b0111, 0b0001, 0b0001, 0b1111], // 3
    [0b1001, 0b1001, 0b1001, 0b1111, 0b0001, 0b0001, 0b0001], // 4
    [0b1111, 0b1000, 0b1000, 0b1111, 0b0001, 0b0001, 0b1111], // 5
    [0b1111, 0b1000, 0b1000, 0b1111, 0b1001, 0b1001, 0b1111], // 6
    [0b1111, 0b0001, 0b0001, 0b0001, 0b0001, 0b0001, 0b0001], // 7
    [0b1111, 0b1001, 0b1001, 0b1111, 0b1001, 0b1001, 0b1111], // 8
    [0b1111, 0b1001, 0b1001, 0b1111, 0b0001, 0b0001, 0b1111], // 9
];

/// Stock layout: digit cells at columns 0, 5, 12, 17, colon at column 10, rows 2..8.
const CLOCK_CELLS: [i32; 4] = [0, 5, 12, 17];
const CLOCK_TOP: i32 = 2;

fn clock_digit(f: &mut ScreenFrame, x: i32, d: u32, v: u8) {
    for (dy, row) in CLOCK_DIGITS[(d % 10) as usize].iter().enumerate() {
        for dx in 0..4 {
            if row & (0b1000 >> dx) != 0 {
                f.set(x + dx, CLOCK_TOP + dy as i32, v);
            }
        }
    }
}

/// Stock fade-in when the clock replaces another screen: one step per 10 ms.
pub const CLOCK_RAMP: [u8; 13] = [0, 0, 16, 32, 48, 64, 80, 96, 128, 160, 192, 224, 255];

/// Two zero-padded two-digit numbers in the stock clock layout (`HH:MM`, timer `MM:SS`).
pub fn digits_pair(left: u32, right: u32, colon: bool, v: u8) -> ScreenFrame {
    let mut f = ScreenFrame::default();
    let (l, r) = (left % 100, right % 100);
    for (x, d) in CLOCK_CELLS.iter().zip([l / 10, l % 10, r / 10, r % 10]) {
        clock_digit(&mut f, *x, d, v);
    }
    if colon {
        f.set(10, CLOCK_TOP + 2, v);
        f.set(10, CLOCK_TOP + 4, v);
    }
    f
}

/// Stock 12-hour conversion: 00 → 12, 13…23 → 01…11, no AM/PM.
pub fn hour12(hour: u32) -> u32 {
    match hour % 24 {
        0 => 12,
        h if h > 12 => h - 12,
        h => h,
    }
}

/// `HH:MM` as the stock firmware draws it: leading zero, steady colon (`colon: false` hides it).
pub fn clock(hour: u32, minute: u32, colon: bool, v: u8) -> ScreenFrame {
    digits_pair(hour % 24, minute % 60, colon, v)
}

/// Stock timer countdown `MM:SS` (below 100 minutes), rounded up to the second.
pub fn countdown(remaining_ms: u64, v: u8) -> ScreenFrame {
    let s = remaining_ms.div_ceil(1000).min(99 * 60 + 59) as u32;
    digits_pair(s / 60, s % 60, true, v)
}

/// Volume overlay: the percentage and a bar on the bottom row.
pub fn volume_screen(percent: u8, muted: bool, v: u8) -> ScreenFrame {
    let mut f = ScreenFrame::default();
    let text = if muted {
        "--".to_string()
    } else {
        percent.min(100).to_string()
    };
    draw_centered(&mut f, 2, &text, v);
    let lit = (percent.min(100) as usize * SCREEN_W + 50) / 100;
    for x in 0..SCREEN_W {
        let level = if x < lit && !muted { v } else { v / 8 };
        f.set(x as i32, SCREEN_H as i32 - 1, level);
    }
    f
}

/// Ring filled clockwise from LED 0 by `fraction` (0..=1); the boundary LED is dimmed
/// proportionally so the level moves smoothly.
pub fn ring_level(fraction: f32, color: Rgb) -> RingFrame {
    let mut r = RingFrame::default();
    let exact = fraction.clamp(0.0, 1.0) * RING_LEDS as f32;
    for (i, px) in r.px.iter_mut().enumerate() {
        let k = (exact - i as f32).clamp(0.0, 1.0);
        *px = color.map(|c| (c as f32 * k).round() as u8);
    }
    r
}

/// A short arc of `width` LEDs centred at `pos` (0..36, may be fractional) — used for
/// "listening"/"processing" spinners.
pub fn ring_arc(pos: f32, width: f32, color: Rgb) -> RingFrame {
    let mut r = RingFrame::default();
    for (i, px) in r.px.iter_mut().enumerate() {
        let mut d = (i as f32 - pos).rem_euclid(RING_LEDS as f32);
        if d > RING_LEDS as f32 / 2.0 {
            d = RING_LEDS as f32 - d;
        }
        let k = (1.0 - d / (width / 2.0)).clamp(0.0, 1.0);
        *px = color.map(|c| (c as f32 * k).round() as u8);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_matches_stock_capture() {
        // Captured from the stock firmware at 19:21.
        let want = [
            ".....................",
            ".....................",
            "..##.####...####...##",
            "...#.#..#......#....#",
            "...#.#..#.#....#....#",
            "...#.####...####....#",
            "...#....#.#.#.......#",
            "...#....#...#.......#",
            "...#.####...####....#",
            ".....................",
            ".....................",
            ".....................",
        ];
        let f = clock(19, 21, true, 255);
        assert_eq!(clock(3, 0, true, 255).get(0, 2), 255, "leading zero");
        assert_eq!(
            [hour12(0), hour12(9), hour12(12), hour12(13), hour12(23)],
            [12, 9, 12, 1, 11]
        );
        assert_eq!(countdown(61_001, 255), digits_pair(1, 2, true, 255));
        let got: Vec<String> = (0..12)
            .map(|y| {
                (0..21)
                    .map(|x| if f.get(x, y) > 0 { '#' } else { '.' })
                    .collect()
            })
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn ring_level_bounds() {
        assert!(ring_level(0.0, [255, 255, 255])
            .px
            .iter()
            .all(|p| *p == [0, 0, 0]));
        assert!(ring_level(1.0, [255, 255, 255])
            .px
            .iter()
            .all(|p| *p == [255, 255, 255]));
        let half = ring_level(0.5, [200, 0, 0]);
        assert_eq!(half.px[17], [200, 0, 0]);
        assert_eq!(half.px[18], [0, 0, 0]);
    }

    #[test]
    fn volume_screen_draws_bar() {
        let f = volume_screen(100, false, 255);
        assert!((0..21).all(|x| f.get(x, 11) == 255));
    }
}
