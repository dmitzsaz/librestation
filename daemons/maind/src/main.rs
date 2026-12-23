//! `maind` — librestation platform daemon for Yandex Station 3 (Orion).
//!
//! Owns the front panel (buttons, slider, mic switch), the global volume, the screen and the
//! ring, the brightness and the voice front-end. API: `docs/api.md`.
//!
//! Usage: `ls-maind [--config maind.json]`; `LS_RUN_DIR` selects the socket directory. The binary
//! is not called `maind` because the stock process is, and stock scripts run `killall -9 maind`.

mod alarm;
mod brightness;
mod chime;
mod config;
mod display;
mod dnd;
mod geo;
mod gestures;
mod music;
mod ring;
mod screen_anim;
mod spectrum;
mod timer;
mod tzdb;
mod voice;
mod volume;

use chime::{Chime, ChimeSource};
use config::Config;
use display::Compositor;
use gestures::{Combo, Gesture, Gestures};
use jiff::Timestamp;
use ls_hal::backlight::{Backlight, SimBacklight, SysfsBacklight};
use ls_hal::frame::{RingFrame, ScreenFrame};
use ls_hal::input::{self as hin, DevKind, RawEvent};
use ls_hal::light::{IioLight, LightSensor, SimLight};
use ls_hal::mixer::{AmixerCli, Mixer, ReadOnlyMixer, SimMixer, MASTER};
use ls_hal::playback::Sink;
use ls_hal::sink::{self, FrameSink};
use ls_hal::{gfx, HwMode};
use ls_ipc::{
    params, services, socket_path, Link, LinkEvent, RpcError, RpcResult, Server, ServerMsg,
};
use ring::{AssistantState, Ring};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

enum Msg {
    Api(ServerMsg),
    Input(RawEvent),
    Media(LinkEvent),
    Ambient(LinkEvent),
    Geo(geo::GeoInfo),
    /// `Master` changed (ALSA ctl event; may be our own write).
    MixerChanged,
}

struct Outputs {
    screen: Box<dyn FrameSink>,
    ring: Box<dyn FrameSink>,
    backlights: Vec<Box<dyn Backlight>>,
}

struct Sim {
    light: SimLight,
}

struct Maind {
    cfg: Config,
    config_path: Option<PathBuf>,
    last_dnd: Option<(bool, Option<bool>, bool)>,
    api: Server,
    volume: volume::Volume,
    compositor: Compositor,
    ring: Ring,
    gestures: Gestures,
    brightness: brightness::AutoBrightness,
    light: Box<dyn LightSensor>,
    out: Outputs,
    sim: Option<Sim>,
    mediad: Link,
    music: music::Music,
    ambilightd: Link,
    mic_muted: bool,
    last_screen: Option<ScreenFrame>,
    last_ring: Option<RingFrame>,
    screen_out: sink::Delivery<ScreenFrame>,
    ring_out: sink::Delivery<RingFrame>,
    last_owner: Option<display::Owner>,
    last_brightness_at: Instant,
    voice_hub: Option<Arc<Mutex<voice::Hub>>>,
    voice_status: Option<Arc<Mutex<voice::VoiceStatus>>>,
    speaker_level: Arc<AtomicI32>,
    /// Volume changed and not saved yet (saved ~2 s after the last change).
    volume_saver: ls_ipc::Saver,
    /// Connection that set a non-idle assistant ring state.
    assistant_owner: Option<u64>,
    conversation_since: Option<Instant>,
    chime: Option<Chime>,
    timers_saver: ls_ipc::Saver,
    /// Startup volume restore failed: retry at this time.
    volume_restore_at: Option<Instant>,
    anim: screen_anim::ScreenAnim,
    geo: Option<geo::GeoInfo>,
    /// POSIX rule in effect and where it came from (`config`, `cache`, `geo`, `none`).
    tz: Option<String>,
    tz_source: &'static str,
    /// Level last shown on screen (where the volume animation starts from).
    shown_level: u8,
    screen_lut: [u8; 256],
    /// When the clock last replaced another screen (for the fade-in).
    clock_since: Option<Instant>,
    dnd: dnd::Dnd,
    timers: timer::Timers,
    alarms: alarm::Alarms,
    /// Touch-ring volume remainder in 1/1000.
    ring_acc: i32,
}

#[derive(serde::Serialize, Deserialize)]
struct SavedVolume {
    level: u8,
    muted: bool,
}

extern "C" {
    fn tzset();
}

/// `out = 255 · (in / 255)^gamma`, keeping 0 → 0, 255 → 255, and any lit pixel lit.
fn gamma_lut(gamma: f32) -> [u8; 256] {
    let g = if gamma > 0.0 { gamma } else { 1.0 };
    std::array::from_fn(|i| {
        let v = (255.0 * (i as f32 / 255.0).powf(g)).round() as u8;
        if i > 0 {
            v.max(1)
        } else {
            0
        }
    })
}

/// IANA name → POSIX rule via the built-in table; anything else is taken as a POSIX rule.
fn posix_tz(zone: &str) -> Option<String> {
    match tzdb::posix(zone) {
        Some(p) => Some(p.to_string()),
        None if zone.contains('/') => None, // unknown IANA name
        None => Some(zone.to_string()),
    }
}

/// Sets `TZ` for `localtime_r`. Called on the main thread only, while no other thread is
/// inside libc environment readers (the geo thread is idle when its result arrives).
fn apply_tz(rule: &str) {
    std::env::set_var("TZ", rule);
    // SAFETY: tzset only re-reads TZ into libc's internal state.
    unsafe { tzset() };
}

/// Local wall-clock (hour, minute, second).
fn local_hms(offset_min: Option<i32>) -> (u32, u32, u32) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if let Some(off) = offset_min {
        let t = (now + off as i64 * 60).rem_euclid(86400);
        return ((t / 3600) as u32, (t / 60 % 60) as u32, (t % 60) as u32);
    }
    // SAFETY: localtime_r fills the caller's struct; time_t from a valid value.
    unsafe {
        let t: libc::time_t = now as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
    }
}

impl Maind {
    fn emit(&self, event: &str, data: Value) {
        self.api.emit(event, data);
    }

