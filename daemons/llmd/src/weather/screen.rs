//! maind owns brightness, DND, volume and alarm overlays. A separate connection
//! per appearance keeps lease RPCs off the voice loop and drops ownership on exit.

use super::Scene;
use ls_hal::{
    frame::{ScreenFrame, SCREEN_H, SCREEN_W},
    gfx,
};
use ls_ipc::{services, socket_path, Client, RpcError};
use serde_json::json;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

const SCROLL_MS: u64 = 200;
const ENTRY_MS: u64 = 100;

#[derive(Default)]
pub(super) struct Screen {
    sender: Option<SyncSender<(Scene, ScreenFrame)>>,
    last: Option<(Scene, u64)>,
}

impl Screen {
    pub fn clear(&mut self) {
        self.sender = None;
        self.last = None;
    }

    pub fn show(&mut self, scene: Scene, elapsed_ms: u64) {
        // Even a still picture doubles as a heartbeat for the short lease.
        let step = match scene {
            Scene::Rain | Scene::Snow | Scene::Wind | Scene::Thunder | Scene::Precipitation => 120,
            Scene::Temperature(_) | Scene::Tenths(_) | Scene::Humidity(_) => 500,
            _ => 240,
        };
        let phase = elapsed_ms.saturating_sub(SCROLL_MS) / step;
        if self.last == Some((scene, phase)) {
            return;
        }
        let sender = self.sender.get_or_insert_with(|| {
            let (tx, rx) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                if let Err(e) = draw(rx) {
                    log::warn!("weather display: {e}");
                }
            });
            tx
        });
        match sender.try_send((scene, frame(scene, phase))) {
            Err(TrySendError::Full(_)) => return,
            Err(TrySendError::Disconnected(_)) => self.sender = None,
            Ok(()) => {}
        }
        self.last = Some((scene, phase));
    }
}

fn draw(rx: Receiver<(Scene, ScreenFrame)>) -> Result<(), RpcError> {
    let Ok((mut scene, mut frame)) = rx.recv() else {
        return Ok(());
    };
    let client = Client::connect(socket_path(services::MAIND), |_| {}, || {})
        .map_err(|e| RpcError::new(ls_ipc::codes::DISCONNECTED, e.to_string()))?;
    let timeout = Duration::from_millis(200);
    let grant = client.call(
        "display.acquire",
        json!({"app":"llmd.weather","ttl_ms":1500}),
        timeout,
    )?;
    let lease = &grant["lease"];
    let mut renewed = Instant::now();
    let mut previous = None;
    let mut shown = ScreenFrame::default();
    let mut from = None;
    let mut started = Instant::now();
    let mut confirmed = false;
    loop {
        if renewed.elapsed() >= Duration::from_millis(650) {
            client.call(
                "display.renew",
                json!({"lease":lease,"ttl_ms":1500}),
                timeout,
            )?;
            renewed = Instant::now();
        }
        let tick = Instant::now();
        if previous != Some(scene) {
            // If interrupted mid-scroll, continue from the last visible pixels.
            from = previous.map(|_| shown.clone());
            started = tick;
            confirmed = false;
            previous = Some(scene);
        }
        let elapsed = tick.duration_since(started).as_millis() as u64;
        let duration = if from.is_some() { SCROLL_MS } else { ENTRY_MS };
        shown = transition(from.as_ref(), &frame, elapsed);
        let params = json!({"lease":lease,"pixels":shown.px.as_slice()});
        if elapsed >= duration && !confirmed {
            client.call("display.show", params, timeout)?;
            log::info!("weather: maind accepted {scene:?}");
            confirmed = true;
        } else {
            client.notify("display.show", params)?;
        }
        let wait = if elapsed < duration {
            Duration::from_millis(20).saturating_sub(tick.elapsed())
        } else {
            Duration::from_secs(1)
        };
        match rx.recv_timeout(wait) {
            Ok(next) => (scene, frame) = next,
            Err(mpsc::RecvTimeoutError::Timeout) if elapsed < duration => continue,
            Err(_) => break,
        }
    }
    client.notify("display.release", json!({"lease":lease}))
}

