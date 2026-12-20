//! `mediad` — media coordinator.
//!
//! Player adapters (e.g. `tidal-adapter`) connect to `mediad.sock`, call
//! `player.register {player, caps, duck?}` and then `player.update {player, state, metadata?,
//! position_ms?}`; commands reach them as the event `player.command {player, cmd}` on the same
//! connection. Controllers use `media.command {cmd: play|pause|play_pause|stop|next|previous,
//! player?}`, `media.status`, and the assistant uses `focus.acquire {app, mode: duck|pause}` /
//! `focus.release {token}`. Global volume is owned by maind: `player.volume_request` is
//! forwarded there. Events: `media.changed`, `media.volume`, `media.visual`.
//!
//! AirPlay is a built-in receiver. Its player exists only while a sender owns a session.
//!
//! Music (`music.search|get|list|play|enqueue|queue|like|cancel|providers`, docs/music-api.md)
//! goes to a provider: an adapter that registered with a `provider` block. Those requests are
//! answered later: mediad sends `provider.request {rid, method, params, deadline_ms}` to the
//! adapter and answers the caller when `provider.reply {rid, result|error}` comes back.

mod airplay;
mod artwork;
mod auvren;
mod coordinator;
mod ducker;
mod music;
mod visual;

use coordinator::{Coordinator, DuckControl, Effect, Extras, FocusMode, Metadata, PlayState};
use ls_hal::mixer::{AmixerCli, Mixer, ReadOnlyMixer, SimMixer};
use ls_hal::{HwMode, OutputPolicy};
use ls_ipc::{
    params, services, socket_path, Link, LinkEvent, RpcError, RpcResult, Server, ServerMsg,
};
use music::{Current, Music, Out};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    mode: HwMode,
    outputs: OutputPolicy,
    alsa_card: u32,
    /// Position of the duck control while the assistant speaks, as a fraction of its range.
    /// softvol is linear in dB: with `min_dB -40` (deploy/alsa/tidal-duck.conf) 0.5 = -20 dB.
    duck_fraction: f32,
    duck_ramp_ms: u64,
    airplay: airplay::Config,
    music: MusicConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct MusicConfig {
    /// Provider for `music.*` requests that name none.
    default_provider: String,
    fallback_providers: Vec<String>,
    auvren: Option<auvren::Config>,
}

impl Default for MusicConfig {
    fn default() -> Self {
        MusicConfig {
            default_provider: "tidal".into(),
            fallback_providers: vec![],
            auvren: None,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mode: HwMode::Sim,
            outputs: OutputPolicy::default(),
            alsa_card: 0,
            duck_fraction: 0.5,
            duck_ramp_ms: 300,
            airplay: airplay::Config::default(),
            music: MusicConfig::default(),
        }
    }
}

enum Msg {
    Api(ServerMsg),
    Maind(LinkEvent),
    Auvren(auvren::Event),
    AirPlay(airplay::Status),
    AirPlayVolume(u8),
}

struct Daemon {
    api: Server,
    coord: Coordinator,
    visuals: visual::Visuals,
    music: Music,
    auvren: Option<auvren::Provider>,
    airplay: Option<airplay::Receiver>,
    ducker: ducker::Ducker,
    maind: Link,
}

fn err(e: coordinator::Error) -> RpcError {
    RpcError::refused(e.to_string())
}

impl Daemon {
    /// Mirrors the global volume to every player (e.g. the TIDAL app slider) and subscribers.
    fn mirror_volume(&mut self, v: Value) {
        if let Some(a) = &mut self.airplay {
            a.mirror_volume(&v);
        }
        for p in self.coord.players() {
            if p.client != airplay::CLIENT {
                self.api.send_to(p.client, "media.volume", v.clone());
            }
        }
        self.api.emit("media.volume", v);
    }

