//! `ambilightd` — rear light of Orion (RGB framebuffer and two white LEDs per zone).
//!
//! API (`ambilightd.sock`): `ambient.get`, `ambient.set {on?, color?: [r,g,b,w], brightness?: 0..1,
//! effect?: static|breathe|rainbow|candle, transition_ms?}`, `ambient.toggle`,
//! `ambient.next_effect`, `ambient.dnd {on}`. Event: `ambient.changed`. The ambient button is
//! read by `maind`, which calls `ambient.toggle` / `ambient.next_effect`; `maind` also sends
//! "do not disturb" (`ambient.dnd`): the light goes dark, the saved state is kept.
//!
//! Usage: `ambilightd [--config ambilightd.json]`.

mod effects;
mod white;

use effects::{Effect, Renderer, State};
use ls_hal::frame::{AmbientFormat, AmbientFrame, ColorOrder};
use ls_hal::sink::{self, FrameSink};
use ls_hal::{HwMode, OutputPolicy};
use ls_ipc::{params, services, socket_path, RpcError, RpcResult, Server, ServerMsg};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Keep a restored light dark until maind sends its initial ambient.dnd.
    wait_for_dnd: bool,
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
            wait_for_dnd: false,
            fps: 30,
            initial: State::default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetParams {
    on: Option<bool>,
    color: Option<[u8; 4]>,
    brightness: Option<f32>,
    effect: Option<Effect>,
    transition_ms: Option<u64>,
}

impl SetParams {
    fn apply(&self, current: &State) -> Result<State, RpcError> {
        if self.on.is_none()
            && self.color.is_none()
            && self.brightness.is_none()
            && self.effect.is_none()
        {
            return Err(RpcError::bad_params(
                "specify on, color, brightness or effect",
            ));
        }
        if self.transition_ms.is_some_and(|ms| ms > 60_000) {
            return Err(RpcError::bad_params("transition_ms must be 0..60000"));
        }
        let mut st = current.clone();
        st.on = self.on.unwrap_or(true);
        if let Some(e) = self.effect {
            st.effect = e;
        } else if self.color.is_some() && st.effect == Effect::Rainbow {
            // Rainbow generates its own colors, so a requested color would be ignored.
            st.effect = Effect::Static;
        }
        if let Some(c) = self.color {
            if c == [0; 4] {
                st.on = false;
            } else {
                st.color = c;
            }
        }
        if let Some(b) = self.brightness {
            if !(0.0..=1.0).contains(&b) {
                return Err(RpcError::bad_params("brightness must be 0..1"));
            }
            if b == 0.0 {
                // Power off without losing the last useful level for a button press.
                st.on = false;
            } else {
                st.brightness = b;
            }
        }
        Ok(st)
    }
}

struct Daemon {
    cfg: Config,
    api: Server,
    renderer: Renderer,
    sink: Box<dyn FrameSink>,
    hardware: bool,
    white: Option<white::WhiteLeds>,
    last: Option<Vec<u8>>,
    out: ls_hal::sink::Delivery<Vec<u8>>,
    saver: ls_ipc::Saver,
    /// "Do not disturb" from maind: output dark, state untouched.
    dark: bool,
}

impl Daemon {
    fn status(&self) -> Value {
        let mut state = json!(self.renderer.target());
        state["dnd"] = json!(self.dark);
        state["native_white"] = json!(self.white.is_some());
        state["output"] = json!(if !self.hardware {
            "sim"
        } else if self.out.shown().is_none() || self.white.as_ref().is_some_and(|w| !w.ready()) {
            "error"
        } else {
            "device"
        });
        state
    }

    fn change(&mut self, p: SetParams) -> RpcResult {
        let st = p.apply(self.renderer.target())?;
        let now = Instant::now();
        self.renderer.set(
            now,
            st,
            Duration::from_millis(p.transition_ms.unwrap_or(400)),
        );
        self.render(now);
        self.saver.mark(now, Duration::ZERO);
        let status = self.status();
        self.api.emit("ambient.changed", status.clone());
        Ok(status)
    }

    /// Writes the state file when changed; failures are retried.
    fn persist(&mut self, now: Instant) {
        let Some(p) = self.cfg.state_file.as_ref() else {
            return;
        };
        if !self.saver.pending() {
            return;
        }
        self.saver.poll(now, &format!("state file {p}"), || {
            ls_ipc::write_atomic(p, &serde_json::to_vec(self.renderer.target()).unwrap())
        });
    }

    fn handle(&mut self, method: &str, p: &Value) -> RpcResult {
        match method {
            "ambient.get" => Ok(self.status()),
            "ambient.set" => self.change(params(p)?),
            "ambient.toggle" => self.change(SetParams {
                on: Some(!self.renderer.target().on),
                ..Default::default()
            }),
            "ambient.next_effect" => self.change(SetParams {
                effect: Some(self.renderer.target().effect.next()),
                ..Default::default()
            }),
            "ambient.dnd" => {
                #[derive(Deserialize)]
                struct P {
                    on: bool,
                }
                let p: P = params(p)?;
                if p.on != self.dark {
                    log::info!("do not disturb {}", if p.on { "on" } else { "off" });
                    self.dark = p.on;
                    self.render(Instant::now());
                    self.api.emit("ambient.changed", self.status());
                }
                Ok(json!({ "dark": self.dark }))
            }
            "ambient.frame" => Ok(json!(self.last)),
            _ => Err(RpcError::no_method(method)),
        }
    }

