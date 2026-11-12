//! `ambilightd` — rear decorative light of Orion (`/dev/fb0`, 12 zones).
//!
//! API (`ambilightd.sock`): `ambient.get`, `ambient.set {on?, color?: [r,g,b,w], brightness?: 0..1,
//! effect?: static|breathe|rainbow|candle, transition_ms?}`, `ambient.toggle`,
//! `ambient.next_effect`, `ambient.dnd {on}`. Event: `ambient.changed`. The ambient button is
//! read by `maind`, which calls `ambient.toggle` / `ambient.next_effect`; `maind` also sends
//! "do not disturb" (`ambient.dnd`): the light goes dark, the saved state is kept.
//!
//! Usage: `ambilightd [--config ambilightd.json]`.

mod effects;

use effects::{Effect, Renderer, State};
use ls_hal::frame::{AmbientFormat, AmbientFrame, ColorOrder};
use ls_hal::sink::{self, FrameSink};
use ls_hal::{HwMode, OutputPolicy};
use ls_ipc::{params, services, socket_path, RpcError, RpcResult, Server, ServerMsg};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    mode: HwMode,
    outputs: OutputPolicy,
    /// Layout of the 48-bpp pixels; `unknown` refuses hardware writes (docs/hardware.md).
    format: AmbientFormat,
    order: ColorOrder,
    sim_mirror_dir: Option<String>,
    /// Where the last state is saved (survives restarts); `None` = not persisted.
    state_file: Option<String>,
    fps: u32,
    initial: State,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mode: HwMode::Sim,
            outputs: OutputPolicy::default(),
            format: AmbientFormat::Unknown,
            order: ColorOrder::Rgb,
            sim_mirror_dir: None,
            state_file: None,
            fps: 30,
            initial: State::default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct SetParams {
    on: Option<bool>,
    color: Option<[u8; 4]>,
    brightness: Option<f32>,
    effect: Option<Effect>,
    transition_ms: Option<u64>,
}

struct Daemon {
    cfg: Config,
    api: Server,
    renderer: Renderer,
    sink: Box<dyn FrameSink>,
    last: Option<Vec<u8>>,
    out: ls_hal::sink::Delivery<Vec<u8>>,
    saver: ls_ipc::Saver,
    /// "Do not disturb" from maind: output dark, state untouched.
    dark: bool,
}

impl Daemon {
    fn changed(&mut self) {
        let st = self.renderer.target().clone();
        self.api.emit("ambient.changed", json!(st));
        self.saver.mark(Instant::now(), Duration::ZERO);
    }

    /// Writes the state file when changed; failures are retried.
    fn persist(&mut self, now: Instant) {
        let Some(p) = self.cfg.state_file.clone() else {
            return;
        };
        let st = serde_json::to_vec(self.renderer.target()).unwrap();
        self.saver.poll(now, &format!("state file {p}"), || {
            ls_ipc::write_atomic(&p, &st)
        });
    }