// Scroll a strip consisting of the old frame, a blank row and the new frame.
// Fractional row positions use LED brightness, keeping the two numbers apart.
fn transition(from: Option<&ScreenFrame>, to: &ScreenFrame, elapsed: u64) -> ScreenFrame {
    let mut out = ScreenFrame::default();
    let Some(from) = from else {
        let alpha = 0.2 + 0.8 * elapsed.min(ENTRY_MS) as f32 / ENTRY_MS as f32;
        for (dest, src) in out.px.iter_mut().zip(to.px.iter()) {
            *dest = (f32::from(*src) * alpha).round() as u8;
        }
        return out;
    };
    if elapsed >= SCROLL_MS {
        return to.clone();
    }
    let t = elapsed as f32 / SCROLL_MS as f32;
    let offset = (SCREEN_H + 1) as f32 * t * t * (3.0 - 2.0 * t);
    let frac = offset.fract();
    for y in 0..SCREEN_H {
        for x in 0..SCREEN_W {
            let pixel = |row| match row {
                0..SCREEN_H => from.get(x, row),
                SCREEN_H => 0,
                _ => to.get(x, row - SCREEN_H - 1),
            };
            let row = y + offset as usize;
            let a = f32::from(pixel(row));
            let b = f32::from(pixel(row + 1));
            out.set(x as i32, y as i32, (a + frac * (b - a)).round() as u8);
        }
    }
    out
}

fn stamp(f: &mut ScreenFrame, x: i32, y: i32, rows: &[&str]) {
    for (dy, row) in rows.iter().enumerate() {
        for (dx, pixel) in row.bytes().enumerate() {
            if pixel == b'#' {
                f.set(x + dx as i32, y + dy as i32, 255);
            }
        }
    }
}

const CLOUD: &[&str] = &[
    "......####.....",
    ".....#....#....",
    "..###......#...",
    ".#..........##.",
    "#.............#",
    "#.............#",
    ".#...........#.",
    "..###########..",
];