    fn volume_changed(&mut self, now: Instant, show: bool) {
        // Any successful change (user, app, external) supersedes a pending startup restore.
        self.volume_restore_at = None;
        let st = self.volume.state();
        let lvl = if st.muted {
            0
        } else {
            (st.level as i32 * self.cfg.voice.speaker_level_max + 50) / 100
        };
        self.speaker_level.store(lvl, Ordering::Relaxed);
        self.emit("volume.changed", json!(st));
        self.volume_saver.mark(now, Duration::from_secs(2));
        if show {
            let until = now + Duration::from_millis(self.cfg.volume.overlay_ms);
            let drawn = if st.muted {
                self.anim.sound_muted(now)
            } else {
                self.anim.volume(now, self.shown_level, st.level)
            };
            if !drawn {
                self.compositor
                    .overlay(gfx::volume_screen(st.level, st.muted, 255), until);
            }
            self.ring.show_volume(until, st.level, st.muted);
        }
        if !st.muted {
            self.shown_level = st.level;
        }
    }

    fn step_volume(&mut self, now: Instant, steps: i32) {
        match self.volume.step(steps * self.cfg.volume.step as i32) {
            Ok(_) => self.volume_changed(now, true),
            Err(e) => log::error!("volume: {e}"),
        }
    }

    /// Touch ring: `positions` × `ring_permille_per_position`, fractions of a percent carried
    /// over to the next movement.
    fn ring_volume(&mut self, now: Instant, positions: i32) {
        self.ring_acc += positions * self.cfg.volume.ring_permille_per_position;
        let pct = self.ring_acc / 10;
        self.ring_acc %= 10;
        if pct != 0 {
            match self.volume.step(pct) {
                Ok(_) => self.volume_changed(now, true),
                Err(e) => log::error!("volume: {e}"),
            }
        }
    }

    fn set_mic_muted(&mut self, now: Instant, muted: bool) {
        if muted == self.mic_muted {
            return;
        }
        self.mic_muted = muted;
        self.ring.set_mic_muted(muted);
        if let Some(h) = &self.voice_hub {
            h.lock().unwrap().set_muted(muted);
        }
        self.ring.flash(
            now + Duration::from_millis(400),
            if muted { ring::COLOR_MUTE } else { [0, 80, 0] },
        );
        self.anim.mic(now, muted);
        self.emit("mic.muted", json!({ "muted": muted }));
        log::info!("microphones {}", if muted { "muted" } else { "on" });
    }

    fn run_action(&mut self, now: Instant, action: &str, gesture: &str) {
        log::info!("action {action} ({gesture})");
        let r = match action.split_once('.') {
            // Notifications, never blocking calls: mediad itself calls maind (volume.set), and a
            // synchronous call each way would stall both loops until the timeout.
            Some(("media", cmd)) => self
                .mediad
                .notify("media.command", json!({ "cmd": cmd, "source": "button" })),
            Some(("ambient", m)) => self.ambilightd.notify(&format!("ambient.{m}"), Value::Null),
            Some(("assistant", what)) => {
                self.emit(&format!("assistant.{what}"), json!({ "source": "button" }));
                Ok(())
            }
            Some(("dnd", what)) => {
                let minute = self.local_minute();
                let change = match what {
                    "toggle" => self.dnd.toggle(minute),
                    "on" => self.dnd.set(minute, Some(true)),
                    "off" => self.dnd.set(minute, Some(false)),
                    _ => return log::warn!("unknown action {action}"),
                };
                self.dnd_changed(now, change, true);
                Ok(())
            }
            Some(("setup", what)) => {
                // Placeholder for onboarding (Wi-Fi over BLE): announce it for whoever handles it.
                self.emit(&format!("setup.{what}"), json!({ "source": "button" }));
                self.ring
                    .flash(now + Duration::from_millis(800), [0, 120, 255]);
                Ok(())
            }
            Some(("timer", "dismiss")) => {
                self.dismiss_timer("button");
                Ok(())
            }
            Some(("timer", "cancel")) => self.cancel_timers(None).map(|_| ()),
            Some(("volume", "up")) => {
                self.step_volume(now, 1);
                Ok(())
            }
            Some(("volume", "down")) => {
                self.step_volume(now, -1);
                Ok(())
            }
            _ if action == "none" => Ok(()),
            _ => Err(RpcError::bad_params(format!("unknown action {action}"))),
        };
        if let Err(e) = r {
            log::warn!("action {action}: {e}");
            self.ring
                .flash(now + Duration::from_millis(300), ring::COLOR_ERROR);
        }
    }

    fn input(&mut self, now: Instant, ev: RawEvent) {
        // Any button (the microphone key included; its switch state is still applied).
        let button_down = ev.ty == hin::EV_KEY && ev.value == 1 && ev.code != hin::BTN_TOUCH;
        let mut gestures = self.gestures.feed(ev, now);
        if button_down && self.ringing_since().is_some() {
            // Silence on the press itself; the whole press (short/long/double/chord, volume
            // autorepeat, until release) is consumed and does nothing else. The microphone
            // switch state is still applied.
            self.dismiss_timer("button");
            self.dismiss_alarms();
            self.gestures.consume_held();
            gestures.retain(|g| matches!(g, Gesture::MicMute(_)));
        }
        for g in gestures {
            self.on_gesture(now, g);
        }
    }

    fn on_gesture(&mut self, now: Instant, g: Gesture) {
        self.emit("input.gesture", json!(format!("{g:?}")));
        let b = self.cfg.buttons.clone();
        match g {
            Gesture::VolumeSteps(n) => self.step_volume(now, n),
            Gesture::Ring(d) => self.ring_volume(now, d),
            Gesture::Short(n) if n == "mute" => self.run_action(now, &b.mute_short, "short"),
            Gesture::Long(n) if n == "mute" => self.run_action(now, &b.mute_long, "long"),
            Gesture::MicMute(m) => self.set_mic_muted(now, m),
            Gesture::Short(n) if n == "action" => self.run_action(now, &b.action_short, "short"),
            Gesture::Long(n) if n == "action" => self.run_action(now, &b.action_long, "long"),
            Gesture::Double(n) if n == "action" => self.run_action(now, &b.action_double, "double"),
            Gesture::Short(n) if n == "ambient" => self.run_action(now, &b.ambient_short, "short"),
            Gesture::Long(n) if n == "ambient" => self.run_action(now, &b.ambient_long, "long"),
            Gesture::Combo(i) => {
                if let Some(c) = b.combos.get(i) {
                    self.run_action(now, &c.action, &format!("combo {}", c.buttons.join("+")));
                }
            }
            other => log::debug!("unhandled gesture {other:?}"),
        }
    }

