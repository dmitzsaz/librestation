//! maind owns brightness, DND, volume and alarm overlays. A separate connection
//! per appearance keeps lease RPCs off the voice loop and drops ownership on exit.

use super::Scene;
use ls_hal::{frame::ScreenFrame, gfx};
use ls_ipc::{services, socket_path, Client, RpcError};
use serde_json::json;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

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
            Scene::Rain | Scene::Snow | Scene::Wind | Scene::Thunder => 120,
            Scene::Temperature(_) => 500,
            _ => 240,
        };
        let phase = elapsed_ms / step;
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
    loop {
        if renewed.elapsed() >= Duration::from_millis(650) {
            client.call(
                "display.renew",
                json!({"lease":lease,"ttl_ms":1500}),
                timeout,
            )?;
            renewed = Instant::now();
        }
        let params = json!({"lease":lease,"pixels":frame.px.as_slice()});
        if previous != Some(scene) {
            client.call("display.show", params, timeout)?;
            log::info!("weather: maind accepted {scene:?}");
            previous = Some(scene);
        } else {
            client.notify("display.show", params)?;
        }
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(next) => (scene, frame) = next,
            Err(_) => break,
        }
    }
    client.notify("display.release", json!({"lease":lease}))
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
        Scene::Cloud => stamp(&mut f, 3 + drift, 2, CLOUD),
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
    use super::{frame, Scene::*};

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
