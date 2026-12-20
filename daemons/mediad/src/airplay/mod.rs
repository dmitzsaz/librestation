//! AirPlay 2 is a transient player. The sender owns the queue. Only the worker
//! touches Shairport, its D-Bus interfaces and the cover cache.
mod backend;

use super::{coordinator, Daemon, DuckControl, Extras, Metadata, Msg, PlayState};
use ls_ipc::{params, RpcError, RpcResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

pub const CLIENT: u64 = u64::MAX - 1;
pub const ID: &str = "airplay";
const DUCK: &str = "LS Duck AirPlay Playback Volume";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    name: String,
    artwork_ip: IpAddr,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            name: "LibreStation".into(),
            artwork_ip: Ipv4Addr::LOCALHOST.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Status {
    ready: bool,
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
    name: String,
    mixer: bool,
    status: Status,
    master: Option<u8>,
    requested: VecDeque<u8>,
    pending: Arc<Mutex<Option<u8>>>,
    commands: SyncSender<Command>,
    worker: thread::JoinHandle<()>,
}

impl Receiver {
    pub fn start(cfg: Config, output: bool, mixer: bool, tx: Sender<Msg>) -> Option<Self> {
        if !cfg.enabled || !output {
            return None;
        }
        let (commands, rx) = mpsc::sync_channel(16);
        let name = cfg.name.clone();
        let pending = Arc::new(Mutex::new(None));
        let volume = Arc::clone(&pending);
        let worker = thread::spawn(move || backend::supervise(cfg, rx, tx, &volume));
        Some(Self {
            name,
            mixer,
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

    fn sync_volume(&self) {
        if let Some(level) = self.master.filter(|_| self.status.ready) {
            // Dragging the slider can outrun the AirPlay event channel. Keep
            // only the latest target, even when the command queue is full.
            if self.pending.lock().unwrap().replace(level).is_none() {
                let _ = self.commands.try_send(Command::SyncVolume);
            }
        }
    }

    pub fn queue_mode(&self, cmd: &str, params: &Value) -> RpcResult {
        self.send(Command::queue_mode(cmd, params)?)?;
        Ok(Value::Null)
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

fn volume_request(level: u8) -> (&'static str, Value) {
    if level == 0 {
        // Keep maind's previous level for a subsequent hardware unmute.
        ("volume.mute", json!({"muted":true}))
    } else {
        ("volume.set", json!({"level":level,"muted":false}))
    }
}

impl Daemon {
    pub fn airplay_status(&self) -> Value {
        let Some(a) = &self.airplay else {
            return json!({"enabled":false, "ready":false});
        };
        json!({"enabled":true, "name":a.name, "ready":a.status.ready,
            "error":a.status.error, "session":a.status.session})
    }

    pub fn airplay_volume(&self, p: &Value) -> RpcResult {
        #[derive(Deserialize)]
        struct Volume {
            level: u8,
        }
        let v: Volume = params(p)?;
        if v.level > 100 {
            return Err(RpcError::bad_params("level must be 0..100"));
        }
        let a = self
            .airplay
            .as_ref()
            .ok_or_else(|| RpcError::refused("AirPlay disabled"))?;
        if a.status.session.is_none() {
            return Err(RpcError::refused("no AirPlay session"));
        }
        let (method, params) = volume_request(v.level);
        self.maind.notify(method, params)?;
        Ok(Value::Null)
    }

    pub fn airplay_volume_request(&mut self, level: u8) {
        let Some(a) = &mut self.airplay else { return };
        // A sender may push its cached level during SETUP. The station
        // supplies the initial volume, including when it is muted.
        if !a.status.accepts_volume() || (a.requested.is_empty() && a.master == Some(level)) {
            return;
        }
        let (method, params) = volume_request(level);
        match self.maind.notify(method, params) {
            Ok(()) => a.requested_volume(level),
            Err(e) => log::warn!("AirPlay {method}: {e}"),
        }
    }

    pub fn airplay_command(&self, cmd: &str) -> Result<(), RpcError> {
        let command = Command::transport(cmd).ok_or_else(|| RpcError::bad_params(cmd))?;
        self.airplay
            .as_ref()
            .ok_or_else(|| RpcError::refused("AirPlay disabled"))?
            .send(command)
    }

    pub fn airplay_event(&mut self, status: Status) {
        let Some(a) = self.airplay.as_mut() else {
            return;
        };
        let had_session = a.status.session.is_some();
        let sync = status.ready
            && (!a.status.ready
                || had_session != status.session.is_some()
                || (!a.status.accepts_volume() && status.accepts_volume()));
        let mixer = a.mixer;
        a.status = status.clone();
        if !a.status.accepts_volume() {
            a.requested.clear();
        }
        if sync {
            a.sync_volume();
        }
        self.api.emit("airplay.changed", self.airplay_status());
        let Some(session) = status.session else {
            if had_session {
                if let Ok(fx) = self.coord.end_session(CLIENT, ID) {
                    self.run_effects(fx);
                }
            }
            return;
        };
        if !had_session {
            let duck = mixer.then(|| {
                self.ducker.register(DUCK, 255);
                DuckControl {
                    control: DUCK.into(),
                    max: 255,
                }
            });
            let caps = coordinator::COMMANDS
                .iter()
                .copied()
                .chain(["repeat", "shuffle"])
                .map(|s| s.to_string())
                .collect();
            let fx = self
                .coord
                .register(CLIENT, ID, caps, duck)
                .expect("internal AirPlay player");
            self.run_effects(fx);
            let extras = Extras {
                source: Some(json!("app")),
                app: Some(json!("AirPlay")),
                ..Default::default()
            };
            self.coord
                .update_extras(CLIENT, ID, extras)
                .expect("registered AirPlay player");
        }
        let fx = self
            .coord
            .update(
                CLIENT,
                ID,
                Some(session.state),
                Some(session.metadata),
                Some(session.position_ms),
            )
            .expect("registered AirPlay player");
        self.run_effects(fx);
    }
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
        assert_eq!(volume_request(0), ("volume.mute", json!({"muted":true})));
        assert_eq!(
            volume_request(42),
            ("volume.set", json!({"level":42,"muted":false}))
        );
    }

    fn receiver() -> (Receiver, mpsc::Receiver<Command>) {
        let (commands, rx) = mpsc::sync_channel(1);
        let a = Receiver {
            name: String::new(),
            mixer: true,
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
    fn receiver_requires_both_opt_in_and_audio_output() {
        let (tx, _) = mpsc::channel();
        let mut cfg = Config::default();
        assert!(Receiver::start(cfg.clone(), true, true, tx.clone()).is_none());
        cfg.enabled = true;
        assert!(Receiver::start(cfg, false, true, tx).is_none());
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