    fn settings(&self) -> Value {
        json!({"time_format":self.cfg.display.time_format,"dnd_schedule":self.cfg.dnd.schedule})
    }

    fn set_settings(&mut self, now: Instant, p: &Value) -> RpcResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Patch {
            time_format: Option<config::TimeFormat>,
            dnd_schedule: Option<Vec<config::DndWindow>>,
        }
        let patch: Patch = params(p)?;
        let format = patch.time_format.unwrap_or(self.cfg.display.time_format);
        let schedule = patch
            .dnd_schedule
            .as_ref()
            .unwrap_or(&self.cfg.dnd.schedule);
        let valid = |time: &str| {
            time.len() == 5
                && time.as_bytes()[2] == b':'
                && time
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| i == 2 || b.is_ascii_digit())
                && dnd::parse_hhmm(time).is_some()
        };
        if patch.dnd_schedule.is_some()
            && (schedule.len() > 8
                || schedule
                    .iter()
                    .any(|w| !valid(&w.from) || !valid(&w.to) || w.from == w.to))
        {
            return Err(RpcError::bad_params("invalid DND schedule"));
        }
        if *schedule == self.cfg.dnd.schedule && format == self.cfg.display.time_format {
            return Ok(self.settings());
        }
        ls_ipc::save_settings(
            self.config_path.as_deref(),
            &[
                ("display.time_format", json!(format)),
                ("dnd.schedule", json!(schedule)),
            ],
        )?;
        self.cfg.display.time_format = format;
        if *schedule != self.cfg.dnd.schedule {
            let old = self.dnd.on();
            self.dnd = dnd::Dnd::new(schedule);
            self.cfg.dnd.schedule = schedule.clone();
            self.dnd.update(self.local_minute());
            self.last_dnd = None;
            self.dnd_changed(now, (old != self.dnd.on()).then_some(self.dnd.on()), false);
        }
        Ok(self.settings())
    }

    fn handle(&mut self, client: u64, method: &str, p: &Value) -> RpcResult {
        let now = Instant::now();
        match method {
            "settings.get" => Ok(self.settings()),
            "settings.set" => self.set_settings(now, p),
            "volume.get" => Ok(json!(self.volume.state())),
            "volume.set" => {
                #[derive(Deserialize)]
                struct P {
                    level: u8,
                    /// Optional: level and mute applied together (muting keeps `level` for unmute).
                    muted: Option<bool>,
                    #[serde(default = "yes")]
                    show: bool,
                }
                let p: P = params(p)?;
                match p.muted {
                    Some(m) => self.volume.set_state(p.level, m),
                    None => self.volume.set(p.level),
                }
                .map_err(|e| RpcError::new(RpcError::INTERNAL, e))?;
                self.volume_changed(now, p.show);
                Ok(json!(self.volume.state()))
            }
            "volume.step" => {
                #[derive(Deserialize)]
                struct P {
                    steps: i32,
                }
                let p: P = params(p)?;
                self.step_volume(now, p.steps);
                Ok(json!(self.volume.state()))
            }
            "volume.mute" => {
                #[derive(Deserialize)]
                struct P {
                    muted: bool,
                }
                let p: P = params(p)?;
                self.volume
                    .set_muted(p.muted)
                    .map_err(|e| RpcError::new(RpcError::INTERNAL, e))?;
                self.volume_changed(now, true);
                Ok(json!(self.volume.state()))
            }
            "display.acquire" => {
                #[derive(Deserialize)]
                struct P {
                    app: String,
                    #[serde(default)]
                    priority: i32,
                    #[serde(default = "ttl10")]
                    ttl_ms: u64,
                }
                let p: P = params(p)?;
                let ttl = Duration::from_millis(p.ttl_ms);
                let id = self
                    .compositor
                    .acquire(now, client, &p.app, p.priority, ttl);
                // The granted TTL (capped at max_lease): renew before it runs out.
                let granted = ttl.min(self.compositor.max_lease).as_millis() as u64;
                Ok(json!({ "lease": id, "width": 21, "height": 12, "ttl_ms": granted }))
            }
            "display.show" => {
                #[derive(Deserialize)]
                struct P {
                    lease: u64,
                    art: Option<Vec<String>>,
                    pixels: Option<Vec<u8>>,
                }
                let p: P = params(p)?;
                let frame = match (p.art, p.pixels) {
                    (Some(a), _) => display::frame_from_art(&a).map_err(RpcError::bad_params)?,
                    (None, Some(px)) => ScreenFrame::from_bytes(&px)
                        .ok_or_else(|| RpcError::bad_params("pixels: need 252 values"))?,
                    _ => return Err(RpcError::bad_params("art or pixels required")),
                };
                self.compositor
                    .show(now, p.lease, client, frame)
                    .map_err(RpcError::refused)?;
                Ok(Value::Null)
            }
            "display.renew" => {
                #[derive(Deserialize)]
                struct P {
                    lease: u64,
                    #[serde(default = "ttl10")]
                    ttl_ms: u64,
                }
                let p: P = params(p)?;
                self.compositor
                    .renew(now, p.lease, client, Duration::from_millis(p.ttl_ms))
                    .map_err(RpcError::refused)?;
                Ok(Value::Null)
            }
            "display.release" => {
                #[derive(Deserialize)]
                struct P {
                    lease: u64,
                }
                let p: P = params(p)?;
                Ok(json!({ "released": self.compositor.release(p.lease, client) }))
            }
            "display.frame" => Ok(self.frame()),
            "display.get" => Ok(json!({
                "owner": self.compositor.owner(),
                "ascii": self.last_screen.as_ref().map(|f| f.to_ascii()),
                "px": self.last_screen.as_ref().map(|f| f.px.to_vec()),
            })),
            "ring.set_state" => {
                #[derive(Deserialize)]
                struct P {
                    state: AssistantState,
                    #[serde(default = "yes")]
                    conversation: bool,
                }
                let p: P = params(p)?;
                self.ring.set_assistant(now, p.state);
                if matches!(p.state, AssistantState::Idle | AssistantState::Error)
                    || !p.conversation
                {
                    self.conversation_since = None;
                } else if self.assistant_owner != Some(client) || self.conversation_since.is_none()
                {
                    self.conversation_since = Some(now);
                }
                // The state belongs to the connection that set it (the latest one wins) and is
                // cleared when it disconnects, so a crashed assistant cannot leave the ring busy.
                self.assistant_owner = (p.state != AssistantState::Idle).then_some(client);
                self.emit("ring.state", json!({ "state": p.state }));
                Ok(Value::Null)
            }
            "ring.flash" => {
                #[derive(Deserialize)]
                struct P {
                    color: [u8; 3],
                    #[serde(default = "ms300")]
                    ms: u64,
                }
                let p: P = params(p)?;
                self.ring
                    .flash(now + Duration::from_millis(p.ms.min(5000)), p.color);
                Ok(Value::Null)
            }
            "ring.music.get" => Ok(json!(self.music.status())),
            "ring.music" => {
                #[derive(Deserialize)]
                struct P {
                    style: music::Style,
                }
                let p: P = params(p)?;
                self.music.set_style(p.style).map_err(|e| {
                    RpcError::new(RpcError::INTERNAL, format!("save music ring mode: {e}"))
                })?;
                Ok(json!(self.music.status()))
            }
            "ring.get" => Ok(json!({
                "state": self.ring.assistant(),
                "music": self.music.status(),
                "leds": self.last_ring.as_ref().map(|r| r.px.to_vec()),
            })),
            "brightness.get" => Ok(json!({
                "auto": self.brightness.cfg().auto,
                "level": self.brightness.level(),
                "lux": self.light.read(),
            })),
            "brightness.set" => {
                #[derive(Deserialize)]
                struct P {
                    level: Option<u8>,
                }
                let p: P = params(p)?;
                self.brightness.set_manual(p.level);
                Ok(Value::Null)
            }
            "mic.get" => Ok(json!({ "muted": self.mic_muted })),
            "dnd.get" => Ok(self.dnd_state()),
            "dnd.set" => {
                #[derive(Deserialize)]
                struct P {
                    /// `null` = follow the schedule.
                    on: Option<bool>,
                }
                let p: P = params(p)?;
                let minute = self.local_minute();
                let change = self.dnd.set(minute, p.on);
                self.dnd_changed(now, change, true);
                Ok(self.dnd_state())
            }
            "timer.start" => {
                #[derive(Deserialize)]
                struct P {
                    seconds: Option<f64>,
                    minutes: Option<f64>,
                    label: Option<String>,
                }
                let p: P = params(p)?;
                let secs = p.seconds.unwrap_or(0.0) + p.minutes.unwrap_or(0.0) * 60.0;
                if !(1.0..=86_400.0).contains(&secs) {
                    return Err(RpcError::bad_params("timer length must be 1 s … 24 h"));
                }
                let mut next = self.timers.clone();
                let t = next.start(timer::now_ms(), (secs * 1000.) as u64, p.label);
                next.save(self.cfg.timer.state_file.as_deref())
                    .map_err(|e| RpcError::refused(format!("could not save timer: {e}")))?;
                self.timers = next;
                log::info!("timer {} started: {} s {:?}", t.id, secs, t.label);
                self.emit("timer.started", json!(t));
                Ok(json!(t))
            }
            "timer.cancel" => {
                let id = timer::cancel_id(p)?;
                Ok(json!({ "cancelled": self.cancel_timers(id)? }))
            }
            "timer.list" => {
                let n = timer::now_ms();
                let list: Vec<Value> = self
                    .timers
                    .list
                    .iter()
                    .map(|t| json!({ "id": t.id, "label": t.label, "duration_ms": t.duration_ms, "remaining_ms": t.deadline_ms.saturating_sub(n) }))
                    .collect();
                Ok(
                    json!({ "timers": list, "ringing": self.timers.ringing.first(),"ringing_ids":self.timers.ringing.iter().map(|t|t.id).collect::<Vec<_>>() }),
                )
            }
            "timer.dismiss" => Ok(json!({ "dismissed": self.dismiss_timer("api") })),
            "alarm.list" => Ok(self.alarms.snapshot(Timestamp::now())),
            "alarm.set" => {
                let wall = Timestamp::now();
                let alarm = self.alarms.set(params(p)?, wall)?;
                self.alarm_changed(wall);
                Ok(alarm)
            }
            "alarm.delete" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct P {
                    id: u64,
                }
                let p: P = params(p)?;
                let deleted = self.alarms.delete(p.id)?;
                if deleted {
                    self.alarm_changed(Timestamp::now());
                }
                Ok(json!({ "deleted": deleted }))
            }
            "alarm.dismiss" => Ok(json!({ "dismissed": self.dismiss_alarms() })),
            "geo.get" => Ok(json!({ "geo": self.geo, "tz": self.tz, "tz_source": self.tz_source })),
            "voice.status" => match &self.voice_status {
                Some(s) => Ok(json!(*s.lock().unwrap())),
                None => Ok(json!({ "running": false, "error": "voice disabled in config" })),
            },
            m if m.starts_with("sim.") => self.handle_sim(now, m, p),
            _ => Err(RpcError::no_method(method)),
        }
    }

    /// Simulator controls, only in `hardware.mode = sim`.
    fn handle_sim(&mut self, now: Instant, method: &str, p: &Value) -> RpcResult {
        let Some(sim) = &self.sim else {
            return Err(RpcError::refused(
                "simulator controls are only available in sim mode",
            ));
        };
        match method {
            "sim.light" => {
                #[derive(Deserialize)]
                struct P {
                    lux: f32,
                }
                let p: P = params(p)?;
                *sim.light.0.lock().unwrap() = p.lux;
                Ok(Value::Null)
            }
            "sim.key" => {
                #[derive(Deserialize)]
                struct P {
                    #[serde(default = "panel")]
                    dev: DevKind,
                    #[serde(default = "ev_key")]
                    ty: u16,
                    code: u16,
                    value: i32,
                }
                let p: P = params(p)?;
                self.input(
                    now,
                    RawEvent {
                        dev: p.dev,
                        ty: p.ty,
                        code: p.code,
                        value: p.value,
                    },
                );
                Ok(Value::Null)
            }
            "sim.mic" => {
                #[derive(Deserialize)]
                struct P {
                    muted: bool,
                }
                let p: P = params(p)?;
                self.set_mic_muted(now, p.muted);
                Ok(Value::Null)
            }
            _ => Err(RpcError::no_method(method)),
        }
    }

    fn frame(&self) -> Value {
        json!({"screen":self.last_screen.as_ref().map(|s|s.px.as_slice()),
            "ring":self.last_ring.as_ref().map(|r|r.px.as_slice())})
    }

    fn render(&mut self, now: Instant) {
        let (h, m, s) = local_hms(self.cfg.display.utc_offset_minutes);
        let colon = !self.cfg.display.blink_colon || s % 2 == 0;
        if let Some(f) = self.anim.frame(now) {
            // Re-armed every tick; lapses right after the animation ends.
            self.compositor.overlay(f, now + Duration::from_millis(120));
        }
        let ringing = self.ringing_since();
        self.ring.set_alarm(ringing);
        if let Some(since) = ringing {
            let el = now.duration_since(since).as_millis() as u64;
            let f = match self.anim.bell() {
                Some(c) => screen_anim::looped(c, el).clone(),
                None if (el / 500).is_multiple_of(2) => gfx::countdown(0, 255),
                None => ScreenFrame::default(),
            };
            self.compositor.overlay(f, now + Duration::from_millis(120));
        }
        let show_clock = self.cfg.display.clock;
        let hour = if self.cfg.display.time_format == config::TimeFormat::H12 {
            gfx::hour12(h)
        } else {
            h
        };
        self.compositor.timer = self.timers.countdown(timer::now_ms());
        let sample = self.voice_status.as_ref().and_then(|status| {
            let mut s = status.lock().unwrap();
            let volume = self.volume.state();
            s.analyze_music = self.music.playing
                && self.music.style != music::Style::Off
                && !self.dnd.on()
                && !self.mic_muted
                && !volume.muted
                && volume.level > 0;
            if !s.analyze_music || !s.running {
                s.spectrum = None;
            }
            s.spectrum
        });
        let (media, music_ring) = self.music.render(now, sample);
        self.compositor.media = media.filter(|_| !self.dnd.on());
        let idle = |v: u8| {
            if show_clock {
                gfx::clock(hour, m, colon, v)
            } else {
                ScreenFrame::default()
            }
        };
        let mut screen = self.compositor.compose(now, || idle(255));
        let kind = self.compositor.owner().kind;
        if kind == "clock" {
            let since = *self.clock_since.get_or_insert(now);
            let step = (now.duration_since(since).as_millis() / 10) as usize;
            if self.cfg.display.clock_fade && step < gfx::CLOCK_RAMP.len() - 1 {
                screen = idle(gfx::CLOCK_RAMP[step]);
            }
        } else {
            self.clock_since = None;
        }
        // Do not disturb: idle screen and app leases go dark; system overlays (the user's own
        // actions, a ringing alarm or timer) stay unless feedback is off.
        if self.dnd.on() && (kind != "overlay" || !self.cfg.dnd.feedback) {
            screen = ScreenFrame::default();
        }
        let (sink, lut) = (&mut self.out.screen, &self.screen_lut);
        self.screen_out.deliver(&screen, now, "screen", || {
            let mut out = screen.clone();
            out.px.iter_mut().for_each(|p| *p = lut[*p as usize]);
            sink::write_frame(sink.as_mut(), &out.encode())
        });
        let changed = self.last_screen.as_ref() != Some(&screen);
        self.last_screen = Some(screen);
        let owner = self.compositor.owner();
        if self.last_owner.as_ref() != Some(&owner) {
            self.emit("display.owner", json!(owner));
            self.last_owner = Some(owner);
        }
        let ring = self.ring.render(now, music_ring);
        let (sink, order) = (&mut self.out.ring, self.cfg.hardware.ring_order);
        self.ring_out.deliver(&ring, now, "ring", || {
            sink::write_frame(sink.as_mut(), &ring.encode(order))
        });
        if changed || self.last_ring.as_ref() != Some(&ring) {
            self.last_ring = Some(ring);
            self.api.emit_with("display.frame", || self.frame());
        }
    }

    fn local_minute(&self) -> u32 {
        let (h, m, _) = local_hms(self.cfg.display.utc_offset_minutes);
        h * 60 + m
    }

    fn dnd_state(&self) -> Value {
        json!({
            "on": self.dnd.on(),
            "override": self.dnd.manual(),
            "scheduled": self.dnd.scheduled(self.local_minute()),
            "schedule": self.cfg.dnd.schedule,
        })
    }

    /// Applies a "do not disturb" change everywhere (screen and ring here, rear light in
    /// `ambilightd`).
    /// `manual` changes get a short ring flash as confirmation; scheduled ones stay silent.
    fn dnd_changed(&mut self, now: Instant, change: Option<bool>, manual: bool) {
        let snapshot = (self.dnd.on(), self.dnd.manual(), self.dnd.last_scheduled());
        if self.last_dnd != Some(snapshot) {
            self.last_dnd = Some(snapshot);
            self.emit("dnd.changed", self.dnd_state());
        }
        let Some(on) = change else { return };
        log::info!(
            "do not disturb {} ({})",
            if on { "on" } else { "off" },
            if manual { "manual" } else { "schedule" }
        );
        self.ring.set_dnd(on, self.cfg.dnd.feedback);
        if manual {
            self.ring.flash(
                now + Duration::from_millis(600),
                if on {
                    ring::COLOR_DND_ON
                } else {
                    ring::COLOR_DND_OFF
                },
            );
        }
        if let Err(e) = self.ambilightd.notify("ambient.dnd", json!({ "on": on })) {
            log::debug!("ambilightd dnd: {e}");
        }
    }

    fn cancel_timers(&mut self, id: Option<u64>) -> Result<Vec<timer::Timer>, RpcError> {
        let mut next = self.timers.clone();
        let mut gone = next.cancel(id);
        let mut dismissed = Vec::new();
        next.ringing.retain(|t| {
            if id.is_none_or(|i| t.id == i) {
                dismissed.push(t.clone());
                false
            } else {
                true
            }
        });
        next.save(self.cfg.timer.state_file.as_deref())
            .map_err(|e| RpcError::refused(format!("could not cancel timers: {e}")))?;
        self.timers = next;
        for t in &gone {
            self.emit("timer.cancelled", json!(t));
        }
        for t in &dismissed {
            self.timer_dismissed(t, "cancel");
        }
        gone.extend(dismissed);
        gone.sort_by_key(|t| t.id);
        Ok(gone)
    }

    fn timer_dismissed(&self, t: &timer::Timer, reason: &str) {
        self.emit(
            "timer.dismissed",
            json!({"id":t.id,"label":t.label,"reason":reason}),
        );
    }

    fn dismiss_timer(&mut self, reason: &str) -> bool {
        if self.timers.ringing.is_empty() {
            return false;
        }
        let dismissed = std::mem::take(&mut self.timers.ringing);
        self.timers_saver.mark(Instant::now(), Duration::ZERO);
        self.persist_timers(Instant::now());
        for t in dismissed {
            self.timer_dismissed(&t, reason);
        }
        true
    }

    fn update_timers(&mut self, now: Instant) {
        let (due, expired) = self.timers.tick(
            timer::now_ms(),
            now,
            Duration::from_secs(self.cfg.timer.ring_seconds),
        );
        if due.is_empty() && expired.is_empty() {
            return;
        }
        self.timers_saver.mark(now, Duration::ZERO);
        self.persist_timers(now);
        for t in due {
            self.emit("timer.finished", json!(t));
        }
        for t in expired {
            self.timer_dismissed(&t, "timeout");
        }
    }

    fn ringing_since(&self) -> Option<Instant> {
        self.alarms
            .ringing_since()
            .or_else(|| self.timers.ringing_since())
    }

    fn alarm_changed(&self, wall: Timestamp) {
        self.emit("alarm.changed", self.alarms.snapshot(wall));
    }

    fn dismiss_alarms(&mut self) -> bool {
        let dismissed = self.alarms.dismiss();
        if dismissed {
            self.alarm_changed(Timestamp::now());
        }
        dismissed
    }

    fn update_alarms(&mut self, now: Instant) {
        let wall = Timestamp::now();
        if self
            .alarms
            .tick(wall, now, Duration::from_secs(self.cfg.alarm.ring_seconds))
        {
            self.alarms.persist(now);
            self.alarm_changed(wall);
        }
    }

    fn update_chime(&mut self, now: Instant) {
        let source = if self.cfg.alarm.chime && self.alarms.ringing_since().is_some() {
            Some(ChimeSource::Alarm)
        } else if self.cfg.timer.chime && !self.dnd.on() && !self.timers.ringing.is_empty() {
            Some(ChimeSource::Timer)
        } else {
            None
        };
        if self.chime.as_ref().map(|c| c.source) != source {
            self.chime = None;
            if let Some(source) = source {
                let hw = &self.cfg.hardware;
                let sink = match hw.playback.split_once(':') {
                    Some(("alsa", name)) if hw.mode == HwMode::Device && hw.outputs.audio => {
                        Sink::Alsa(name.into())
                    }
                    Some(("files", dir)) => Sink::Files(dir.into()),
                    _ => Sink::Null,
                };
                match Chime::new(sink, source) {
                    Ok(c) => self.chime = Some(c),
                    Err(e) => log::error!("chime: {e}"),
                }
            }
        }
        if let Some(c) = &mut self.chime {
            let talking = self.conversation_since.is_some_and(|start| {
                now.saturating_duration_since(start) < Duration::from_secs(15)
            });
            c.tick(now, talking, Some(self.volume.state().level));
        }
    }

    fn restore_volume(&mut self, now: Instant) {
        let c = &self.cfg.volume;
        let saved = c
            .state_file
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<SavedVolume>(&s).ok());
        let (level, muted) = saved.map_or((c.startup_level, false), |s| (s.level, s.muted));
        let level = level.min(c.startup_max);
        log::info!(
            "volume: restoring {level}%{}",
            if muted { " (muted)" } else { "" }
        );
        match self.volume.set_state(level, muted) {
            Ok(_) => {
                self.volume_restore_at = None;
                self.volume_changed(now, false);
            }
            Err(e) => {
                // hardvold leaves Master at 255: never give up on the safe startup level.
                log::error!("volume restore: {e}; retrying");
                self.volume_restore_at = Some(now + Duration::from_secs(1));
            }
        }
    }

    /// Saves volume (2 s after the last change) and timers; failures are retried.
    fn persist(&mut self, now: Instant) {
        if let Some(path) = self.cfg.volume.state_file.clone() {
            let st = self.volume.state();
            let body = serde_json::to_string(&SavedVolume {
                level: st.level,
                muted: st.muted,
            })
            .unwrap();
            self.volume_saver
                .poll(now, &format!("volume save {path}"), || {
                    ls_ipc::write_atomic(&path, body.as_bytes())
                });
        }
        self.persist_timers(now);
        self.alarms.persist(now);
    }

    fn persist_timers(&mut self, now: Instant) {
        let (timers, path) = (&self.timers, self.cfg.timer.state_file.as_deref());
        self.timers_saver
            .poll(now, "timer state", || timers.save(path));
    }

    fn set_tz(&mut self, zone: &str, source: &'static str) {
        match posix_tz(zone) {
            Some(rule) if self.tz.as_deref() != Some(rule.as_str()) => {
                apply_tz(&rule);
                log::info!("time zone {zone} → TZ={rule} ({source})");
                if self.cfg.display.utc_offset_minutes.is_none() {
                    self.alarms.set_zone(alarm::zone(None, Some(&rule)));
                    self.alarm_changed(Timestamp::now());
                }
                self.tz = Some(rule);
                self.tz_source = source;
            }
            Some(_) => self.tz_source = source,
            None => log::warn!("unknown time zone {zone}"),
        }
    }

    fn on_geo(&mut self, g: geo::GeoInfo) {
        if let Some(path) = &self.cfg.geo.cache_file {
            if let Err(e) =
                ls_ipc::write_atomic(path, serde_json::to_string(&g).unwrap().as_bytes())
            {
                log::warn!("geo cache {path}: {e}");
            }
        }
        if self.cfg.display.tz.is_none() {
            if let Some(z) = g.timezone.clone() {
                self.set_tz(&z, "geo");
            }
        }
        self.emit("geo.changed", json!(g));
        self.geo = Some(g);
    }

    fn update_brightness(&mut self, now: Instant) {
        let dt = now.duration_since(self.last_brightness_at).as_secs_f32();
        if dt < 0.5 {
            return;
        }
        self.last_brightness_at = now;
        let lux = self.light.read();
        if let Some(level) = self.brightness.update(lux, dt) {
            let mut failed = false;
            for b in &mut self.out.backlights {
                if let Err(e) = b.set(level) {
                    log::error!("backlight: {e}");
                    failed = true;
                }
            }
            if failed {
                // Not applied: the next sample (0.5 s) writes it again.
                self.brightness.retry();
            }
            self.emit("brightness.changed", json!({ "level": level, "lux": lux }));
        }
    }
}

