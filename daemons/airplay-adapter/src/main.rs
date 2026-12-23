//! AirPlay 2 is a transient player. The sender owns the queue. Only the worker
//! touches Shairport, its D-Bus interfaces and the cover cache.
mod backend;

use ls_hal::{HwMode, OutputPolicy};
use ls_ipc::{params, RpcError, RpcResult};
use ls_ipc::{services, socket_path, Link, LinkEvent, Server, ServerMsg};
use ls_media::{Metadata, PlayState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

enum Msg {
    Api(ServerMsg),
    Media(LinkEvent),
    Status(u64, Status),
    Volume(u64, u8),
}
pub const ID: &str = "airplay";
const DUCK: &str = "LS Duck AirPlay Playback Volume";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    mode: HwMode,
    outputs: OutputPolicy,
    pub enabled: bool,
    name: String,
    artwork_ip: IpAddr,
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 50
        && !name.contains('%')
        && !name.chars().any(char::is_control)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: HwMode::Sim,
            outputs: OutputPolicy::default(),
            enabled: false,
            name: "LibreStation".into(),
            artwork_ip: Ipv4Addr::LOCALHOST.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Status {
    ready: bool,
    shared_output: bool,
    error: Option<String>,
    session: Option<Session>,
}

impl Status {
    fn accepts_volume(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| matches!(s.state, PlayState::Playing | PlayState::Paused))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Session {
    state: PlayState,
    sender: Option<String>,
    stream: Option<String>,
    volume: Option<u8>,
    metadata: Metadata,
    position_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    Remote(&'static str),
    Disconnect,
    SyncVolume,
    Shuffle(bool),
    LoopStatus(&'static str),
}

impl Command {
    fn transport(cmd: &str) -> Option<Self> {
        Some(match cmd {
            "play" => Self::Remote("Play"),
            "pause" => Self::Remote("Pause"),
            "next" => Self::Remote("Next"),
            "previous" => Self::Remote("Previous"),
            "stop" => Self::Disconnect,
            _ => return None,
        })
    }

    fn queue_mode(cmd: &str, params: &Value) -> Result<Self, RpcError> {
        match cmd {
            "shuffle" => params["on"]
                .as_bool()
                .map(Self::Shuffle)
                .ok_or_else(|| RpcError::bad_params("shuffle takes on: bool")),
            "repeat" => Ok(Self::LoopStatus(match params["mode"].as_str() {
                Some("off") => "None",
                Some("one") => "Track",
                Some("all") => "Playlist",
                _ => return Err(RpcError::bad_params("repeat mode: off|all|one")),
            })),
            _ => Err(RpcError::bad_params(cmd)),
        }
    }
}

pub struct Receiver {
    status: Status,
    master: Option<u8>,
    requested: VecDeque<u8>,
    pending: Arc<Mutex<Option<u8>>>,
    commands: SyncSender<Command>,
    worker: thread::JoinHandle<()>,
}

impl Receiver {
    fn start(cfg: Config, epoch: u64, tx: Sender<Msg>) -> Option<Self> {
        if !cfg.enabled || cfg.mode != HwMode::Device || !cfg.outputs.audio {
            return None;
        }
        let (commands, rx) = mpsc::sync_channel(16);
        let pending = Arc::new(Mutex::new(None));
        let volume = Arc::clone(&pending);
        let worker = thread::spawn(move || backend::supervise(cfg, epoch, rx, tx, &volume));
        Some(Self {
            status: Status::default(),
            master: None,
            requested: VecDeque::new(),
            pending,
            commands,
            worker,
        })
    }

    pub fn mirror_volume(&mut self, v: &Value) {
        self.master = effective_volume(v);
        // maind emits volume.changed for each write, in order. Never echo
        // old slider positions while the phone is already sending new ones.
        if self.master.is_some() && self.requested.pop_front() == self.master {
            return;
        }
        // Hardware changes, clamps and a reconnect take precedence.
        self.requested.clear();
        self.sync_volume();
    }

    fn requested_volume(&mut self, level: u8) {
        self.pending.lock().unwrap().take();
        if self.requested.len() == 32 {
            self.requested.pop_front();
        }
        self.requested.push_back(level);
    }

    fn clear_volume(&mut self) {
        self.master = None;
        self.requested.clear();
        self.pending.lock().unwrap().take();
    }

    fn sync_volume(&self) {
        if let Some(level) = self.master.filter(|_| self.status.ready) {
            // Dragging the slider can outrun the AirPlay event channel. Keep
            // only the latest target, even when the command queue is full.
            if self.pending.lock().unwrap().replace(level).is_none() {
                let _ = self.commands.try_send(Command::SyncVolume);
            }
        }
    }

    fn send(&self, command: Command) -> Result<(), RpcError> {
        if self.status.session.is_none() {
            return Err(RpcError::refused("no AirPlay session"));
        }
        self.commands
            .try_send(command)
            .map_err(|_| RpcError::refused("AirPlay worker unavailable"))
    }

    pub fn shutdown(self) {
        drop(self.commands);
        let _ = self.worker.join();
    }
}

fn effective_volume(v: &Value) -> Option<u8> {
    let level = v["level"].as_u64()?.min(100) as u8;
    Some(if v["muted"].as_bool()? { 0 } else { level })
}

fn volume_request(level: u8) -> Value {
    if level == 0 {
        json!({"muted":true})
    } else {
        json!({"level":f32::from(level)/100., "muted":false})
    }
}

struct Adapter {
    api: Server,
    media: Link,
    tx: Sender<Msg>,
    path: PathBuf,
    cfg: Config,
    receiver: Option<Receiver>,
    epoch: u64,
}

impl Adapter {
    fn status(&self) -> Value {
        let status = self.receiver.as_ref().map(|r| &r.status);
        json!({"enabled": status.is_some(), "name":self.cfg.name,
            "ready":status.is_some_and(|s| s.ready),
            "error": if self.cfg.enabled && status.is_none() { Some("audio output disabled") }
                else { status.and_then(|s| s.error.as_deref()) },
            "session":status.and_then(|s| s.session.as_ref())})
    }

    fn settings(&self) -> Value {
        json!({"airplay_enabled":self.receiver.is_some(),"airplay_name":self.cfg.name})
    }

    fn change(&mut self, p: &Value) -> RpcResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Patch {
            airplay_enabled: Option<bool>,
            airplay_name: Option<String>,
        }
        let patch: Patch = params(p)?;
        let enabled = patch.airplay_enabled.unwrap_or(self.cfg.enabled);
        let name = patch.airplay_name.unwrap_or_else(|| self.cfg.name.clone());
        if !valid_name(&name) {
            return Err(RpcError::bad_params("invalid AirPlay name"));
        }
        if enabled && (self.cfg.mode != HwMode::Device || !self.cfg.outputs.audio) {
            return Err(RpcError::refused(
                "AirPlay requires device mode and audio output",
            ));
        }
        if enabled == self.cfg.enabled && name == self.cfg.name {
            return Ok(self.settings());
        }
        ls_ipc::save_settings(
            Some(&self.path),
            &[("name", json!(name)), ("enabled", json!(enabled))],
        )?;
        self.epoch += 1;
        if let Some(old) = self.receiver.take() {
            if old.status.session.is_some() {
                self.unregister();
            }
            old.shutdown();
        }
        self.cfg.name = name;
        self.cfg.enabled = enabled;
        self.receiver = Receiver::start(self.cfg.clone(), self.epoch, self.tx.clone());
        self.api.emit("airplay.changed", self.status());
        Ok(self.settings())
    }

    fn request(&mut self, method: &str, p: &Value) -> RpcResult {
        match method {
            "settings.get" => Ok(self.settings()),
            "settings.set" => self.change(p),
            "airplay.status" => Ok(self.status()),
            "airplay.volume" => {
                let level = p["level"]
                    .as_u64()
                    .filter(|v| *v <= 100)
                    .ok_or_else(|| RpcError::bad_params("level must be 0..100"))?;
                if !self
                    .receiver
                    .as_ref()
                    .is_some_and(|r| r.status.session.is_some())
                {
                    return Err(RpcError::refused("no AirPlay session"));
                }
                self.media
                    .call("player.volume_request", volume_request(level as u8))
            }
            _ => Err(RpcError::no_method(method)),
        }
    }

    fn unregister(&self) {
        let _ = self.media.notify("player.unregister", json!({"player":ID}));
    }

    fn publish(&self, register: bool) {
        let Some(receiver) = &self.receiver else {
            return;
        };
        let Some(s) = &receiver.status.session else {
            return;
        };
        let Some(g) = self.media.generation() else {
            return;
        };
        if register {
            let duck = self
                .cfg
                .outputs
                .mixer
                .then(|| json!({"control":DUCK,"max":255}));
            if let Err(e) = self.media.call_on(
                g,
                "player.register",
                json!({
                    "player":ID, "duck":duck, "transient":true, "handoff":"stop",
                    "shared_output":receiver.status.shared_output,
                    "caps":["play","pause","stop","next","previous","repeat","shuffle"]
                }),
            ) {
                log::warn!("player.register: {e}");
                self.media.reset(g);
                return;
            }
        }
        if let Err(e) = self.media.call_on(
            g,
            "player.update",
            json!({"player":ID,
            "state":s.state,"position_ms":s.position_ms,"metadata":s.metadata,
            "source":"app","app":"AirPlay"}),
        ) {
            log::warn!("player.update: {e}");
            self.media.reset(g);
        }
    }

    fn status_changed(&mut self, status: Status) {
        let Some(a) = self.receiver.as_mut() else {
            return;
        };
        let had = a.status.session.is_some();
        let has = status.session.is_some();
        let sync = had != has || (!a.status.accepts_volume() && status.accepts_volume());
        let became_ready = status.ready && !a.status.ready;
        a.status = status;
        if !a.status.accepts_volume() {
            a.requested.clear();
        }
        if became_ready {
            // Populate the volume advertised to the next sender before a player exists.
            let _ = self.media.notify("media.volume.sync", Value::Null);
        } else if sync {
            a.sync_volume();
        }
        self.api.emit("airplay.changed", self.status());
        if has {
            self.publish(!had);
        } else if had {
            self.unregister();
        }
    }

    fn on_message(&mut self, msg: Msg) {
        match msg {
            Msg::Api(ServerMsg::Request { client, req }) => {
                let result = self.request(&req.method, &req.params);
                self.api.reply(client, req.id, result);
            }
            Msg::Media(LinkEvent::Connected) => {
                if let Some(a) = &self.receiver {
                    if a.status.session.is_some() {
                        self.publish(true);
                    } else {
                        let _ = self.media.notify("media.volume.sync", Value::Null);
                    }
                }
            }
            Msg::Media(LinkEvent::Disconnected) => {
                if let Some(a) = &mut self.receiver {
                    a.clear_volume();
                }
            }
            Msg::Media(LinkEvent::Event(e)) => {
                let Some(a) = &mut self.receiver else { return };
                match e.event.as_str() {
                    "media.volume" => a.mirror_volume(&e.data),
                    "player.command" if e.data["player"] == ID => {
                        let cmd = e.data["cmd"].as_str().unwrap_or_default();
                        let result = Command::transport(cmd)
                            .map(Ok)
                            .unwrap_or_else(|| Command::queue_mode(cmd, &e.data))
                            .and_then(|c| a.send(c));
                        if let Err(e) = result {
                            log::warn!("AirPlay command: {e}");
                        }
                    }
                    _ => {}
                }
            }
            Msg::Status(epoch, s) if epoch == self.epoch => self.status_changed(s),
            Msg::Volume(epoch, level) if epoch == self.epoch => {
                let Some(a) = &mut self.receiver else { return };
                if a.status.accepts_volume()
                    && (!a.requested.is_empty() || a.master != Some(level))
                    && self
                        .media
                        .notify("player.volume_request", volume_request(level))
                        .is_ok()
                {
                    a.requested_volume(level);
                }
            }
            _ => {}
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    ls_ipc::init_logging("airplay-adapter");
    let path: PathBuf = std::env::args()
        .skip_while(|a| a != "--config")
        .nth(1)
        .ok_or("missing --config")?
        .into();
    let cfg: Config = serde_json::from_slice(&std::fs::read(&path)?)?;
    let (tx, rx) = mpsc::channel();
    let api = Server::bind(socket_path(services::AIRPLAY), tx.clone(), Msg::Api)?;
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let media = Link::spawn(
        "mediad",
        socket_path(services::MEDIAD),
        vec![],
        tx.clone(),
        Msg::Media,
    );
    let receiver = Receiver::start(cfg.clone(), 0, tx.clone());
    let mut adapter = Adapter {
        cfg,
        path,
        api,
        media,
        receiver,
        epoch: 0,
        tx,
    };
    while !STOP.load(Ordering::Relaxed) {
        if let Ok(msg) = rx.recv_timeout(Duration::from_millis(200)) {
            adapter.on_message(msg);
        }
    }
    if let Some(a) = adapter.receiver {
        a.shutdown();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_preserves_the_native_level_and_nonzero_unmutes() {
        assert_eq!(
            effective_volume(&json!({"level":42, "muted":true})),
            Some(0)
        );
        assert_eq!(
            effective_volume(&json!({"level":42, "muted":false})),
            Some(42)
        );
        assert_eq!(effective_volume(&Value::Null), None);
        assert_eq!(volume_request(0), json!({"muted":true}));
        assert_eq!(volume_request(42), json!({"level":0.42f32,"muted":false}));
    }

    fn receiver() -> (Receiver, mpsc::Receiver<Command>) {
        let (commands, rx) = mpsc::sync_channel(1);
        let a = Receiver {
            status: Status::default(),
            master: None,
            requested: VecDeque::new(),
            pending: Arc::default(),
            commands,
            worker: thread::spawn(|| {}),
        };
        (a, rx)
    }

    #[test]
    fn sender_drag_is_not_echoed_and_a_clamped_level_is_mirrored() {
        let (mut a, rx) = receiver();
        a.status.ready = true;
        for level in [39, 38, 37, 39] {
            a.requested_volume(level);
        }
        for level in [39, 38, 37, 39] {
            a.mirror_volume(&json!({"level":level,"muted":false}));
        }
        assert_eq!(a.master, Some(39));
        assert!(rx.try_recv().is_err());
        a.requested_volume(99);
        a.mirror_volume(&json!({"level":70,"muted":false}));
        assert_eq!(rx.try_recv().unwrap(), Command::SyncVolume);
        assert_eq!(a.pending.lock().unwrap().take(), Some(70));
        a.shutdown();
    }

    #[test]
    fn volume_survives_receiver_startup_and_coalesces_slider_updates() {
        let (mut a, rx) = receiver();
        a.mirror_volume(&json!({"level":18,"muted":false}));
        assert!(rx.try_recv().is_err());
        a.status.ready = true;
        a.sync_volume();
        assert_eq!(*a.pending.lock().unwrap(), Some(18));
        for level in 19..=41 {
            a.mirror_volume(&json!({"level":level,"muted":false}));
        }
        assert_eq!(rx.try_recv().unwrap(), Command::SyncVolume);
        assert_eq!(a.pending.lock().unwrap().take(), Some(41));
        assert!(rx.try_recv().is_err());
        a.shutdown();
    }

    #[test]
    fn shipped_receiver_is_off_and_requires_explicit_audio_permission() {
        let (tx, _) = mpsc::channel();
        let mut cfg: Config =
            serde_json::from_str(include_str!("../../../deploy/config/airplay.json")).unwrap();
        assert!(cfg.mode == HwMode::Device && cfg.outputs.audio && !cfg.enabled);
        assert!(Receiver::start(cfg.clone(), 0, tx.clone()).is_none());
        cfg.enabled = true;
        cfg.outputs.audio = false;
        assert!(Receiver::start(cfg, 0, tx).is_none());
    }

    #[test]
    fn queue_modes_use_mpris_values_and_require_explicit_parameters() {
        for (mode, expected) in [("off", "None"), ("one", "Track"), ("all", "Playlist")] {
            assert_eq!(
                Command::queue_mode("repeat", &json!({"mode":mode})).unwrap(),
                Command::LoopStatus(expected)
            );
        }
        assert_eq!(
            Command::queue_mode("shuffle", &json!({"on":false})).unwrap(),
            Command::Shuffle(false)
        );
        assert!(Command::queue_mode("shuffle", &json!({"on":"false"})).is_err());
        assert!(Command::queue_mode("repeat", &json!({"mode":"next"})).is_err());
    }

    #[test]
    fn transport_is_limited_to_the_allowed_methods() {
        for (cmd, method) in [
            ("play", "Play"),
            ("pause", "Pause"),
            ("next", "Next"),
            ("previous", "Previous"),
        ] {
            assert_eq!(Command::transport(cmd), Some(Command::Remote(method)));
        }
        assert_eq!(Command::transport("stop"), Some(Command::Disconnect));
        assert_eq!(Command::transport("Quit"), None);
    }
}