    fn run_effects(&mut self, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::Command {
                    client,
                    player,
                    cmd,
                } => {
                    log::info!("-> {player}: {cmd}");
                    if client == auvren::CLIENT {
                        self.auvren_command(cmd);
                        continue;
                    }
                    if client == airplay::CLIENT {
                        if let Err(e) = self.airplay_command(&cmd) {
                            log::warn!("AirPlay {cmd}: {e}");
                        }
                        continue;
                    }
                    self.api.send_to(
                        client,
                        "player.command",
                        json!({ "player": player, "cmd": cmd }),
                    );
                }
                Effect::Duck {
                    control,
                    max,
                    fraction,
                } => self
                    .ducker
                    .target(&control, (max as f32 * fraction).round() as i64),
                Effect::SetVolume { level, muted } => {
                    // A notification: maind must not wait on mediad nor mediad on maind.
                    if let Err(e) = self
                        .maind
                        .notify("volume.set", json!({ "level": level, "muted": muted }))
                    {
                        log::warn!("maind volume.set: {e}");
                    }
                }
                Effect::Emit { event, data } => {
                    if event == "media.changed" {
                        if let Some(v) = self.visuals.changed(self.coord.active(), Instant::now()) {
                            self.api.emit("media.visual", v);
                        }
                    }
                    self.api.emit(&event, data);
                }
            }
        }
    }

    fn run_music(&mut self, out: Vec<Out>) {
        for o in out {
            match o {
                Out::Send {
                    client: auvren::CLIENT,
                    event,
                    data,
                } => self.auvren_request(event, data),
                Out::Send {
                    client,
                    event,
                    data,
                } => self.api.send_to(client, event, data),
                Out::Reply { client, id, result } => {
                    if let Err(e) = &result {
                        log::debug!("music reply -> {e}");
                    }
                    self.api.reply(client, id, result)
                }
                Out::Emit { event, data } => self.api.emit(event, data),
            }
        }
    }

    /// Feeds the state of the players behind `client` to the `wait: playing` waiters.
    fn check_playing_for(&mut self, client: u64) {
        let states: Vec<(String, bool, Option<String>, Option<String>)> = self
            .coord
            .players()
            .filter(|p| p.client == client)
            .map(|p| {
                (
                    p.id.clone(),
                    p.state == PlayState::Playing,
                    p.item["ref"].as_str().map(str::to_string),
                    p.context["ref"].as_str().map(str::to_string),
                )
            })
            .collect();
        for (id, playing, item, context) in states {
            let out = self
                .music
                .player_changed(&id, playing, item.as_deref(), context.as_deref());
            self.run_music(out);
        }
    }

    fn current(&self) -> Current {
        let a = self.coord.active();
        Current {
            player: a.map(|p| p.id.clone()),
            item: a.map(|p| p.item.clone()).filter(|i| !i.is_null()),
        }
    }

    /// Requests that may be answered later: `None` = the reply comes through `run_music`.
    fn handle(
        &mut self,
        client: u64,
        id: Option<u64>,
        method: &str,
        p: &Value,
    ) -> Option<RpcResult> {
        let now = Instant::now();
        if let Some(m) = method.strip_prefix("music.") {
            let r = match m {
                "providers" => Some(Ok(self.music.providers())),
                "cancel" => match p["id"].as_u64() {
                    Some(target) => {
                        let (r, out) = self.music.cancel(client, id, target, now);
                        self.run_music(out);
                        r // None: the provider decides, the answer follows
                    }
                    None => Some(Err(RpcError::bad_params("cancel needs id"))),
                },
                _ => {
                    let cur = self.current();
                    let (r, out) = self.music.request(client, id, m, p, &cur, now);
                    self.run_music(out);
                    r
                }
            };
            return r;
        }
        if method == "media.command" {
            if let Some(cmd) = p["cmd"].as_str().filter(|c| music::TRANSPORT.contains(c)) {
                let player = p["player"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| self.coord.active().map(|a| a.id.clone()));
                if player.as_deref() == Some(airplay::ID) && matches!(cmd, "repeat" | "shuffle") {
                    if let Some(receiver) = &self.airplay {
                        return Some(receiver.queue_mode(cmd, p));
                    }
                }
                let (r, out) = self
                    .music
                    .transport(client, id, cmd, p, player.as_deref(), now);
                self.run_music(out);
                return r;
            }
        }
        match method {
            "provider.reply" => {
                let Some(rid) = p["rid"].as_u64() else {
                    return Some(Err(RpcError::bad_params("provider.reply needs rid")));
                };
                let error = p.get("error").filter(|e| !e.is_null());
                let result = p.get("result").cloned();
                let out = self.music.reply(client, rid, result, error, now);
                self.run_music(out);
                // A `wait: playing` may already be satisfied (the sound can start before the
                // reply arrives).
                self.check_playing_for(client);
                Some(Ok(Value::Null))
            }
            "provider.error" => {
                let out = self.music.provider_error(client, p);
                self.run_music(out);
                Some(Ok(Value::Null))
            }
            _ => Some(self.handle_sync(client, method, p)),
        }
    }

    fn handle_sync(&mut self, client: u64, method: &str, p: &Value) -> RpcResult {
        match method {
            "airplay.status" => Ok(self.airplay_status()),
            "airplay.volume" => self.airplay_volume(p),
            "player.register" => {
                #[derive(Deserialize)]
                struct P {
                    player: String,
                    caps: BTreeSet<String>,
                    duck: Option<DuckControl>,
                }
                let block = p.get("provider").cloned();
                let p: P = params(p)?;
                if self.airplay.is_some()
                    && (p.player == airplay::ID
                        || block.as_ref().is_some_and(|b| b["name"] == airplay::ID))
                {
                    return Err(RpcError::refused("airplay is a built-in player"));
                }
                if self.auvren.is_some()
                    && client != auvren::CLIENT
                    && (p.player == "auvren"
                        || block.as_ref().is_some_and(|b| b["name"] == "auvren"))
                {
                    return Err(RpcError::refused("auvren is a built-in player"));
                }
                if let Some(d) = &p.duck {
                    self.ducker.register(&d.control, d.max);
                }
                let fx = self
                    .coord
                    .register(client, &p.player, p.caps, p.duck)
                    .map_err(err)?;
                self.run_effects(fx);
                let out = self.music.register(client, &p.player, block.as_ref());
                self.run_music(out);
                // Tell the adapter the current global volume right away.
                if client != auvren::CLIENT {
                    if let Ok(v) = self.maind.call("volume.get", Value::Null) {
                        self.api.send_to(client, "media.volume", v);
                    }
                }
                Ok(json!({ "player": p.player }))
            }
            "player.update" => {
                #[derive(Deserialize)]
                struct P {
                    player: String,
                    state: Option<PlayState>,
                    metadata: Option<Metadata>,
                    position_ms: Option<u64>,
                }
                // Present keys set the field, `null` clears it.
                let x = Extras {
                    source: p.get("source").cloned(),
                    app: p.get("app").cloned(),
                    context: p.get("context").cloned(),
                    item: p.get("item").cloned(),
                    queue: p.get("queue").cloned(),
                };
                let p: P = params(p)?;
                self.coord
                    .update_extras(client, &p.player, x)
                    .map_err(err)?;
                let fx = self
                    .coord
                    .update(client, &p.player, p.state, p.metadata, p.position_ms)
                    .map_err(err)?;
                self.run_effects(fx);
                self.check_playing_for(client);
                Ok(Value::Null)
            }
            "player.volume_request" => {
                #[derive(Deserialize)]
                struct P {
                    level: f32,
                    muted: Option<bool>,
                }
                let p: P = params(p)?;
                let fx = self.coord.volume_request(p.level, p.muted);
                self.run_effects(fx);
                Ok(Value::Null)
            }
            "media.command" => {
                #[derive(Deserialize)]
                struct P {
                    cmd: String,
                    player: Option<String>,
                }
                let p: P = params(p)?;
                let fx = self
                    .coord
                    .command(&p.cmd, p.player.as_deref())
                    .map_err(err)?;
                for effect in &fx {
                    if let Effect::Command { player, cmd, .. } = effect {
                        if let Some(v) = self.visuals.command(player, cmd, Instant::now()) {
                            self.api.emit("media.visual", v);
                        }
                    }
                }
                self.run_effects(fx);
                Ok(Value::Null)
            }
            // Same connection/order as future live events. No synchronous call back to maind.
            "media.visual.sync" => {
                self.api
                    .send_to(client, "media.visual", self.visuals.snapshot());
                Ok(Value::Null)
            }
            "media.status" => Ok(self.coord.status()),
            "focus.acquire" => {
                #[derive(Deserialize)]
                struct P {
                    app: String,
                    #[serde(default = "duck")]
                    mode: FocusMode,
                }
                let p: P = params(p)?;
                let (token, fx) = self.coord.acquire_focus(client, &p.app, p.mode);
                self.run_effects(fx);
                Ok(json!({ "token": token }))
            }
            "focus.release" => {
                #[derive(Deserialize)]
                struct P {
                    token: u64,
                }
                let p: P = params(p)?;
                let fx = self.coord.release_focus(client, p.token).map_err(err)?;
                self.run_effects(fx);
                Ok(Value::Null)
            }
            _ => Err(RpcError::no_method(method)),
        }
    }
}

