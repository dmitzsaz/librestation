//! `mediad` — media coordinator.
//!
//! Player adapters connect to `mediad.sock`, call
//! `player.register {player, caps, provider?, handoff?, transient?}` and then `player.update
//! {player, state, metadata?, position_ms?}`; commands reach them as the event `player.command
//! {player, cmd}` on the same connection. They play into the ALSA plugin of `deploy/alsa/room`:
//! all music passes through mediad on its way to the speakers. A cover may be a local
//! picture, see [`covers`]. Controllers use `media.command {cmd: play|pause|play_pause|stop|
//! next|previous|seek|restart|shuffle|repeat, player?}`, `media.status`, and the assistant uses
//! `focus.acquire {app, mode: duck|pause}` / `focus.release {token}`. Global volume is owned by
//! maind: `player.volume_request` is forwarded there. Events: `media.changed`, `media.volume`,
//! `media.visual`.
//!
//! `music.providers` lists the registered services and their features and library references.
//! `music.search|get|list|play|enqueue|queue|like|cancel` goes to a provider. Those requests are
//! answered later: mediad sends `provider.request {rid, method, params, deadline_ms}` to the
//! adapter and answers the caller when `provider.reply {rid, result|error}` comes back.

mod coordinator;
mod covers;
mod listened;
mod music;
mod output;
mod visual;

use coordinator::{Coordinator, Effect, Extras, FocusMode, Metadata, PlayState};
use ls_hal::HwMode;
use ls_ipc::{
    params, services, socket_path, Link, LinkEvent, RpcError, RpcResult, Server, ServerMsg,
};
use music::{Current, Music, Out};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    mode: HwMode,
    music: MusicConfig,
    music_output: output::Config,
    /// Remembers whose music is listened to. Without it, only until a restart.
    listened_state_file: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct MusicConfig {
    /// Provider for `music.*` requests that name none.
    default_provider: String,
    fallback_providers: Vec<String>,
}

enum Msg {
    Api(ServerMsg),
    Maind(LinkEvent),
}

struct Daemon {
    api: Server,
    coord: Coordinator,
    visuals: visual::Visuals,
    listened: listened::Listened,
    music: Music,
    covers: covers::Covers,
    maind: Link,
    volume: Option<Value>,
    /// Only a device has speakers.
    output: Option<output::Output>,
}

fn err(e: coordinator::Error) -> RpcError {
    RpcError::refused(e.to_string())
}

impl Daemon {
    fn mirror_volume(&mut self, v: Value) {
        self.volume = Some(v.clone());
        self.api.emit("media.volume", v);
    }