fn yes() -> bool {
    true
}
fn ttl10() -> u64 {
    10_000
}
fn ms300() -> u64 {
    300
}
fn panel() -> DevKind {
    DevKind::Panel
}
fn ev_key() -> u16 {
    hin::EV_KEY
}

fn main() {
    ls_ipc::init_logging("maind");
    let args: Vec<String> = std::env::args().collect();
    let cfg_path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);
    let cfg = match config::load(cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("maind: {e}");
            std::process::exit(2);
        }
    };
    if args.iter().any(|a| a == "--print-config") {
        println!("{}", serde_json::to_string_pretty(&cfg).unwrap());
        return;
    }
    if let Err(e) = run(cfg, cfg_path.map(PathBuf::from)) {
        log::error!("{e}");
        std::process::exit(1);
    }
}

fn run(cfg: Config, config_path: Option<PathBuf>) -> Result<(), String> {
    let device = cfg.hardware.mode == HwMode::Device;
    if device && cfg.hardware.outputs.audio {
        ls_hal::playback::handle_signals();
    }
    let pol = cfg.hardware.outputs;

    log::info!("mode {:?}, outputs {:?}", cfg.hardware.mode, pol);
    let mirror = |name: &str| {
        cfg.hardware
            .sim_mirror_dir
            .as_ref()
            .map(|d| PathBuf::from(d).join(name))
    };

    let (tx, rx) = mpsc::channel::<Msg>();
    let api = Server::bind(socket_path(services::MAIND), tx.clone(), Msg::Api)
        .map_err(|e| format!("bind: {e}"))?;

    // Outputs.
    let fb =
        |name: &str, fallback: &str| sink::find_fb(name).unwrap_or_else(|| PathBuf::from(fallback));
    let mut screen = sink::select(
        device && pol.screen,
        &fb(sink::FB_NAME_SCREEN, "/dev/fb1"),
        756,
        "screen",
        mirror("screen.bin"),
    );
    let mut ring_sink = sink::select(
        device && pol.ring,
        &fb(sink::FB_NAME_RING, "/dev/fb2"),
        108,
        "ring",
        mirror("ring.bin"),
    );
    let backlights: Vec<Box<dyn Backlight>> = cfg
        .brightness
        .devices
        .iter()
        .map(|d| -> Box<dyn Backlight> {
            if device && pol.backlight {
                Box::new(SysfsBacklight::for_fb(d))
            } else {
                Box::new(SimBacklight::default())
            }
        })
        .collect();

    if device {
        if let Err(e) =
            ls_hal::mixer::spawn_ctl_watch(cfg.hardware.alsa_card, MASTER, tx.clone(), || {
                Msg::MixerChanged
            })
        {
            log::warn!("ALSA control events: {e}; external volume changes will not be seen");
        }
    }
    if device && cfg.hardware.blank_on_start {
        for (out, len) in [(screen.as_mut(), 756), (ring_sink.as_mut(), 108)] {
            if let Err(e) = out.write(&vec![0; len]) {
                log::warn!("blank: {e}");
            }
        }
    }

    // Mixer and sensors.
    let mixer: Box<dyn Mixer> = match (device, pol.mixer) {
        (true, true) => match ls_hal::mixer::CtlMixer::open(cfg.hardware.alsa_card) {
            Ok(m) => Box::new(m),
            Err(e) => {
                log::warn!("ALSA control device: {e}; falling back to amixer");
                Box::new(AmixerCli::new(cfg.hardware.alsa_card))
            }
        },
        (true, false) => Box::new(ReadOnlyMixer::new(AmixerCli::new(cfg.hardware.alsa_card))),
        (false, _) => Box::new(SimMixer::with(MASTER, 14)),
    };
    let sim_light = SimLight::default();
    let light: Box<dyn LightSensor> = if device {
        match IioLight::find(ls_hal::light::LIGHT_SENSOR_NAME) {
            Some(l) => Box::new(l),
            None => {
                log::warn!("light sensor not found; using simulator");
                Box::new(sim_light.clone())
            }
        }
    } else {
        Box::new(sim_light.clone())
    };

    // Inputs.
    let b = &cfg.buttons;
    let mut double_enabled = HashSet::new();
    if b.action_double != "none" {
        double_enabled.insert("action".to_string());
    }
    let gestures = Gestures::new(
        b.keymap.clone(),
        Duration::from_millis(b.long_press_ms),
        Duration::from_millis(b.double_press_ms),
        double_enabled,
    )
    .with_long("action", Duration::from_millis(b.action_long_ms))
    .with_long("mute", Duration::from_millis(b.mute_long_ms))
    .with_combos(
        b.combos
            .iter()
            .map(|c| Combo {
                buttons: c.buttons.clone(),
                hold: Duration::from_millis(c.hold_ms),
            })
            .collect(),
    );
    // A real microphone stays silent until the reader reports a valid switch state.
    let mic_muted = device;
    if device {
        for name in ["aw933xx", "mute", "input_btrcu"] {
            if let Err(e) = hin::spawn_reader(name, tx.clone(), Msg::Input) {
                log::error!("input {name}: {e}");
            }
        }
    }

    // Voice.
    let speaker_level = Arc::new(AtomicI32::new(cfg.voice.speaker_level_max / 2));
    let (voice_hub, voice_status) = if cfg.voice.enabled {
        let rate = match &cfg.voice.engine {
            ls_vqe::EngineConfig::Sim { output_rate, .. } => *output_rate,
            _ => 16000,
        };
        let hub = Arc::new(Mutex::new(voice::Hub::new(rate, cfg.voice.history_seconds)));
        hub.lock().unwrap().set_muted(mic_muted); // before capture starts or anyone connects
        voice::serve(
            &socket_path(services::VOICE),
            hub.clone(),
            cfg.voice.output == ls_vqe::OutputKind::Omni && cfg.voice.gain == 1.0 && rate == 16000,
        )
        .map_err(|e| format!("voice socket: {e}"))?;
        let st = voice::start(
            cfg.voice.clone(),
            hub.clone(),
            Arc::new(AtomicBool::new(false)),
            speaker_level.clone(),
        );
        (Some(hub), Some(st))
    } else {
        (None, None)
    };

    let mediad = Link::spawn(
        "mediad",
        socket_path(services::MEDIAD),
        vec!["media.visual".into()],
        tx.clone(),
        Msg::Media,
    );
    let ambilightd = Link::spawn(
        "ambilightd",
        socket_path(services::AMBILIGHTD),
        vec![],
        tx.clone(),
        Msg::Ambient,
    );

    let now = Instant::now();
    let mut d = Maind {
        config_path,
        last_dnd: None,
        volume: volume::Volume::new(mixer, cfg.volume.curve.clone(), cfg.volume.max_level),
        compositor: Compositor::new(Duration::from_millis(cfg.display.max_lease_ms)),
        ring: Ring::new(now),
        gestures,
        brightness: brightness::AutoBrightness::new(cfg.brightness.clone()),
        light,
        out: Outputs {
            screen,
            ring: ring_sink,
            backlights,
        },
        sim: (!device).then_some(Sim { light: sim_light }),
        mediad,
        music: music::Music::new(
            cfg.display.animations_dir.as_deref(),
            cfg.display.music_ring,
            cfg.display.music_ring_state_file.as_deref(),
        ),
        ambilightd,
        mic_muted: false,
        last_screen: None,
        last_ring: None,
        screen_out: Default::default(),
        ring_out: Default::default(),
        last_owner: None,
        last_brightness_at: now - Duration::from_secs(1),
        voice_hub,
        voice_status,
        speaker_level,
        volume_saver: Default::default(),
        assistant_owner: None,
        conversation_since: None,
        chime: None,
        timers_saver: Default::default(),
        volume_restore_at: None,
        geo: None,
        tz: None,
        tz_source: "none",
        anim: screen_anim::ScreenAnim::new(
            screen_anim::Clips::load(cfg.display.animations_dir.as_deref()),
            Duration::from_millis(cfg.volume.overlay_ms),
        ),
        shown_level: 0,
        screen_lut: gamma_lut(cfg.display.gamma),
        clock_since: None,
        dnd: dnd::Dnd::new(&cfg.dnd.schedule),
        timers: timer::Timers::load(cfg.timer.state_file.as_deref()),
        alarms: alarm::Alarms::load(
            cfg.alarm.state_file.clone(),
            alarm::zone(cfg.display.utc_offset_minutes, None),
        ),
        ring_acc: 0,
        api,
        cfg,
    };
    d.set_mic_muted(now, mic_muted);
    d.restore_volume(now);
    // Time zone: manual, else the cached GeoIP result, then live lookups.
    if let Some(z) = d.cfg.display.tz.clone() {
        d.set_tz(&z, "config");
    } else if let Some(g) = d
        .cfg
        .geo
        .cache_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<geo::GeoInfo>(&s).ok())
    {
        if let Some(z) = g.timezone.clone() {
            d.set_tz(&z, "cache");
        }
        d.geo = Some(g);
    }
    d.update_timers(Instant::now());
    d.update_alarms(Instant::now());
    if d.cfg.geo.enabled {
        for p in d.cfg.geo.providers.iter().filter(|p| !geo::known(p)) {
            log::warn!("geo: unknown provider {p}");
        }
        geo::spawn(
            d.cfg.geo.providers.clone(),
            Duration::from_secs(d.cfg.geo.refresh_minutes.max(10) * 60),
            tx.clone(),
            Msg::Geo,
        );
    }
    log::info!("maind ready on {}", d.api.path().display());

    // Stock animations run at 20 ms per frame (50 fps); render on the same cadence.
    let tick = Duration::from_millis(20);
    let mut music_status = d.music.status();
    loop {
        match rx.recv_timeout(tick) {
            Ok(Msg::Api(ServerMsg::Request { client, req })) => {
                let r = d.handle(client, &req.method, &req.params);
                if let Err(e) = &r {
                    log::debug!("{} -> {e}", req.method);
                }
                d.api.reply(client, req.id, r);
            }
            Ok(Msg::Api(ServerMsg::Disconnected(c))) => {
                d.compositor.drop_client(c);
                if d.assistant_owner == Some(c) {
                    log::info!("assistant client {c} gone: ring back to idle");
                    d.assistant_owner = None;
                    d.conversation_since = None;
                    d.ring.set_assistant(Instant::now(), AssistantState::Idle);
                    d.emit("ring.state", json!({ "state": AssistantState::Idle }));
                }
            }
            Ok(Msg::Api(ServerMsg::Connected(_))) => {}
            Ok(Msg::Input(ev)) => {
                let now = Instant::now();
                d.input(now, ev);
            }
            Ok(Msg::Ambient(LinkEvent::Connected)) => {
                // ambilightd (re)started: tell it the current "do not disturb" state.
                let _ = d
                    .ambilightd
                    .notify("ambient.dnd", json!({ "on": d.dnd.on() }));
            }
            Ok(Msg::Media(LinkEvent::Connected)) => {
                let _ = d.mediad.notify("media.visual.sync", Value::Null);
            }
            Ok(Msg::Media(LinkEvent::Disconnected)) => d.music.disconnected(),
            Ok(Msg::Media(LinkEvent::Event(e))) if e.event == "media.visual" => {
                match serde_json::from_value(e.data) {
                    Ok(update) => d.music.update(Instant::now(), update),
                    Err(e) => log::warn!("media.visual: {e}"),
                }
            }
            Ok(Msg::Media(e)) | Ok(Msg::Ambient(e)) => log::debug!("link: {e:?}"),
            Ok(Msg::Geo(g)) => d.on_geo(g),
            Ok(Msg::MixerChanged) => match d.volume.adopt_external() {
                Ok(true) => d.volume_changed(Instant::now(), true),
                Ok(false) => {}
                Err(e) => log::warn!("volume re-read: {e}"),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("event channel closed".into()),
        }
        let status = d.music.status();
        if status != music_status {
            music_status = status;
            d.emit("ring.music.changed", json!(status));
        }
        let now = Instant::now();
        for g in d.gestures.poll(now) {
            d.on_gesture(now, g);
        }
        d.update_brightness(now);
        if d.volume_restore_at.is_some_and(|t| now >= t) {
            d.restore_volume(now);
        }
        d.persist(now);
        d.update_timers(now);
        d.update_alarms(now);
        let minute = d.local_minute();
        let change = d.dnd.update(minute);
        d.dnd_changed(now, change, false);
        d.update_chime(now);
        d.render(now);
    }
}
