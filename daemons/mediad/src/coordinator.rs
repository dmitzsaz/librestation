//! Pure media-coordination logic. Inputs are method calls; outputs are [`Effect`]s that the
//! daemon executes (send a command to a player's client, move a ducking control, ...).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayState {
    Idle,
    Stopped,
    Paused,
    Buffering,
    Playing,
}

impl PlayState {
    pub fn is_playing(self) -> bool {
        matches!(self, PlayState::Playing | PlayState::Buffering)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Stream-level attenuation of one player: an ALSA `softvol` control in front of `speakers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuckControl {
    pub control: String,
    #[serde(default = "full")]
    pub max: i64,
}

fn full() -> i64 {
    255
}

#[derive(Debug, Clone, Serialize)]
pub struct Player {
    pub id: String,
    /// IPC client of its adapter; 0 while the adapter is disconnected (the player is kept, so
    /// its ducking and a pending focus resume survive an adapter restart).
    #[serde(skip)]
    pub client: u64,
    pub caps: BTreeSet<String>,
    pub state: PlayState,
    pub metadata: Metadata,
    pub position_ms: Option<u64>,
    pub duck: Option<DuckControl>,
    /// Monotonic counter of the last transition to playing (for "most recent" policy).
    #[serde(skip)]
    pub played_seq: u64,
    /// Paused by an assistant focus and must be resumed on release.
    pub paused_by_focus: bool,
    /// Music extras (docs/music-api.md): `local` (our queue) or `app` (a phone casts) …
    #[serde(skip_serializing_if = "Value::is_null")]
    pub source: Value,
    /// … the casting app's name, the playing context (`Item`), the current item (`Item` with
    /// `ref`) and the local queue position `{index, length, shuffle, repeat}`.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub app: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub context: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub item: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub queue: Value,
}

/// Fields of `player.update` beyond state/metadata/position: `Some(Null)` clears one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Extras {
    pub source: Option<Value>,
    pub app: Option<Value>,
    pub context: Option<Value>,
    pub item: Option<Value>,
    pub queue: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusMode {
    /// Attenuate players at stream level, pause those without a duck control.
    Duck,
    /// Pause every playing player.
    Pause,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Event `player.command` to the player's client.
    Command {
        client: u64,
        player: String,
        cmd: String,
    },
    /// Ramp a ducking control to `fraction` of its max.
    Duck {
        control: String,
        max: i64,
        fraction: f32,
    },
    /// Ask maind to set the global volume (percent).
    SetVolume {
        level: u8,
        muted: Option<bool>,
    },
    Emit {
        event: String,
        data: Value,
    },
}

pub struct Coordinator {
    players: BTreeMap<String, Player>,
    focus: BTreeMap<u64, (String, FocusMode, u64)>,
    next_token: u64,
    seq: u64,
    pub duck_fraction: f32,
}

#[derive(Debug, PartialEq)]
pub enum Error {
    UnknownPlayer(String),
    NoPlayer,
    Unsupported(String, String),
    NotOwner(String),
    BadState(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UnknownPlayer(p) => write!(f, "unknown player {p}"),
            Error::NoPlayer => write!(f, "no player"),
            Error::Unsupported(p, c) => write!(f, "player {p} does not support {c}"),
            Error::NotOwner(p) => write!(f, "player {p} belongs to another client"),
            Error::BadState(s) => write!(f, "bad state {s}"),
        }
    }
}

pub const COMMANDS: &[&str] = &["play", "pause", "stop", "next", "previous"];

impl Coordinator {
    pub fn new(duck_fraction: f32) -> Self {
        Coordinator {
            players: BTreeMap::new(),
            focus: BTreeMap::new(),
            next_token: 1,
            seq: 0,
            duck_fraction,
        }
    }

    pub fn players(&self) -> impl Iterator<Item = &Player> {
        self.players.values()
    }

    /// Playing player with the most recent start; otherwise the most recently played one.
    pub fn active(&self) -> Option<&Player> {
        let live = || self.players.values().filter(|p| p.client != 0);
        let playing = live()
            .filter(|p| p.state.is_playing())
            .max_by_key(|p| p.played_seq);
        // Last resort, the only registered player: after a restart a paused receiver may not
        // report its state (TIDAL Connect does not replay it), but "play" still resumes it.
        let only = || {
            if live().count() == 1 {
                live().next()
            } else {
                None
            }
        };
        playing
            .or_else(|| {
                live()
                    .filter(|p| p.played_seq > 0)
                    .max_by_key(|p| p.played_seq)
            })
            .or_else(only)
    }

    pub fn status(&self) -> Value {
        let a = self.active();
        let field = |f: fn(&Player) -> &Value| a.map(f).cloned().unwrap_or(Value::Null);
        json!({
            "active": a.map(|p| p.id.clone()),
            "source": field(|p| &p.source),
            "app": field(|p| &p.app),
            "context": field(|p| &p.context),
            "item": field(|p| &p.item),
            "queue": field(|p| &p.queue),
            "players": self.players.values().collect::<Vec<_>>(),
            "focus": self.focus.values().map(|(app, mode, _)| json!({"app": app, "mode": mode})).collect::<Vec<_>>(),
        })
    }

    fn changed(&self, fx: &mut Vec<Effect>) {
        fx.push(Effect::Emit {
            event: "media.changed".into(),
            data: self.status(),
        });
    }

    pub fn register(
        &mut self,
        client: u64,
        id: &str,
        caps: BTreeSet<String>,
        duck: Option<DuckControl>,
    ) -> Result<Vec<Effect>, Error> {
        if let Some(p) = self.players.get(id) {
            if p.client != client {
                // A restarted adapter takes over its player.
                log::info!("player {id}: re-registered by a new client");
            }
        }
        let prev = self.players.remove(id);
        // A pause by an assistant focus that ended while the adapter was away: resume now.
        let resume = prev.as_ref().is_some_and(|p| p.paused_by_focus)
            && self.focus.is_empty()
            && caps.contains("play");
        let still_paused =
            prev.as_ref().is_some_and(|p| p.paused_by_focus) && !self.focus.is_empty();
        self.players.insert(
            id.to_string(),
            Player {
                id: id.to_string(),
                client,
                caps,
                state: prev.as_ref().map(|p| p.state).unwrap_or(PlayState::Idle),
                metadata: prev
                    .as_ref()
                    .map(|p| p.metadata.clone())
                    .unwrap_or_default(),
                position_ms: None,
                duck,
                played_seq: prev.as_ref().map(|p| p.played_seq).unwrap_or(0),
                paused_by_focus: still_paused,
                source: prev.as_ref().map(|p| p.source.clone()).unwrap_or_default(),
                app: prev.as_ref().map(|p| p.app.clone()).unwrap_or_default(),
                context: prev.as_ref().map(|p| p.context.clone()).unwrap_or_default(),
                item: prev.as_ref().map(|p| p.item.clone()).unwrap_or_default(),
                queue: prev.as_ref().map(|p| p.queue.clone()).unwrap_or_default(),
            },
        );
        let mut fx = Vec::new();
        if resume {
            fx.push(Effect::Command {
                client,
                player: id.to_string(),
                cmd: "play".into(),
            });
        }
        // Back while a focus is active and (still) playing — also when a pause sent before the
        // adapter dropped never arrived: duck or pause it like the others (the pending resume
        // is kept).
        if self.focus_mode().is_some() && self.players[id].state.is_playing() {
            fx.extend(self.apply_focus_to(id));
        }
        self.changed(&mut fx);
        Ok(fx)
    }

    /// A cast has ended. There is no queue to resume, even after a focus release.
    pub fn end_session(&mut self, client: u64, id: &str) -> Result<Vec<Effect>, Error> {
        self.owned(client, id)?;
        let mut fx = Vec::new();
        if let Some(d) = self.players.remove(id).and_then(|p| p.duck) {
            fx.push(Effect::Duck {
                control: d.control,
                max: d.max,
                fraction: 1.0,
            });
        }
        self.changed(&mut fx);
        Ok(fx)
    }

    /// A client went away. Its players stay (disconnected): the stream may well keep playing
    /// (TIDAL's receiver runs without its adapter), so its ducking is kept while a focus is
    /// active and restored with the focus, and a pending focus resume is handed to the adapter
    /// when it registers again.
    pub fn client_gone(&mut self, client: u64) -> Vec<Effect> {
        let mut gone = false;
        for p in self.players.values_mut().filter(|p| p.client == client) {
            p.client = 0;
            gone = true;
        }
        let mut fx = Vec::new();
        let had_focus = !self.focus.is_empty();
        self.focus.retain(|_, (_, _, c)| *c != client);
        if had_focus && self.focus.is_empty() {
            fx.extend(self.restore());
        }
        if gone {
            self.changed(&mut fx);
        }
        fx
    }

    fn owned(&mut self, client: u64, id: &str) -> Result<&mut Player, Error> {
        let p = self
            .players
            .get_mut(id)
            .ok_or_else(|| Error::UnknownPlayer(id.into()))?;
        if p.client != client {
            return Err(Error::NotOwner(id.into()));
        }
        Ok(p)
    }

    pub fn update(
        &mut self,
        client: u64,
        id: &str,
        state: Option<PlayState>,
        metadata: Option<Metadata>,
        position_ms: Option<u64>,
    ) -> Result<Vec<Effect>, Error> {
        let focus_mode = self.focus_mode();
        let duck_fraction = self.duck_fraction;
        self.seq += 1;
        let seq = self.seq;
        let p = self.owned(client, id)?;
        let starting = state.is_some_and(PlayState::is_playing) && !p.state.is_playing();
        let mut fx = Vec::new();
        if let Some(s) = state {
            if p.played_seq == 0 && matches!(s, PlayState::Paused | PlayState::Stopped) {
                // Restored paused (e.g. replayed after a mediad restart): still the player the
                // play button should resume.
                p.played_seq = seq;
            }
            if starting {
                p.played_seq = seq;
                p.paused_by_focus = false;
                // Started during an assistant focus: attenuate or pause it too.
                match (focus_mode, &p.duck) {
                    (Some(FocusMode::Duck), Some(d)) => fx.push(Effect::Duck {
                        control: d.control.clone(),
                        max: d.max,
                        fraction: duck_fraction,
                    }),
                    (Some(_), _) if p.caps.contains("pause") => {
                        p.paused_by_focus = true;
                        fx.push(Effect::Command {
                            client: p.client,
                            player: p.id.clone(),
                            cmd: "pause".into(),
                        });
                    }
                    _ => {}
                }
            }
            p.state = s;
        }
        if let Some(m) = metadata {
            p.metadata = m;
        }
        if position_ms.is_some() {
            p.position_ms = position_ms;
        }
        // These sources share the station speakers. Only a new start takes
        // them over, never a delayed position update from the previous source.
        const SOURCES: [&str; 3] = ["auvren", "tidal", "airplay"];
        if starting && SOURCES.contains(&id) {
            for other in SOURCES {
                if other != id
                    && self
                        .players
                        .get(other)
                        .is_some_and(|p| p.state.is_playing() || p.paused_by_focus)
                {
                    // A system audio stream may ignore remote Pause. Release its
                    // session locally so it cannot play over the incoming source.
                    let cmd = if other == "airplay" { "stop" } else { "pause" };
                    if let Ok(commands) = self.command(cmd, Some(other)) {
                        fx.extend(commands);
                    }
                }
            }
        }
        self.changed(&mut fx);
        Ok(fx)
    }

    /// Stores the music extras of a `player.update` (no event: `update` follows and emits).
    pub fn update_extras(&mut self, client: u64, id: &str, x: Extras) -> Result<(), Error> {
        let p = self.owned(client, id)?;
        for (slot, v) in [
            (&mut p.source, x.source),
            (&mut p.app, x.app),
            (&mut p.context, x.context),
            (&mut p.item, x.item),
            (&mut p.queue, x.queue),
        ] {
            if let Some(v) = v {
                *slot = v;
            }
        }
        Ok(())
    }

    /// User/assistant command. `play_pause` toggles the active player.
    pub fn command(&mut self, cmd: &str, player: Option<&str>) -> Result<Vec<Effect>, Error> {
        let target = match player {
            Some(id) => self
                .players
                .get(id)
                .ok_or_else(|| Error::UnknownPlayer(id.into()))?,
            None => self.active().ok_or(Error::NoPlayer)?,
        };
        if target.client == 0 {
            return Err(Error::BadState(format!(
                "player {} is disconnected",
                target.id
            )));
        }
        let cmd = match cmd {
            "play_pause" => {
                if target.state.is_playing() {
                    "pause"
                } else {
                    "play"
                }
            }
            c if COMMANDS.contains(&c) => c,
            c => return Err(Error::Unsupported(target.id.clone(), c.into())),
        };
        if !target.caps.contains(cmd) {
            return Err(Error::Unsupported(target.id.clone(), cmd.into()));
        }
        let fx = vec![Effect::Command {
            client: target.client,
            player: target.id.clone(),
            cmd: cmd.into(),
        }];
        // A manual command overrides a pending focus resume.
        let id = target.id.clone();
        if let Some(p) = self.players.get_mut(&id) {
            p.paused_by_focus = false;
        }
        Ok(fx)
    }

    fn focus_mode(&self) -> Option<FocusMode> {
        if self.focus.is_empty() {
            None
        } else if self.focus.values().any(|(_, m, _)| *m == FocusMode::Pause) {
            Some(FocusMode::Pause)
        } else {
            Some(FocusMode::Duck)
        }
    }

    pub fn acquire_focus(&mut self, client: u64, app: &str, mode: FocusMode) -> (u64, Vec<Effect>) {
        let token = self.next_token;
        self.next_token += 1;
        let before = self.focus_mode();
        self.focus.insert(token, (app.to_string(), mode, client));
        let mut fx = Vec::new();
        if before != self.focus_mode() {
            fx.extend(self.apply_focus());
        }
        self.changed(&mut fx);
        (token, fx)
    }

    /// Only the connection that acquired a token may release it (a stale token from before a
    /// restart must not drop someone else's focus).
    pub fn release_focus(&mut self, client: u64, token: u64) -> Result<Vec<Effect>, Error> {
        if !self.focus.get(&token).is_some_and(|f| f.2 == client) {
            return Err(Error::BadState(format!("focus token {token}")));
        }
        self.focus.remove(&token);
        let mut fx = if self.focus.is_empty() {
            self.restore()
        } else {
            self.apply_focus()
        };
        self.changed(&mut fx);
        Ok(fx)
    }

    fn apply_focus(&mut self) -> Vec<Effect> {
        let ids: Vec<String> = self.players.keys().cloned().collect();
        ids.iter().flat_map(|id| self.apply_focus_to(id)).collect()
    }

    /// Ducks or pauses one playing player according to the current focus.
    fn apply_focus_to(&mut self, id: &str) -> Vec<Effect> {
        let mode = self.focus_mode();
        let mut fx = Vec::new();
        if let Some(p) = self.players.get_mut(id) {
            if !p.state.is_playing() {
                return fx;
            }
            match (mode, &p.duck) {
                (Some(FocusMode::Duck), Some(d)) => fx.push(Effect::Duck {
                    control: d.control.clone(),
                    max: d.max,
                    fraction: self.duck_fraction,
                }),
                (Some(_), _) if p.caps.contains("pause") && p.client != 0 => {
                    if let Some(d) = &p.duck {
                        fx.push(Effect::Duck {
                            control: d.control.clone(),
                            max: d.max,
                            fraction: 1.0,
                        });
                    }
                    p.paused_by_focus = true;
                    fx.push(Effect::Command {
                        client: p.client,
                        player: p.id.clone(),
                        cmd: "pause".into(),
                    });
                }
                _ => {}
            }
        }
        fx
    }

    fn restore(&mut self) -> Vec<Effect> {
        let mut fx = Vec::new();
        for p in self.players.values_mut() {
            if let Some(d) = &p.duck {
                fx.push(Effect::Duck {
                    control: d.control.clone(),
                    max: d.max,
                    fraction: 1.0,
                });
            }
            // A disconnected player keeps its pending resume until it registers again.
            if p.paused_by_focus && p.client != 0 {
                p.paused_by_focus = false;
                if p.caps.contains("play") {
                    fx.push(Effect::Command {
                        client: p.client,
                        player: p.id.clone(),
                        cmd: "play".into(),
                    });
                }
            }
        }
        fx
    }

    /// Volume requested by a player (e.g. the TIDAL app slider), 0..1.
    pub fn volume_request(&self, level: f32, muted: Option<bool>) -> Vec<Effect> {
        vec![Effect::SetVolume {
            level: (level.clamp(0.0, 1.0) * 100.0).round() as u8,
            muted,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> BTreeSet<String> {
        ["play", "pause", "next", "previous", "stop"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn duck() -> Option<DuckControl> {
        Some(DuckControl {
            control: "LS Duck TIDAL Playback Volume".into(),
            max: 255,
        })
    }

    fn cmds(fx: &[Effect]) -> Vec<(String, String)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Command { player, cmd, .. } => Some((player.clone(), cmd.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn active_player_and_play_pause() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), duck()).unwrap();
        c.register(2, "radio", caps(), None).unwrap();
        assert_eq!(c.command("play_pause", None), Err(Error::NoPlayer)); // two, none ever played
        c.update(2, "radio", Some(PlayState::Playing), None, None)
            .unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        assert_eq!(c.active().unwrap().id, "tidal");
        assert_eq!(
            cmds(&c.command("play_pause", None).unwrap()),
            vec![("tidal".into(), "pause".into())]
        );
        c.update(1, "tidal", Some(PlayState::Paused), None, None)
            .unwrap();
        // radio still playing → it is active now
        assert_eq!(c.active().unwrap().id, "radio");
        c.update(2, "radio", Some(PlayState::Stopped), None, None)
            .unwrap();
        // nothing playing → most recently played (tidal) gets "play"
        assert_eq!(
            cmds(&c.command("play_pause", None).unwrap()),
            vec![("tidal".into(), "play".into())]
        );
        assert!(c.update(2, "tidal", None, None, None).is_err()); // not the owner
    }

    #[test]
    fn station_sources_pause_each_other_only_on_start() {
        let mut c = Coordinator::new(0.5);
        c.register(1, "tidal", caps(), duck()).unwrap();
        c.register(2, "auvren", caps(), None).unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        let fx = c
            .update(2, "auvren", Some(PlayState::Buffering), None, None)
            .unwrap();
        assert_eq!(cmds(&fx), vec![("tidal".into(), "pause".into())]);
        let stale = c
            .update(1, "tidal", Some(PlayState::Playing), None, Some(10))
            .unwrap();
        assert!(cmds(&stale).is_empty());
        c.update(1, "tidal", Some(PlayState::Paused), None, None)
            .unwrap();
        c.update(2, "auvren", Some(PlayState::Playing), None, None)
            .unwrap();
        let (token, _) = c.acquire_focus(7, "assistant", FocusMode::Duck);
        c.update(2, "auvren", Some(PlayState::Paused), None, None)
            .unwrap();
        let fx = c
            .update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        assert_eq!(cmds(&fx), vec![("auvren".into(), "pause".into())]);
        assert!(cmds(&c.release_focus(7, token).unwrap()).is_empty());
    }

    #[test]
    fn airplay_takes_focus_and_releases_the_speakers_on_handoff() {
        for source in ["auvren", "tidal"] {
            let mut c = Coordinator::new(0.5);
            c.register(1, source, caps(), None).unwrap();
            c.register(2, "airplay", caps(), duck()).unwrap();
            c.update(1, source, Some(PlayState::Playing), None, None)
                .unwrap();
            let fx = c
                .update(2, "airplay", Some(PlayState::Playing), None, None)
                .unwrap();
            assert_eq!(cmds(&fx), [(source.into(), "pause".into())]);
            c.update(1, source, Some(PlayState::Paused), None, None)
                .unwrap();
            assert_eq!(c.active().unwrap().id, "airplay");
            let (token, fx) = c.acquire_focus(9, "llmd", FocusMode::Duck);
            assert!(fx
                .iter()
                .any(|e| matches!(e, Effect::Duck { fraction: 0.5, .. })));
            c.release_focus(9, token).unwrap();
            let fx = c
                .update(1, source, Some(PlayState::Playing), None, None)
                .unwrap();
            assert_eq!(cmds(&fx), [("airplay".into(), "stop".into())]);
            let stale = c
                .update(2, "airplay", Some(PlayState::Playing), None, Some(1))
                .unwrap();
            assert!(cmds(&stale).is_empty());
            assert!(c.end_session(1, "airplay").is_err());
            c.end_session(2, "airplay").unwrap();
            assert_eq!(c.active().unwrap().id, source);
            assert_eq!(c.players().count(), 1);
        }
    }

    #[test]
    fn disconnected_sender_cannot_resume_after_a_focus_pause() {
        let mut c = Coordinator::new(0.5);
        c.register(1, "tidal", caps(), None).unwrap();
        c.register(2, "airplay", caps(), None).unwrap();
        c.update(2, "airplay", Some(PlayState::Playing), None, None)
            .unwrap();
        let (token, _) = c.acquire_focus(9, "llmd", FocusMode::Pause);
        c.end_session(2, "airplay").unwrap();
        assert!(cmds(&c.release_focus(9, token).unwrap()).is_empty());
        assert_eq!(c.active().unwrap().id, "tidal");
    }

    #[test]
    fn duck_focus_and_restore() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), duck()).unwrap();
        c.register(2, "radio", caps(), None).unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        c.update(2, "radio", Some(PlayState::Playing), None, None)
            .unwrap();
        let (tok, fx) = c.acquire_focus(9, "llmd", FocusMode::Duck);
        assert!(fx.contains(&Effect::Duck {
            control: "LS Duck TIDAL Playback Volume".into(),
            max: 255,
            fraction: 0.25
        }));
        // radio has no duck control → paused
        assert_eq!(cmds(&fx), vec![("radio".into(), "pause".into())]);
        c.update(2, "radio", Some(PlayState::Paused), None, None)
            .unwrap();
        assert!(c.release_focus(10, tok).is_err()); // not the owner
        let fx = c.release_focus(9, tok).unwrap();
        assert!(fx.contains(&Effect::Duck {
            control: "LS Duck TIDAL Playback Volume".into(),
            max: 255,
            fraction: 1.0
        }));
        assert_eq!(cmds(&fx), vec![("radio".into(), "play".into())]);
    }

    #[test]
    fn manual_pause_during_focus_is_not_undone() {
        let mut c = Coordinator::new(0.25);
        c.register(2, "radio", caps(), None).unwrap();
        c.update(2, "radio", Some(PlayState::Playing), None, None)
            .unwrap();
        let (tok, _) = c.acquire_focus(9, "llmd", FocusMode::Pause);
        c.update(2, "radio", Some(PlayState::Paused), None, None)
            .unwrap();
        // User says "pause" while the assistant speaks: stays paused afterwards.
        c.command("pause", Some("radio")).unwrap();
        assert!(cmds(&c.release_focus(9, tok).unwrap()).is_empty());
    }

    #[test]
    fn assistant_crash_releases_focus() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), duck()).unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        c.acquire_focus(9, "llmd", FocusMode::Duck);
        let fx = c.client_gone(9);
        assert!(fx.contains(&Effect::Duck {
            control: "LS Duck TIDAL Playback Volume".into(),
            max: 255,
            fraction: 1.0
        }));
    }

    #[test]
    fn adapter_restart_keeps_duck_and_pending_resume() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), duck()).unwrap();
        c.register(2, "radio", caps(), None).unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        c.update(2, "radio", Some(PlayState::Playing), None, None)
            .unwrap();
        let (tok, _) = c.acquire_focus(9, "llmd", FocusMode::Duck); // radio paused by focus
        c.update(2, "radio", Some(PlayState::Paused), None, None)
            .unwrap();
        // Both adapters drop: the TIDAL stream stays ducked while the focus lasts.
        let fx = c.client_gone(1);
        assert!(!fx.iter().any(|e| matches!(e, Effect::Duck { .. })));
        c.client_gone(2);
        assert_eq!(c.command("play_pause", None).unwrap_err(), Error::NoPlayer);
        // Focus ends while radio's adapter is away: the duck is restored, the resume waits.
        let fx = c.release_focus(9, tok).unwrap();
        assert!(fx.contains(&Effect::Duck {
            control: "LS Duck TIDAL Playback Volume".into(),
            max: 255,
            fraction: 1.0
        }));
        assert!(cmds(&fx).is_empty());
        assert_eq!(
            cmds(&c.register(3, "radio", caps(), None).unwrap()),
            vec![("radio".into(), "play".into())]
        );
    }

    #[test]
    fn player_returning_during_focus_is_paused() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), None).unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        c.client_gone(1);
        let (tok, _) = c.acquire_focus(9, "llmd", FocusMode::Pause);
        assert_eq!(
            cmds(&c.register(2, "tidal", caps(), None).unwrap()),
            vec![("tidal".into(), "pause".into())]
        );
        assert_eq!(
            cmds(&c.release_focus(9, tok).unwrap()),
            vec![("tidal".into(), "play".into())]
        );
    }

    #[test]
    fn sole_silent_player_takes_the_play_button() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), None).unwrap(); // no state report at all
        assert_eq!(
            cmds(&c.command("play_pause", None).unwrap()),
            vec![("tidal".into(), "play".into())]
        );
    }

    #[test]
    fn pause_lost_with_the_adapter_is_sent_again() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), None).unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        let (tok, fx) = c.acquire_focus(9, "llmd", FocusMode::Pause);
        assert_eq!(cmds(&fx), vec![("tidal".into(), "pause".into())]);
        c.client_gone(1); // pause never delivered, still playing
        assert_eq!(
            cmds(&c.register(2, "tidal", caps(), None).unwrap()),
            vec![("tidal".into(), "pause".into())]
        );
        assert_eq!(
            cmds(&c.release_focus(9, tok).unwrap()),
            vec![("tidal".into(), "play".into())]
        );
    }

    #[test]
    fn restored_paused_player_takes_the_play_button() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), None).unwrap();
        c.update(1, "tidal", Some(PlayState::Paused), None, None)
            .unwrap();
        assert_eq!(
            cmds(&c.command("play_pause", None).unwrap()),
            vec![("tidal".into(), "play".into())]
        );
    }

    #[test]
    fn extras_show_in_status_and_survive_reregistration() {
        let mut c = Coordinator::new(0.25);
        c.register(1, "tidal", caps(), None).unwrap();
        c.update_extras(
            1,
            "tidal",
            Extras {
                source: Some(json!("local")),
                item: Some(json!({"ref": "tidal:track:1"})),
                ..Default::default()
            },
        )
        .unwrap();
        c.update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        let s = c.status();
        assert_eq!(s["source"], "local");
        assert_eq!(s["item"]["ref"], "tidal:track:1");
        assert_eq!(s["context"], Value::Null);
        c.register(2, "tidal", caps(), None).unwrap();
        assert_eq!(c.status()["item"]["ref"], "tidal:track:1");
        c.update_extras(
            2,
            "tidal",
            Extras {
                item: Some(Value::Null),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(c.status()["item"], Value::Null);
        assert!(c.update_extras(1, "tidal", Extras::default()).is_err());
    }

    #[test]
    fn player_starting_during_focus_is_ducked() {
        let mut c = Coordinator::new(0.3);
        c.register(1, "tidal", caps(), duck()).unwrap();
        c.acquire_focus(9, "llmd", FocusMode::Duck);
        let fx = c
            .update(1, "tidal", Some(PlayState::Playing), None, None)
            .unwrap();
        assert!(fx
            .iter()
            .any(|e| matches!(e, Effect::Duck { fraction, .. } if (*fraction - 0.3).abs() < 1e-6)));
    }
}