    fn sync_volume(&self, client: u64) {
        self.api.subscribe(client, "media.volume");
        if let Some(v) = &self.volume {
            self.api.send_to(client, "media.volume", v.clone());
        }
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
                    self.api.send_to(
                        client,
                        "player.command",
                        json!({ "player": player, "cmd": cmd }),
                    );
                }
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
                        let now = Instant::now();
                        self.listened.observe(self.coord.active(), now);
                        if let Some(v) = self.visuals.changed(self.coord.active(), now) {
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
            if let Some(cmd) = p["cmd"]
                .as_str()
                .filter(|c| ls_media::TRANSPORT.contains(c))
            {
                let player = p["player"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| self.coord.active().map(|a| a.id.clone()));
                // Players without a catalog may implement parameterized commands directly.
                if let Some(target) = self.coord.players().find(|t| {
                    Some(&t.id) == player.as_ref() && t.client != 0 && t.caps.contains(cmd)
                }) {
                    return Some(music::Music::transport_params(cmd, p).map(|mut params| {
                        params.insert("cmd".into(), json!(cmd));
                        params.insert("player".into(), json!(target.id));
                        self.api
                            .send_to(target.client, "player.command", Value::Object(params));
                        Value::Null
                    }));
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
            "player.unregister" => {
                let player = p["player"]
                    .as_str()
                    .ok_or_else(|| RpcError::bad_params("missing player"))?;
                let fx = self.coord.end_session(client, player).map_err(err)?;
                self.covers.remove(player);
                self.run_effects(fx);
                if self.music.provider_of_player(player).is_some() {
                    let out = self.music.register(client, player, None);
                    self.run_music(out);
                }
                Ok(Value::Null)
            }
            "player.register" => {
                #[derive(Deserialize)]
                struct P {
                    player: String,
                    caps: BTreeSet<String>,
                    #[serde(flatten)]
                    policy: coordinator::Policy,
                }
                let block = p.get("provider").filter(|b| !b.is_null());
                let p: P = params(p)?;
                if p.player.trim().is_empty() {
                    return Err(RpcError::bad_params("missing player"));
                }
                if p.policy
                    .handoff
                    .is_some_and(|action| !p.caps.contains(action.command()))
                {
                    return Err(RpcError::bad_params(
                        "handoff requires a matching capability",
                    ));
                }
                if let Some(provider) = block {
                    self.music.validate_registration(&p.player, provider)?;
                }
                let fx = self.coord.register(client, &p.player, p.caps, p.policy);
                self.run_effects(fx);
                let out = self.music.register(client, &p.player, block);
                self.run_music(out);
                self.sync_volume(client);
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
                let mut p = p.clone();
                self.covers.publish(&mut p);
                // Present keys set the field, `null` clears it.
                let x = Extras {
                    source: p.get("source").cloned(),
                    app: p.get("app").cloned(),
                    context: p.get("context").cloned(),
                    item: p.get("item").cloned(),
                    queue: p.get("queue").cloned(),
                };
                let p: P = params(&p)?;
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
            "player.volume_request" if p.get("level").is_none() && p["muted"].is_boolean() => {
                self.maind
                    .notify("volume.mute", json!({"muted":p["muted"]}))?;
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
            "media.volume.sync" => {
                self.sync_volume(client);
                Ok(Value::Null)
            }
            "media.visual.sync" => {
                self.api
                    .send_to(client, "media.visual", self.visuals.snapshot());
                Ok(Value::Null)
            }
            "room.capture" | "room.get" | "room.set" | "room.sample" => self
                .output
                .as_mut()
                .ok_or_else(|| RpcError::refused("music output is disabled"))?
                .room(client, method, p, &self.api),
            "media.status" => {
                self.listened.observe(self.coord.active(), Instant::now());
                let mut status = self.coord.status();
                status["listened"] = json!(self.listened.artists());
                Ok(status)
            }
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
    let (tx, rx) = mpsc::channel();
    let api = match Server::bind(socket_path(services::MEDIAD), tx.clone(), Msg::Api) {
        Ok(s) => s,
        Err(e) => {
            log::error!("bind: {e}");
            std::process::exit(1);
        }
    };
    let maind = Link::spawn(
        "maind",
        socket_path(services::MAIND),
        vec!["volume.".into()],
        tx,
        Msg::Maind,
    );
    let output = (cfg.mode == HwMode::Device).then(|| {
        output::Output::start(cfg.music_output).unwrap_or_else(|e| {
            log::error!("music output: {e}");
            std::process::exit(1);
        })
    });
    let covers = covers::Covers::start().unwrap_or_else(|e| {
        log::error!("covers: {e}");
        std::process::exit(1);
    });
    let mut d = Daemon {
        output,
        api,
        coord: Coordinator::new(),
        visuals: visual::Visuals::default(),
        listened: listened::Listened::load(cfg.listened_state_file),
        music: Music::new(&cfg.music.default_provider),
        covers,
        maind,
        volume: None,
    };
    d.music.fallback_providers = cfg.music.fallback_providers;
    log::info!("mediad ready on {}", d.api.path().display());
    loop {
        let mut timeout = Duration::from_millis(500);
        if let Some(t) = d.music.next_deadline() {
            timeout = timeout.min(t.saturating_duration_since(Instant::now()));
        }
        match rx.recv_timeout(timeout) {
            Ok(Msg::Api(ServerMsg::Request { client, req })) => {
                if let Some(r) = d.handle(client, req.id, &req.method, &req.params) {
                    if let Err(e) = &r {
                        log::debug!("{} -> {e}", req.method);
                    }
                    d.api.reply(client, req.id, r);
                }
            }
            Ok(Msg::Api(ServerMsg::Disconnected(c))) => {
                if let Some(output) = &mut d.output {
                    if output.disconnect(c) {
                        d.api.emit("room.changed", output.status())
                    }
                }
                let out = d.music.client_gone(c, Instant::now());
                d.run_music(out);
                let fx = d.coord.client_gone(c);
                d.covers
                    .retain(|player| d.coord.players().any(|p| p.id == player));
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
            Ok(Msg::Maind(LinkEvent::Disconnected)) => d.volume = None,
            Ok(Msg::Maind(_)) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let out = d.music.tick(Instant::now());
        d.run_music(out);
        if let Some(output) = &mut d.output {
            output.sync(&d.coord, d.volume.as_ref(), &d.api);
        }
    }
}
