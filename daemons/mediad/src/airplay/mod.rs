//! AirPlay 2 is a transient player. The sender owns the queue. Only the worker
//! touches Shairport, its D-Bus interfaces and the cover cache.
mod backend;

use super::{coordinator, Daemon, DuckControl, Extras, Metadata, Msg, PlayState};
use ls_ipc::{params, RpcError, RpcResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::mpsc::{self, Sender, SyncSender};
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
    Volume(u8),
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
        let worker = thread::spawn(move || backend::supervise(cfg, rx, tx));
        Some(Self {
            name,
            mixer,
            status: Status::default(),
            commands,
            worker,
        })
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
        self.airplay
            .as_ref()
            .ok_or_else(|| RpcError::refused("AirPlay disabled"))?
            .send(Command::Volume(v.level))?;
        Ok(Value::Null)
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
        let mixer = a.mixer;
        a.status = status.clone();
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