    fn handle(&mut self, method: &str, p: &Value) -> RpcResult {
        let now = Instant::now();
        match method {
            "ambient.get" => Ok(json!(self.renderer.target())),
            "ambient.set" => {
                let p: SetParams = params(p)?;
                let mut st = self.renderer.target().clone();
                if let Some(v) = p.on {
                    st.on = v;
                }
                if let Some(c) = p.color {
                    st.color = c;
                    st.on = p.on.unwrap_or(true);
                }
                if let Some(b) = p.brightness {
                    if !(0.0..=1.0).contains(&b) {
                        return Err(RpcError::bad_params("brightness must be 0..1"));
                    }
                    st.brightness = b;
                }
                if let Some(e) = p.effect {
                    st.effect = e;
                }
                self.renderer.set(
                    now,
                    st,
                    Duration::from_millis(p.transition_ms.unwrap_or(400)),
                );
                self.changed();
                Ok(json!(self.renderer.target()))
            }
            "ambient.toggle" => {
                let mut st = self.renderer.target().clone();
                st.on = !st.on;
                self.renderer.set(now, st, Duration::from_millis(400));
                self.changed();
                Ok(json!(self.renderer.target()))
            }
            "ambient.next_effect" => {
                let mut st = self.renderer.target().clone();
                st.effect = st.effect.next();
                st.on = true;
                self.renderer.set(now, st, Duration::from_millis(400));
                self.changed();
                Ok(json!(self.renderer.target()))
            }
            "ambient.dnd" => {
                #[derive(Deserialize)]
                struct P {
                    on: bool,
                }
                let p: P = params(p)?;
                if p.on != self.dark {
                    log::info!("do not disturb {}", if p.on { "on" } else { "off" });
                    self.dark = p.on;
                }
                Ok(json!({ "dark": self.dark }))
            }
            "ambient.frame" => Ok(json!(self
                .last
                .as_ref()
                .map(|b| b.iter().map(|x| *x as u32).collect::<Vec<_>>()))),
            _ => Err(RpcError::no_method(method)),
        }
    }

    fn render(&mut self, now: Instant) {
        let frame = if self.dark {
            AmbientFrame::default()
        } else {
            self.renderer.frame(now)
        };
        let bytes = match frame.encode(self.cfg.format, self.cfg.order) {
            Some(b) => b,
            // Unknown format: keep the logic running, show the frame in the simulator form.
            None => frame.encode(AmbientFormat::AbRgb8, self.cfg.order).unwrap(),
        };
        let sink = &mut self.sink;
        self.out.deliver(&bytes, now, "ambient", || {
            ls_hal::sink::write_frame(sink.as_mut(), &bytes)
        });
        self.last = Some(bytes);
    }
}

fn main() {
    ls_ipc::init_logging("ambilightd");
    let args: Vec<String> = std::env::args().collect();
    let cfg: Config = match args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
    {
        Some(p) => match std::fs::read_to_string(p)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ambilightd: {p}: {e}");
                std::process::exit(2);
            }
        },
        None => Config::default(),
    };
    let device = cfg.mode == HwMode::Device;
    let mut hw = device && cfg.outputs.ambient;
    if hw && cfg.format == AmbientFormat::Unknown {
        log::error!("ambient output enabled but format is unknown; staying on the simulator");
        hw = false;
    }
    let fb = sink::find_fb(sink::FB_NAME_AMBIENT).unwrap_or_else(|| PathBuf::from("/dev/fb0"));
    let mirror = cfg
        .sim_mirror_dir
        .as_ref()
        .map(|d| PathBuf::from(d).join("ambient.bin"));
    let sink = sink::select(hw, &fb, 72, "ambient", mirror);

    let initial = cfg
        .state_file
        .as_ref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| cfg.initial.clone());

    let (tx, rx) = mpsc::channel();
    let api = match Server::bind(socket_path(services::AMBILIGHTD), tx, |m| m) {
        Ok(s) => s,
        Err(e) => {
            log::error!("bind: {e}");
            std::process::exit(1);
        }
    };
    let now = Instant::now();
    let frame_period = Duration::from_millis(1000 / cfg.fps.clamp(1, 60) as u64);
    let mut d = Daemon {
        renderer: Renderer::new(now, initial),
        sink,
        last: None,
        out: Default::default(),
        saver: Default::default(),
        dark: false,
        api,
        cfg,
    };
    log::info!("ambilightd ready on {}", d.api.path().display());
    loop {
        let timeout = if d.renderer.animating(Instant::now()) {
            frame_period
        } else {
            Duration::from_millis(500)
        };
        match rx.recv_timeout(timeout) {
            Ok(ServerMsg::Request { client, req }) => {
                let r = d.handle(&req.method, &req.params);
                d.api.reply(client, req.id, r);
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        d.render(Instant::now());
        d.persist(Instant::now());
    }
}