pub(super) fn frame(scene: Scene, phase: u64) -> ScreenFrame {
    let mut f = ScreenFrame::default();
    let t = phase as i32;
    let drift = [0, 1, 1, 0, -1, -1][phase as usize % 6];
    match scene {
        Scene::Tenths(n) => {
            // Three-column digits leave room for the sign, point and degree
            // even for "−52.5°" on a 21-column screen.
            const DIGITS: [[u8; 7]; 10] = [
                [7, 5, 5, 5, 5, 5, 7],
                [2, 6, 2, 2, 2, 2, 7],
                [7, 1, 1, 7, 4, 4, 7],
                [7, 1, 1, 7, 1, 1, 7],
                [5, 5, 5, 7, 1, 1, 1],
                [7, 4, 4, 7, 1, 1, 7],
                [7, 4, 4, 7, 5, 5, 7],
                [7, 1, 1, 2, 2, 2, 2],
                [7, 5, 5, 7, 5, 5, 7],
                [7, 5, 5, 7, 1, 1, 7],
            ];
            let v = n.unsigned_abs() as usize;
            let left = if v >= 100 { 0 } else { 2 };
            stamp(
                &mut f,
                left,
                4,
                if n > 0 {
                    &[".#.", "###", ".#."]
                } else {
                    &["...", "###", "..."]
                },
            );
            let start = 8 - left;
            for (x, d) in [
                (start - 4, v / 100),
                (start, v / 10 % 10),
                (start + 6, v % 10),
            ] {
                if x < start && d == 0 {
                    continue;
                }
                for (y, row) in DIGITS[d].iter().enumerate() {
                    for dx in 0..3 {
                        if row & (4 >> dx) != 0 {
                            f.set(x + dx, 2 + y as i32, 255);
                        }
                    }
                }
            }
            f.set(start + 4, 8, 255);
            stamp(&mut f, start + 10, 1, &[".#.", "#.#", ".#."]);
        }
        Scene::Temperature(n) => {
            let digits = n.abs().to_string();
            let sign = if n == 0 { 0 } else { 6 };
            let width = gfx::text_width(&digits);
            let x = (21 - sign - width - 4) / 2;
            if n != 0 {
                for i in 0..5 {
                    f.set(x + i, 5, 255);
                    if n > 0 {
                        f.set(x + 2, 3 + i, 255);
                    }
                }
            }
            gfx::draw_text(&mut f, x + sign, 2, &digits, 255);
            stamp(&mut f, x + sign + width + 1, 1, &[".#.", "#.#", ".#."]);
        }
        Scene::Humidity(percent) => {
            // 100% uses exactly 21 columns including the gap before the sign.
            let digits = percent.to_string();
            let width = gfx::text_width(&digits);
            let left = (SCREEN_W as i32 - width - 7) / 2;
            gfx::draw_text(&mut f, left, 2, &digits, 255);
            stamp(
                &mut f,
                left + width + 2,
                2,
                &[
                    "##..#", "##..#", "...#.", "..#..", ".#...", "#..##", "#..##",
                ],
            );
        }
        Scene::Cloud => stamp(&mut f, 3 + drift, 2, CLOUD),
        Scene::Precipitation => {
            // An umbrella does not imply a particular type of precipitation.
            stamp(
                &mut f,
                3,
                2,
                &[
                    ".......#.......",
                    "....#######....",
                    "..##...#...##..",
                    ".#....#.#....#.",
                    "#....#...#....#",
                    "#####.###.#####",
                    ".......#.......",
                    ".......#.......",
                    "....#..#.......",
                    ".....##........",
                ],
            );
            for (i, x) in [2, 6, 14, 18].into_iter().enumerate() {
                f.set(x, (t + i as i32 * 2) % 3, 190);
            }
        }
        Scene::PartlyCloudy => {
            stamp(
                &mut f,
                10,
                0,
                &[
                    "....#...",
                    ".#.....#",
                    "...###..",
                    "..#...#.",
                    "......#.",
                    ".......##",
                ],
            );
            stamp(&mut f, 2 + drift, 4, CLOUD);
        }
        Scene::Rain | Scene::Snow | Scene::Thunder => {
            stamp(&mut f, 3, 0, CLOUD);
            if scene == Scene::Thunder {
                if t % 6 < 4 {
                    stamp(&mut f, 8, 7, &["...##", "..##.", "#####", "..##.", ".##.."]);
                }
            } else {
                for i in 0..4 {
                    let y = (t + 2 * i) % 4;
                    let x = 6
                        + 3 * i
                        + if scene == Scene::Rain {
                            -y / 2
                        } else {
                            (t + i) % 2
                        };
                    f.set(x, 8 + y, 255);
                    if scene == Scene::Snow {
                        f.set(x - 1, 8 + y, 100);
                        f.set(x + 1, 8 + y, 100);
                    }
                }
            }
        }
        Scene::Sun => {
            stamp(
                &mut f,
                7,
                3,
                &[
                    "..###..", ".#...#.", "#.....#", "#.....#", ".#...#.", "..###..",
                ],
            );
            for (x, y) in [
                (10i32, 1),
                (10, 10),
                (5, 2),
                (15, 2),
                (5, 9),
                (15, 9),
                (5, 5),
                (15, 5),
            ] {
                f.set(x, y, 255);
                if t % 2 == 0 {
                    f.set(x + (x - 10).signum(), y + (y - 5i32).signum(), 255);
                }
            }
        }
        Scene::Fog => {
            for y in [2, 5, 8] {
                for x in 3..18 {
                    if !(9..12).contains(&(x + drift + y % 3)) {
                        f.set(x + drift * (y % 2), y, 220);
                    }
                }
            }
        }
        Scene::Wind => {
            stamp(
                &mut f,
                2 + t % 3,
                1,
                &[
                    "........###.....",
                    ".......#...#....",
                    "...........#....",
                    "..#########.....",
                    ".............##.",
                    "...............#",
                    "###############.",
                    "................",
                    "....######......",
                    "..........#.....",
                    "........##......",
                ],
            );
        }
    }
    f
}