    fn render(&mut self, now: Instant) {
        let frame = if self.dark {
            AmbientFrame::default()
        } else {
            self.renderer.frame(now)
        };
        // The IPC preview remains 72 bytes of RGB, including the contribution from W.
        let preview = match frame.encode(self.cfg.format, self.cfg.order) {
            Some(b) => b,
            // Unknown format: keep the logic running, show the frame in the simulator form.
            None => frame.encode(AmbientFormat::AbRgb8, self.cfg.order).unwrap(),
        };
        let rgb = self.white.as_mut().map(|white| {
            let (rgb, pairs) = frame.encode_orion_rgbw(self.cfg.order);
            white.write(pairs, now);
            rgb
        });
        let bytes = rgb.as_ref().unwrap_or(&preview);
        let sink = &mut self.sink;
        self.out.deliver(bytes, now, "ambient", || {
            ls_hal::sink::write_frame(sink.as_mut(), bytes)
        });
        if self.last.as_ref() != Some(&preview) {
            self.last = Some(preview);
            self.api.emit_with("ambient.frame", || json!(self.last));
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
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
    let fb = sink::find_fb(sink::FB_NAME_AMBIENT);
    if hw && fb.is_none() {
        log::error!("no ambilight framebuffer found; staying on the simulator");
        hw = false;
    }
    let mirror = cfg
        .sim_mirror_dir
        .as_ref()
        .map(|d| PathBuf::from(d).join("ambient.bin"));
    let sink = sink::select(hw, &fb.unwrap_or_default(), 72, "ambient", mirror);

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
    // Let the main loop turn off the LEDs on a supervised stop or upgrade.
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let white = white::WhiteLeds::detect(hw, cfg.format, Path::new("/sys/class/leds"));
    let now = Instant::now();
    let frame_period = Duration::from_millis(1000 / cfg.fps.clamp(1, 60) as u64);
    let mut d = Daemon {
        renderer: Renderer::new(now, initial),
        sink,
        hardware: hw,
        white,
        last: None,
        out: Default::default(),
        saver: Default::default(),
        dark: hw && cfg.wait_for_dnd,
        api,
        cfg,
    };
    d.render(now);
    log::info!("ambilightd ready on {}", d.api.path().display());
    while !STOP.load(Ordering::Relaxed) {
        let timeout = if !d.dark && d.renderer.animating(Instant::now()) {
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
    if hw {
        d.dark = true;
        d.render(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(st: &State, changes: Value) -> Result<State, RpcError> {
        params::<SetParams>(&changes)?.apply(st)
    }

    #[test]
    fn deployed_first_press_matches_orion_and_zero_preserves_the_next_press() {
        let cfg: Config =
            serde_json::from_str(include_str!("../../../deploy/config/ambilightd.json")).unwrap();
        assert_eq!(cfg.mode, HwMode::Device);
        assert!(cfg.outputs.ambient && cfg.wait_for_dnd && !cfg.initial.on);
        let on = update(&cfg.initial, json!({"on": true})).unwrap();
        let frame = effects::render_state(&on, 0.0)
            .encode(cfg.format, cfg.order)
            .unwrap();
        assert_eq!(frame, [255, 1, 1, 0, 89, 0].repeat(12));
        let dimmed = update(&on, json!({"brightness": 0.3, "effect":"breathe"})).unwrap();
        for change in [
            json!({"on":false}),
            json!({"brightness":0}),
            json!({"color":[0,0,0,0]}),
        ] {
            let off = update(&dimmed, change).unwrap();
            assert!(!off.on);
            assert_eq!(update(&off, json!({"on":true})).unwrap(), dimmed);
        }
        assert_eq!(Config::default().mode, HwMode::Sim);
        assert!(!Config::default().outputs.ambient);
    }

    #[test]
    fn color_overrides_rainbow_and_explicit_off_wins() {
        let rainbow = update(&State::default(), json!({"effect":"rainbow"})).unwrap();
        assert!(rainbow.on);
        let red = update(&rainbow, json!({"color":[255,0,0,0]})).unwrap();
        assert_eq!(red.effect, Effect::Static);
        assert_eq!(red.color, [255, 0, 0, 0]);
        let off = update(
            &red,
            json!({"on":false, "brightness":0.5, "effect":"candle"}),
        )
        .unwrap();
        assert!(!off.on);
        assert_eq!(off.effect, Effect::Candle);
        assert_eq!(off.brightness, 0.5);
    }

    #[test]
    fn invalid_commands_are_rejected() {
        for p in [
            json!({}),
            json!({"on":true,"brightness":1.1}),
            json!({"effect":"unknown"}),
            json!({"color":[0,0,999,0]}),
            json!({"on":true,"dnd":false}),
            json!({"on":true, "transition_ms":u64::MAX}),
        ] {
            assert_eq!(
                update(&State::default(), p).unwrap_err().code,
                RpcError::BAD_PARAMS
            );
        }
    }
}