fn duck() -> FocusMode {
    FocusMode::Duck
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() {
    ls_ipc::init_logging("mediad");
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
                eprintln!("mediad: {p}: {e}");
                std::process::exit(2);
            }
        },
        None => Config::default(),
    };
    let mixer: Box<dyn Mixer> = match (cfg.mode, cfg.outputs.mixer) {
        (HwMode::Device, true) => Box::new(AmixerCli::new(cfg.alsa_card)),
        (HwMode::Device, false) => Box::new(ReadOnlyMixer::new(AmixerCli::new(cfg.alsa_card))),
        (HwMode::Sim, _) => Box::new(SimMixer::default()),
    };
    let (tx, rx) = mpsc::channel();
    let output = cfg.mode == HwMode::Device && cfg.outputs.audio;
    if output && (cfg.music.auvren.is_some() || cfg.airplay.enabled) {
        // Close the shared speaker dmix and the receiver on a supervisor restart.
        unsafe {
            libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
        }
    }
    let auvren = cfg.music.auvren.map(|config| {
        auvren::Provider::spawn(config, output, tx.clone()).unwrap_or_else(|e| {
            log::error!("Auvren config: {e}");
            std::process::exit(2);
        })
    });
    let api = match Server::bind(socket_path(services::MEDIAD), tx.clone(), Msg::Api) {
        Ok(s) => s,
        Err(e) => {
            log::error!("bind: {e}");
            std::process::exit(1);
        }
    };
    let airplay = airplay::Receiver::start(cfg.airplay, output, cfg.outputs.mixer, tx.clone());
    let maind = Link::spawn(
        "maind",
        socket_path(services::MAIND),
        vec!["volume.".into()],
        tx,
        Msg::Maind,
    );
    let mut d = Daemon {
        api,
        coord: Coordinator::new(cfg.duck_fraction),
        visuals: visual::Visuals::default(),
        music: Music::new(&cfg.music.default_provider),
        auvren,
        airplay,
        ducker: ducker::Ducker::new(mixer, Duration::from_millis(cfg.duck_ramp_ms)),
        maind,
    };
    d.music.fallback_providers = cfg.music.fallback_providers;
    if d.auvren.is_some() {
        d.register_auvren();
    }
    log::info!("mediad ready on {}", d.api.path().display());
    while !STOP.load(Ordering::Relaxed) {
        let mut timeout = if d.ducker.busy() {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(500)
        };
        if let Some(t) = d.music.next_deadline() {
            timeout = timeout.min(t.saturating_duration_since(Instant::now()));
        }
        match rx.recv_timeout(timeout) {
            Ok(Msg::Auvren(event)) => d.auvren_event(event),
            Ok(Msg::AirPlay(status)) => d.airplay_event(status),
            Ok(Msg::AirPlayVolume(level)) => d.airplay_volume_request(level),
            Ok(Msg::Api(ServerMsg::Request { client, req })) => {
                if let Some(r) = d.handle(client, req.id, &req.method, &req.params) {
                    if let Err(e) = &r {
                        log::debug!("{} -> {e}", req.method);
                    }
                    d.api.reply(client, req.id, r);
                }
            }
            Ok(Msg::Api(ServerMsg::Disconnected(c))) => {
                let out = d.music.client_gone(c, Instant::now());
                d.run_music(out);
                let fx = d.coord.client_gone(c);
                d.run_effects(fx);
            }
            Ok(Msg::Api(ServerMsg::Connected(_))) => {}
            Ok(Msg::Maind(LinkEvent::Event(e))) if e.event == "volume.changed" => {
                d.mirror_volume(e.data)
            }
            Ok(Msg::Maind(LinkEvent::Connected)) => {
                // maind (re)started: changes made meanwhile were never announced.
                match d.maind.call("volume.get", Value::Null) {
                    Ok(v) => d.mirror_volume(v),
                    Err(e) => log::warn!("maind volume.get: {e}"),
                }
            }
            Ok(Msg::Maind(_)) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let out = d.music.tick(Instant::now());
        d.run_music(out);
        d.ducker.tick(Instant::now());
    }
    if let Some(a) = d.airplay {
        a.shutdown();
    }
    if let Some(a) = d.auvren {
        a.shutdown();
    }
}