#[cfg(test)]
mod tests {
    use super::{frame, transition, Scene::*, ENTRY_MS, SCROLL_MS};

    #[test]
    fn scroll_keeps_digits_separate_and_settles_on_the_exact_frame() {
        let a = frame(Temperature(17), 0);
        let b = frame(Tenths(-525), 0);
        assert_eq!(transition(None, &a, ENTRY_MS), a);
        assert_eq!(transition(Some(&a), &b, 0), a);
        let mut frames = Vec::new();
        for at in (20..SCROLL_MS).step_by(20) {
            let f = transition(Some(&a), &b, at);
            assert!(!f.is_blank());
            assert!(!frames.contains(&f));
            frames.push(f);
        }
        let middle = transition(Some(&a), &b, SCROLL_MS / 2);
        // Midway the top is the previous value, the bottom the new one.
        for x in 0..21 {
            assert_eq!(
                middle.get(x, 0),
                ((u16::from(a.get(x, 6)) + u16::from(a.get(x, 7))).div_ceil(2)) as u8
            );
            assert_eq!(
                middle.get(x, 11),
                ((u16::from(b.get(x, 4)) + u16::from(b.get(x, 5))).div_ceil(2)) as u8
            );
        }
        assert_eq!(transition(Some(&a), &b, SCROLL_MS), b);
    }

    #[test]
    fn fractional_temperatures_fit_with_sign_decimal_point_and_degree() {
        for value in [224, 525, 45, 5, 999] {
            let positive = frame(Tenths(value), 0);
            let negative = frame(Tenths(-value), 0);
            let left = if value >= 100 { 0 } else { 2 };
            assert_ne!(positive, negative);
            assert_eq!(negative.get(left, 5), 255);
            for f in [&positive, &negative] {
                assert_eq!(f.get(12 - left, 8), 255);
                assert_eq!(f.get(12 - left, 9), 0);
                assert_eq!(f.get(11 - left, 10), 0);
            }
            assert_eq!(negative.get(20 - left, 2), 255);
        }
    }

    #[test]
    fn humidity_has_a_visible_percent_sign_from_zero_to_one_hundred() {
        let mut frames = Vec::new();
        for value in 0..=100 {
            let f = frame(Humidity(value), 0);
            assert!(!frames.contains(&f));
            assert_eq!(f, frame(Humidity(value), 2));
            let right = match value {
                0..=9 => 15,
                10..=99 => 17,
                _ => 20,
            };
            for (x, y) in [
                (right - 4, 2),
                (right, 2),
                (right - 2, 5),
                (right - 4, 8),
                (right, 8),
            ] {
                assert_eq!(f.get(x, y), 255, "{value}%");
            }
            frames.push(f);
        }
    }

    #[test]
    fn icons_are_distinct_and_animated() {
        let mut stills = vec![];
        for scene in [
            Temperature(-28),
            Temperature(28),
            Temperature(0),
            Cloud,
            PartlyCloudy,
            Rain,
            Snow,
            Precipitation,
            Thunder,
            Fog,
            Wind,
            Sun,
        ] {
            let first = frame(scene, 0);
            assert!(!first.is_blank());
            assert!(!stills.contains(&first));
            if !matches!(scene, Temperature(_)) {
                assert!((1..6).any(|p| frame(scene, p) != first), "{scene:?}");
            }
            stills.push(first);
        }
    }
}
