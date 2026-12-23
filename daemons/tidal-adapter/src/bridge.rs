//! Translation between spkcon messages and the mediad player contract (pure, testable).
//!
//! Besides playback state it serves the `tidal` music provider: mediad's
//! `provider.request {rid, method, params}` becomes a receiver command with our own
//! `requestId`, its `notifyCommandResult` goes back as `provider.reply {rid, ...}`.

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const PLAYER: &str = "tidal";
/// Provider name in mediad (prefix of every `ref` the receiver hands out).
pub const PROVIDER: &str = "tidal";
/// The controller socket may accept connections before the receiver's event loop starts.
const CAPS_RETRY: Duration = Duration::from_secs(2);
const MAX_CAPS_RETRY: Duration = Duration::from_secs(30);
/// Deadline when mediad gives none, and the most it may ask for.
const DEFAULT_DEADLINE: Duration = Duration::from_secs(12);
const MAX_DEADLINE: Duration = Duration::from_secs(60);

/// What the receiver can do for the music provider.
#[derive(Debug, Clone, PartialEq)]
enum Caps {
    /// Receiver not connected.
    Down,
    /// One read-only probe per connection. Retransmit with the same ID so
    /// the first valid answer wins even if it arrived after a retry.
    Probing {
        request_id: i64,
        retry_at: Instant,
        interval: Duration,
    },
    /// The receiver explicitly rejected the probe or returned incompatible capabilities.
    Outdated,
    Ready {
        kinds: Value,
        features: Value,
    },
}

/// A provider request in flight at the receiver.
#[derive(Debug, Clone)]
struct InFlight {
    rid: u64,
    deadline: Instant,
    /// The mediad connection that asked: rids restart with a new mediad.
    generation: u64,
}

/// How long the receiver may take to decide a cancellation mediad waits for.
const CANCEL_DEADLINE: Duration = Duration::from_secs(4);

fn provider_error(reason: &str, message: &str, retryable: bool) -> Value {
    json!({ "reason": reason, "message": message, "retryable": retryable })
}

/// mediad method → receiver command.
fn tcng_command(method: &str) -> Option<&'static str> {
    Some(match method {
        "search" => "search",
        "get" => "getItem",
        "list" => "listItems",
        "play" => "playContent",
        "enqueue" => "enqueue",
        "queue" => "getQueue",
        "like" => "setFavorite",
        "seek" | "restart" => "seek",
        "shuffle" => "shuffle",
        "repeat" => "repeat",
        _ => return None,
    })
}

/// The current item for mediad: the receiver's full `Item` for our local queue, otherwise
/// (a phone casts) a minimal one built from the media info.
pub fn item_of(media_info: &Value) -> Value {
    if media_info["item"].is_object() {
        return media_info["item"].clone();
    }
    let m = &media_info["metadata"];
    let id = match &media_info["mediaId"] {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Value::Null,
    };
    // mediaType 0 = track (1 = video); refs exist for tracks only.
    if media_info["mediaType"].as_i64().unwrap_or(0) != 0 {
        return Value::Null;
    }
    let title = m["title"].as_str().unwrap_or("");
    let artists: Vec<&str> = m["artists"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let display = if artists.is_empty() {
        title.to_string()
    } else {
        format!("{title} — {}", artists.join(", "))
    };
    let mut item = json!({
        "ref": format!("{PROVIDER}:track:{id}"),
        "kind": "track",
        "title": title,
        "display": display,
        "artists": artists.iter().map(|a| json!({ "name": a })).collect::<Vec<_>>(),
        "available": true,
    });
    if let Some(a) = m["albumTitle"].as_str() {
        item["album"] = json!({ "title": a });
    }
    if let Some(d) = m["duration"].as_u64() {
        item["duration_ms"] = json!(d);
    }
    if let Some(u) = metadata(media_info)["art_url"].as_str() {
        item["image"] = json!(u);
    }
    item
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Request to mediad.
    Mediad { method: &'static str, params: Value },
    /// Packet to the receiver.
    Tcng(Value),
}

pub struct Bridge {
    next_request: i64,
    /// Forward the app's volume slider to the global volume (receiver started with `--volume off`).
    pub forward_app_volume: bool,
    pub duck_control: Option<String>,
    pub shared_output: bool,
    /// Latest player state/position/metadata sent to mediad, replayed when mediad reconnects.
    player: serde_json::Map<String, Value>,
    /// Latest global volume from mediad (`media.volume`), sent to every new receiver connection.
    volume: Option<Value>,
    caps: Caps,
    /// Receiver `requestId` → mediad request.
    in_flight: HashMap<i64, InFlight>,
    /// Bumped whenever the mediad connection goes away.
    mediad_generation: u64,
    /// Initial status is useful until a fresher session notification or disconnect.
    status_probe: Option<i64>,
}

fn state_of(player_state: &str) -> &'static str {
    match player_state {
        "PLAYING" => "playing",
        "PAUSED" => "paused",
        "BUFFERING" => "buffering",
        "STOPPED" => "stopped",
        _ => "idle",
    }
}

/// `mediaInfo.metadata` → mediad metadata.
pub fn metadata(media_info: &Value) -> Value {
    let m = &media_info["metadata"];
    let artists: Vec<&str> = m["artists"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    // Largest image by width (sizes are keys of an object).
    let art = m["images"].as_object().and_then(|imgs| {
        imgs.values()
            .filter_map(|i| Some((i["width"].as_i64().unwrap_or(0), i["url"].as_str()?)))
            .max_by_key(|(w, _)| *w)
            .map(|(_, u)| u.to_string())
    });
    let mut out = json!({});
    if let Some(t) = m["title"].as_str() {
        out["title"] = json!(t);
    }
    if !artists.is_empty() {
        out["artist"] = json!(artists.join(", "));
    }
    if let Some(a) = m["albumTitle"].as_str() {
        out["album"] = json!(a);
    }
    if let Some(u) = art {
        out["art_url"] = json!(u);
    }
    if let Some(d) = m["duration"].as_u64() {
        out["duration_ms"] = json!(d);
    }
    out
}

impl Bridge {
    pub fn new(forward_app_volume: bool, duck_control: Option<String>) -> Self {
        Bridge {
            next_request: 1,
            forward_app_volume,
            duck_control,
            shared_output: false,
            player: Default::default(),
            volume: None,
            caps: Caps::Down,
            in_flight: HashMap::new(),
            mediad_generation: 0,
            status_probe: None,
        }
    }

    fn request_id(&mut self) -> i64 {
        let id = self.next_request;
        self.next_request += 1;
        id
    }

    /// Registration sent whenever mediad (re)connects or the provider's state changes.
    pub fn register(&self) -> Action {
        let mut p = json!({ "player": PLAYER, "handoff":"pause", "shared_output": self.shared_output,
            "caps": ["play", "pause", "stop", "next", "previous"] });
        if let Some(c) = &self.duck_control {
            p["duck"] = json!({ "control": c, "max": 255 });
        }
        p["provider"] = match &self.caps {
            Caps::Ready { kinds, features } => {
                // Expand receiver capability groups into individual player commands.
                let mut commands: Vec<_> = features
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                for (group, command) in [
                    ("seek", "restart"),
                    ("queue", "shuffle"),
                    ("queue", "repeat"),
                ] {
                    if commands.contains(&group) && !commands.contains(&command) {
                        commands.push(command);
                    }
                }
                let mut provider = json!({ "name": PROVIDER, "kinds": kinds, "features": commands, "status": "ok" });
                if commands.contains(&"list") {
                    provider["library"] = json!({
                        "favorite_tracks":"tidal:favorites:tracks",
                        "favorite_albums":"tidal:favorites:albums",
                        "favorite_artists":"tidal:favorites:artists",
                        "favorite_playlists":"tidal:favorites:playlists",
                        "favorite_mixes":"tidal:favorites:mixes",
                        "playlists":"tidal:my:playlists",
                        "mixes":"tidal:my:mixes"
                    });
                }
                provider
            }
            Caps::Outdated => {
                json!({ "name": PROVIDER, "kinds": [], "features": [], "status": "outdated" })
            }
            Caps::Down | Caps::Probing { .. } => {
                json!({ "name": PROVIDER, "kinds": [], "features": [], "status": "down" })
            }
        };
        Action::Mediad {
            method: "player.register",
            params: p,
        }
    }

    #[cfg(test)]
    fn register_params(&self) -> Value {
        match self.register() {
            Action::Mediad { params, .. } => params,
            _ => unreachable!(),
        }
    }

    /// Earliest deadline the main loop must wake up for.
    pub fn next_deadline(&self) -> Option<Instant> {
        let caps = match self.caps {
            Caps::Probing { retry_at, .. } => Some(retry_at),
            _ => None,
        };
        caps.into_iter()
            .chain(self.in_flight.values().map(|f| f.deadline))
            .min()
    }

    fn capabilities(request_id: i64) -> Action {
        Action::Tcng(json!({ "command": "getCapabilities", "requestId": request_id }))
    }

    /// Retry discovery only. Never replay a user's playback or queue commands.
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        if let Caps::Probing {
            request_id,
            retry_at,
            interval,
        } = &mut self.caps
        {
            if now >= *retry_at {
                if *interval == CAPS_RETRY {
                    log::info!("waiting for receiver capabilities, retrying discovery");
                }
                *interval = (*interval * 2).min(MAX_CAPS_RETRY);
                *retry_at = now + *interval;
                out.push(Self::capabilities(*request_id));
            }
        }
        let late: Vec<i64> = self
            .in_flight
            .iter()
            .filter(|(_, f)| f.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in late {
            let f = self.in_flight.remove(&id).unwrap();
            let cancel = self.request_id();
            out.push(Action::Tcng(
                json!({ "command": "cancel", "requestId": cancel, "target": id }),
            ));
            out.push(Self::reply_error(
                f.rid,
                provider_error("timeout", "the receiver did not answer in time", true),
            ));
        }
        out
    }

    fn reply_error(rid: u64, error: Value) -> Action {
        Action::Mediad {
            method: "provider.reply",
            params: json!({ "rid": rid, "error": error }),
        }
    }

    /// `provider.request` from mediad.
    fn provider_request(&mut self, data: &Value, now: Instant) -> Vec<Action> {
        let Some(rid) = data["rid"].as_u64() else {
            return vec![];
        };
        let method = data["method"].as_str().unwrap_or("");
        match &self.caps {
            Caps::Ready { .. } => {}
            Caps::Outdated => {
                return vec![Self::reply_error(
                    rid,
                    provider_error(
                        "provider_outdated",
                        "the receiver has no music commands",
                        false,
                    ),
                )]
            }
            _ => {
                return vec![Self::reply_error(
                    rid,
                    provider_error(
                        "provider_unavailable",
                        "the TIDAL receiver is not connected",
                        true,
                    ),
                )]
            }
        }
        let Some(command) = tcng_command(method) else {
            return vec![Self::reply_error(
                rid,
                provider_error("not_supported", &format!("unknown method {method}"), false),
            )];
        };
        let mut packet: Map<String, Value> = match &data["params"] {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        packet.remove("provider");
        packet.remove("wait");
        if method == "restart" {
            packet.clear();
            packet.insert("position_ms".into(), json!(0));
        }
        let id = self.request_id();
        packet.insert("command".into(), json!(command));
        packet.insert("requestId".into(), json!(id));
        let wait = data["deadline_ms"]
            .as_u64()
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_DEADLINE)
            .min(MAX_DEADLINE);
        self.in_flight.insert(
            id,
            InFlight {
                rid,
                deadline: now + wait,
                generation: self.mediad_generation,
            },
        );
        vec![Action::Tcng(Value::Object(packet))]
    }

    /// `notifyCommandResult` from the receiver.
    fn command_result(&mut self, msg: &Value) -> Vec<Action> {
        let Some(id) = msg["requestId"].as_i64() else {
            return vec![];
        };
        if self.status_probe == Some(id) {
            self.status_probe = None;
            return self.hydrate(msg);
        }
        if let Caps::Probing { request_id, .. } = self.caps {
            if request_id == id {
                let r = &msg["result"];
                let features = r["features"].clone();
                self.caps = if msg["ok"].as_bool() == Some(true) && features.is_array() {
                    log::info!("receiver music protocol {}: {features}", r["protocol"]);
                    Caps::Ready {
                        kinds: if r["kinds"].is_array() {
                            r["kinds"].clone()
                        } else {
                            json!([])
                        },
                        features,
                    }
                } else if msg["ok"] == true || msg["error"]["reason"] == "not_supported" {
                    log::warn!("receiver does not support the music protocol");
                    Caps::Outdated
                } else {
                    return vec![]; // transient error, retry at the scheduled time
                };
                return vec![self.register()];
            }
        }
        let Some(f) = self.in_flight.remove(&id) else {
            return vec![]; // cancelled or timed out
        };
        if f.generation != self.mediad_generation {
            return vec![]; // for a mediad that is gone: its rid may name a new request now
        }
        if msg["ok"].as_bool() == Some(true) {
            vec![Action::Mediad {
                method: "provider.reply",
                params: json!({ "rid": f.rid, "result": msg["result"] }),
            }]
        } else {
            let e = &msg["error"];
            let mut err = provider_error(
                e["reason"].as_str().unwrap_or("provider_error"),
                e["message"].as_str().unwrap_or("receiver error"),
                e["retryable"].as_bool().unwrap_or(false),
            );
            if let Some(ms) = e["retry_after_ms"].as_u64() {
                err["retry_after_ms"] = json!(ms);
            }
            vec![Self::reply_error(f.rid, err)]
        }
    }

    /// mediad went away: nobody waits for its requests any more, and a restarted mediad reuses
    /// rids. Cancel them at the receiver and forget them.
    pub fn on_mediad_disconnected(&mut self) -> Vec<Action> {
        self.mediad_generation += 1;
        let ids: Vec<i64> = self.in_flight.keys().copied().collect();
        self.in_flight.clear();
        ids.into_iter()
            .map(|target| {
                let id = self.request_id();
                Action::Tcng(json!({ "command": "cancel", "requestId": id, "target": target }))
            })
            .collect()
    }

    /// mediad (re)connected: register, then replay what it lost.
    pub fn on_mediad_connected(&self) -> Vec<Action> {
        let mut out = vec![self.register()];
        if !self.player.is_empty() {
            let mut p = Value::Object(self.player.clone());
            p["player"] = json!(PLAYER);
            out.push(Action::Mediad {
                method: "player.update",
                params: p,
            });
        }
        out
    }

    /// The `getStatus` answer: who casts now (the receiver repeats the media, player and
    /// local-queue notifications after it, which the usual handlers take).
    fn hydrate(&mut self, msg: &Value) -> Vec<Action> {
        if msg["ok"].as_bool() != Some(true) {
            return vec![];
        }
        let r = &msg["result"];
        let state = match r["sessionState"].as_i64() {
            Some(s @ (0 | 2)) => s,
            _ => return vec![], // starting/switching: the next notifySessionState says
        };
        let mut info = json!({ "appName": r["appName"].clone() });
        if r["local"].as_bool() == Some(true) {
            info["local"] = json!(true);
        }
        self.on_tcng(&json!({ "command": "notifySessionState", "state": state, "appInfo": info }))
    }

    /// The receiver (re)connected: ask what it can do and what plays now, show it the current
    /// global volume.
    pub fn on_tcng_up(&mut self, now: Instant) -> Vec<Action> {
        let id = self.request_id();
        self.caps = Caps::Probing {
            request_id: id,
            retry_at: now + CAPS_RETRY,
            interval: CAPS_RETRY,
        };
        let status = self.request_id();
        self.status_probe = Some(status);
        let mut out = vec![
            Self::capabilities(id),
            Action::Tcng(json!({ "command": "getStatus", "requestId": status })),
        ];
        if let Some(v) = self.volume.clone().filter(|_| self.forward_app_volume) {
            out.extend(self.on_mediad("media.volume", &v, now));
        }
        out
    }

    /// The receiver went away: nothing is playing, its requests are lost.
    pub fn on_tcng_down(&mut self) -> Vec<Action> {
        self.status_probe = None;
        self.player.clear();
        self.player.insert("state".into(), json!("idle"));
        for k in ["source", "app", "context", "item", "queue"] {
            self.player.insert(k.into(), Value::Null);
        }
        let mut out = vec![Action::Mediad {
            method: "player.update",
            params: json!({ "player": PLAYER, "state": "idle", "source": null, "app": null,
                            "context": null, "item": null, "queue": null }),
        }];
        for (_, f) in self.in_flight.drain() {
            out.push(Self::reply_error(
                f.rid,
                provider_error("provider_unavailable", "the TIDAL receiver went away", true),
            ));
        }
        if self.caps != Caps::Down {
            self.caps = Caps::Down;
            out.push(self.register());
        }
        out
    }

    pub fn on_tcng(&mut self, msg: &Value) -> Vec<Action> {
        if msg["command"] == "notifyCommandResult" {
            return self.command_result(msg);
        }
        if msg["command"] == "notifySessionState" {
            self.status_probe = None;
        }
        let out = self.translate_tcng(msg);
        for a in &out {
            if let Action::Mediad {
                method: "player.update",
                params,
            } = a
            {
                for (k, v) in params
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| *k != "player")
                {
                    self.player.insert(k.clone(), v.clone());
                }
            }
        }
        out
    }

    fn translate_tcng(&mut self, msg: &Value) -> Vec<Action> {
        let cmd = msg["command"].as_str().unwrap_or("");
        match cmd {
            // Without an answer the session stays in STARTING once a controller is attached.
            "requestResources" => {
                let id = self.request_id();
                vec![Action::Tcng(
                    json!({ "command": "grantResources", "requestId": id }),
                )]
            }
            "notifyPlayerStatusChanged" => {
                let state = state_of(msg["playerState"].as_str().unwrap_or(""));
                let mut p = json!({ "player": PLAYER, "state": state });
                if let Some(pos) = msg["progress"].as_u64() {
                    p["position_ms"] = json!(pos);
                }
                if state == "idle" {
                    // Stopped (TCNG reset its media): no current track to act on any more
                    // ("play this album"); paused and completed keep theirs.
                    p["metadata"] = json!({});
                    p["item"] = Value::Null;
                }
                vec![Action::Mediad {
                    method: "player.update",
                    params: p,
                }]
            }
            "notifyMediaChanged" => vec![Action::Mediad {
                method: "player.update",
                params: json!({ "player": PLAYER, "metadata": metadata(&msg["mediaInfo"]),
                                "item": item_of(&msg["mediaInfo"]) }),
            }],
            "notifySessionState" if msg["state"].as_i64() == Some(0) => vec![Action::Mediad {
                method: "player.update",
                params: json!({ "player": PLAYER, "state": "idle", "metadata": {},
                                "source": null, "app": null, "context": null, "item": null, "queue": null }),
            }],
            // Casting: by the phone app, or our own local session (`appInfo.local`).
            "notifySessionState" if msg["state"].as_i64() == Some(2) => {
                let info = &msg["appInfo"];
                let local = info["local"].as_bool() == Some(true);
                let mut p = json!({ "player": PLAYER, "source": if local { "local" } else { "app" },
                                    "app": info["appName"].clone() });
                if !local {
                    // A phone took over: no local queue any more.
                    p["context"] = Value::Null;
                    p["queue"] = Value::Null;
                }
                vec![Action::Mediad {
                    method: "player.update",
                    params: p,
                }]
            }
            "notifyLocalQueue" => {
                let active = msg["active"].as_bool() == Some(true);
                let p = if active {
                    json!({ "player": PLAYER, "context": msg["context"].clone(), "queue": {
                        "index": msg["index"], "length": msg["length"],
                        "shuffle": msg["shuffle"], "repeat": msg["repeat"] } })
                } else {
                    json!({ "player": PLAYER, "context": null, "queue": null })
                };
                vec![Action::Mediad {
                    method: "player.update",
                    params: p,
                }]
            }
            "notifyMusicError" => {
                let mut p = json!({
                    "reason": msg["reason"].as_str().unwrap_or("provider_error"),
                    "message": msg["message"].as_str().unwrap_or(""),
                    "skipped": msg["skipped"].as_bool().unwrap_or(false),
                });
                if msg["ref"].is_string() {
                    p["ref"] = msg["ref"].clone();
                }
                vec![Action::Mediad {
                    method: "provider.error",
                    params: p,
                }]
            }
            "setVolumeMute" if self.forward_app_volume => {
                let level = msg["volume"]["level"].as_f64().unwrap_or(0.0);
                let mute = msg["volume"]["mute"].as_bool().unwrap_or(false);
                // Mute travels separately so the remembered level survives mute/unmute.
                vec![Action::Mediad {
                    method: "player.volume_request",
                    params: json!({ "level": level, "muted": mute }),
                }]
            }
            _ => {
                log::debug!("tcng: {cmd}");
                vec![]
            }
        }
    }

    pub fn on_mediad(&mut self, event: &str, data: &Value, now: Instant) -> Vec<Action> {
        match event {
            "provider.request" => self.provider_request(data, now),
            "provider.cancel" => {
                let Some(rid) = data["rid"].as_u64() else {
                    return vec![];
                };
                let ids: Vec<i64> = self
                    .in_flight
                    .iter()
                    .filter(|(_, f)| f.rid == rid && f.generation == self.mediad_generation)
                    .map(|(id, _)| *id)
                    .collect();
                // `reply`: music.cancel wants the receiver's decision ({cancelled}) back, and the
                // target stays in flight — if the receiver had already applied it, its result
                // still goes to mediad. Without it (superseded, timed out, client gone) mediad
                // has forgotten the request: cancel and forget.
                if let Some(crid) = data["reply"].as_u64() {
                    let Some(&target) = ids.first() else {
                        return vec![Action::Mediad {
                            method: "provider.reply",
                            params: json!({ "rid": crid, "result": { "cancelled": false } }),
                        }];
                    };
                    let id = self.request_id();
                    self.in_flight.insert(
                        id,
                        InFlight {
                            rid: crid,
                            deadline: now + CANCEL_DEADLINE,
                            generation: self.mediad_generation,
                        },
                    );
                    return vec![Action::Tcng(
                        json!({ "command": "cancel", "requestId": id, "target": target }),
                    )];
                }
                let mut out = Vec::new();
                for target in ids {
                    self.in_flight.remove(&target);
                    let id = self.request_id();
                    out.push(Action::Tcng(
                        json!({ "command": "cancel", "requestId": id, "target": target }),
                    ));
                }
                out
            }
            "player.command" if data["player"] == PLAYER => {
                let cmd = data["cmd"].as_str().unwrap_or("");
                if !["play", "pause", "stop", "next", "previous"].contains(&cmd) {
                    return vec![];
                }
                let id = self.request_id();
                vec![Action::Tcng(json!({ "command": cmd, "requestId": id }))]
            }
            // Show the station's volume in the app.
            "media.volume" if self.forward_app_volume => {
                self.volume = Some(data.clone());
                let level = data["level"].as_f64().unwrap_or(0.0) / 100.0;
                let muted = data["muted"].as_bool().unwrap_or(false);
                let id = self.request_id();
                vec![Action::Tcng(
                    json!({ "command": "setVolumeMute", "requestId": id, "volume": { "level": level, "mute": muted } }),
                )]
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> Instant {
        Instant::now()
    }

    #[test]
    fn grants_resources_and_maps_status() {
        let mut b = Bridge::new(false, None);
        let a = b.on_tcng(&json!({"command": "requestResources"}));
        assert!(matches!(&a[0], Action::Tcng(v) if v["command"] == "grantResources"));
        let a = b.on_tcng(&json!({"command": "notifyPlayerStatusChanged", "playerState": "PLAYING", "progress": 1200, "duration": 5000}));
        assert_eq!(
            a,
            vec![Action::Mediad {
                method: "player.update",
                params: json!({"player": "tidal", "state": "playing", "position_ms": 1200})
            }]
        );
        // App volume ignored unless forwarding is enabled.
        assert!(b
            .on_tcng(&json!({"command": "setVolumeMute", "volume": {"level": 0.5, "mute": false}}))
            .is_empty());
    }

    #[test]
    fn idle_drops_the_current_item_paused_keeps_it() {
        let mut b = Bridge::new(false, None);
        let a = b.on_tcng(&json!({"command": "notifyPlayerStatusChanged", "playerState": "PAUSED", "progress": 7}));
        assert_eq!(
            a,
            vec![Action::Mediad {
                method: "player.update",
                params: json!({"player": "tidal", "state": "paused", "position_ms": 7})
            }]
        );
        let a = b.on_tcng(
            &json!({"command": "notifyPlayerStatusChanged", "playerState": "IDLE", "progress": 0}),
        );
        assert_eq!(
            a,
            vec![Action::Mediad {
                method: "player.update",
                params: json!({"player": "tidal", "state": "idle", "position_ms": 0,
                                                           "metadata": {}, "item": null})
            }]
        );
    }

    #[test]
    fn replays_state_after_reconnects() {
        let mut b = Bridge::new(true, None);
        b.on_tcng(&json!({"command": "notifyPlayerStatusChanged", "playerState": "PLAYING", "progress": 5}));
        b.on_tcng(
            &json!({"command": "notifyMediaChanged", "mediaInfo": {"metadata": {"title": "T"}}}),
        );
        let a = b.on_mediad_connected();
        assert_eq!(
            a[1],
            Action::Mediad {
                method: "player.update",
                params: json!({"player": "tidal", "state": "playing", "position_ms": 5, "metadata": {"title": "T"}, "item": null})
            }
        );
        // The receiver comes up: capabilities and status first; no volume known yet.
        let a = b.on_tcng_up(t());
        assert_eq!(a.len(), 2);
        assert!(matches!(&a[0], Action::Tcng(v) if v["command"] == "getCapabilities"));
        assert!(matches!(&a[1], Action::Tcng(v) if v["command"] == "getStatus"));
        b.on_mediad("media.volume", &json!({"level": 40, "muted": false}), t());
        assert!(
            matches!(&b.on_tcng_up(t())[2], Action::Tcng(v) if v["volume"]["level"] == json!(0.4))
        );
        b.on_tcng_down();
        assert_eq!(
            b.on_mediad_connected()[1],
            Action::Mediad {
                method: "player.update",
                params: json!({"player": "tidal", "state": "idle", "source": null, "app": null,
                               "context": null, "item": null, "queue": null})
            }
        );
    }

    fn mediad_calls(a: &[Action]) -> Vec<(&'static str, Value)> {
        a.iter()
            .filter_map(|x| match x {
                Action::Mediad { method, params } => Some((*method, params.clone())),
                _ => None,
            })
            .collect()
    }

    fn tcng(a: &[Action]) -> Vec<Value> {
        a.iter()
            .filter_map(|x| match x {
                Action::Tcng(v) => Some(v.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn advertises_supported_library_and_queue_operations() {
        let mut b = Bridge::new(false, None);
        b.caps = Caps::Ready {
            kinds: json!(["track"]),
            features: json!(["queue", "list", "play"]),
        };
        let p = &b.register_params()["provider"];
        assert_eq!(p["library"]["favorite_tracks"], "tidal:favorites:tracks");
        assert_eq!(p["library"]["mixes"], "tidal:my:mixes");
        assert!(p["features"].as_array().unwrap().contains(&json!("repeat")));
    }

    /// Bridge with a receiver that answered getCapabilities.
    fn ready() -> Bridge {
        let mut b = Bridge::new(false, None);
        let up = tcng(&b.on_tcng_up(t()));
        let (id, status) = (
            up[0]["requestId"].as_i64().unwrap(),
            up[1]["requestId"].as_i64().unwrap(),
        );
        b.on_tcng(
            &json!({"command": "notifyCommandResult", "requestId": status, "ok": true,
            "result": {"sessionState": 0, "local": false, "appName": "", "localQueue": false}}),
        );
        let a = b.on_tcng(
            &json!({"command": "notifyCommandResult", "requestId": id, "ok": true,
            "result": {"protocol": 1, "kinds": ["track"], "features": ["search", "play", "seek"]}}),
        );
        let reg = &mediad_calls(&a)[0];
        assert_eq!(reg.0, "player.register");
        assert_eq!(
            reg.1["provider"],
            json!({"name": "tidal", "kinds": ["track"], "features": ["search", "play", "seek", "restart"], "status": "ok"})
        );
        b
    }

    #[test]
    fn reconnect_learns_what_plays_from_get_status() {
        let mut b = Bridge::new(false, None);
        let now = t();
        let status = tcng(&b.on_tcng_up(now))[1]["requestId"].as_i64().unwrap();
        // A local queue plays: source/app from the answer…
        let a = b.on_tcng(&json!({"command": "notifyCommandResult", "requestId": status, "ok": true,
            "result": {"sessionState": 2, "local": true, "appName": "librestation", "localQueue": true}}));
        let up = &mediad_calls(&a)[0];
        assert_eq!(up.0, "player.update");
        assert_eq!(up.1["source"], "local");
        assert_eq!(up.1["app"], "librestation");
        // …then the repeated notifications fill in the item.
        let a = b.on_tcng(&json!({"command": "notifyMediaChanged", "mediaInfo": {"mediaId": "5", "mediaType": 0,
            "metadata": {"title": "S"}, "item": {"ref": "tidal:track:5", "kind": "track", "title": "S"}}}));
        assert_eq!(mediad_calls(&a)[0].1["item"]["ref"], "tidal:track:5");
        assert_eq!(b.next_deadline(), Some(now + CAPS_RETRY));
    }

    #[test]
    fn late_status_cannot_overwrite_a_newer_session_notification() {
        let mut b = Bridge::new(false, None);
        let status = tcng(&b.on_tcng_up(t()))[1]["requestId"].clone();
        b.on_tcng(&json!({"command":"notifySessionState","state":2,"appInfo":{"appName":"Phone"}}));
        let a = b.on_tcng(&json!({"command":"notifyCommandResult","requestId":status,
            "ok":true,"result":{"sessionState":0}}));
        assert!(a.is_empty());
        assert_eq!(b.player["app"], "Phone");
    }

    #[test]
    fn slow_start_accepts_late_answers_once_and_enables_music() {
        let mut b = Bridge::new(false, None);
        let now = t();
        let up = tcng(&b.on_tcng_up(now));
        assert!(b.tick(now + Duration::from_millis(1999)).is_empty());
        let retry = b.tick(now + CAPS_RETRY);
        assert!(mediad_calls(&retry).is_empty());
        assert_eq!(tcng(&retry), up[..1]);
        assert_eq!(b.register_params()["provider"]["status"], "down");
        let caps = json!({"command":"notifyCommandResult","requestId":up[0]["requestId"],
            "ok":true,"result":{"protocol":1,"features":["search","play"],"kinds":["track"]}});
        let registered = b.on_tcng(&caps);
        assert_eq!(mediad_calls(&registered)[0].1["provider"]["status"], "ok");
        assert!(b.on_tcng(&caps).is_empty());
        assert_eq!(b.next_deadline(), None);
        assert!(b.tick(now + MAX_CAPS_RETRY).is_empty());
        let a = b.on_tcng(
            &json!({"command": "notifyCommandResult", "requestId": up[1]["requestId"], "ok": true,
            "result": {"sessionState": 0, "local": false, "appName": "", "localQueue": false}}),
        );
        assert_eq!(mediad_calls(&a)[0].1["state"], "idle");
        let play = b.on_mediad(
            "provider.request",
            &json!({"rid":8,"method":"play","params":{"ref":"tidal:track:1"}}),
            now,
        );
        assert_eq!(tcng(&play)[0]["command"], "playContent");
    }

    #[test]
    fn discovery_backs_off_and_stops_on_disconnect() {
        let mut b = Bridge::new(false, None);
        let mut now = t();
        let up = tcng(&b.on_tcng_up(now));
        let id = &up[0]["requestId"];
        assert!(b
            .on_tcng(&json!({"command":"notifyCommandResult","requestId":id,
            "ok":false,"error":{"reason":"busy","retryable":true}}))
            .is_empty());
        for seconds in [2, 4, 8, 16, 30, 30] {
            now += Duration::from_secs(seconds);
            assert_eq!(b.next_deadline(), Some(now));
            assert_eq!(tcng(&b.tick(now)), up[..1]);
            assert!(b.tick(now).is_empty());
        }
        b.on_tcng_down();
        assert_eq!(b.next_deadline(), None);
        assert!(b.tick(now + MAX_CAPS_RETRY).is_empty());
        b.on_tcng_up(now);
        assert!(b
            .on_tcng(&json!({"command":"notifyCommandResult","requestId":id,
            "ok":true,"result":{"features":["play"]}}))
            .is_empty());
        assert_eq!(b.register_params()["provider"]["status"], "down");
    }

    #[test]
    fn capabilities_probe_and_old_receiver() {
        let mut b = Bridge::new(false, None);
        assert_eq!(b.register_params()["provider"]["status"], "down");
        let now = t();
        let up = tcng(&b.on_tcng_up(now));
        let a = b.on_tcng(
            &json!({"command":"notifyCommandResult","requestId":up[0]["requestId"],
            "ok":false,"error":{"reason":"not_supported"}}),
        );
        assert_eq!(mediad_calls(&a)[0].1["provider"]["status"], "outdated");
        assert_eq!(b.next_deadline(), None);
        // Requests to an old receiver fail right away.
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 4, "method": "search", "params": {"query": "x"}}),
            now,
        );
        assert_eq!(
            mediad_calls(&a)[0].1["error"]["reason"],
            "provider_outdated"
        );
    }

    #[test]
    fn mediad_restart_drops_old_requests() {
        let mut b = ready();
        let now = t();
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 1, "method": "search",
            "params": {"query": "a"}}),
            now,
        );
        let old = tcng(&a)[0]["requestId"].as_i64().unwrap();
        // mediad restarts: the old request is cancelled at the receiver.
        let a = b.on_mediad_disconnected();
        assert_eq!(tcng(&a)[0]["command"], "cancel");
        assert_eq!(tcng(&a)[0]["target"], old);
        assert_eq!(b.next_deadline(), None);
        // The new mediad reuses rid 1; the late answer to the old one must not complete it.
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 1, "method": "search",
            "params": {"query": "b"}}),
            now,
        );
        let new = tcng(&a)[0]["requestId"].as_i64().unwrap();
        assert_ne!(old, new);
        let late = b.on_tcng(&json!({"command": "notifyCommandResult", "requestId": old, "ok": true, "result": {"q": "a"}}));
        assert!(mediad_calls(&late).is_empty());
        let a = b.on_tcng(&json!({"command": "notifyCommandResult", "requestId": new, "ok": true, "result": {"q": "b"}}));
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"rid": 1, "result": {"q": "b"}})
        );
    }

    #[test]
    fn provider_request_roundtrip() {
        let mut b = ready();
        let now = t();
        let a = b.on_mediad("provider.request", &json!({"rid": 9, "method": "play",
            "params": {"query": "ok computer", "kind": "album", "wait": "playing"}, "deadline_ms": 15000}), now);
        let p = &tcng(&a)[0];
        assert_eq!(p["command"], "playContent");
        assert_eq!(p["query"], "ok computer");
        assert!(p.get("wait").is_none());
        let id = p["requestId"].as_i64().unwrap();
        assert_eq!(b.next_deadline(), Some(now + Duration::from_secs(15)));
        let a = b.on_tcng(&json!({"command": "notifyCommandResult", "requestId": id, "ok": true, "result": {"length": 12}}));
        assert_eq!(
            mediad_calls(&a),
            vec![(
                "provider.reply",
                json!({"rid": 9, "result": {"length": 12}})
            )]
        );
        // Error mapping.
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 10, "method": "get", "params": {"ref": "tidal:album:1"}}),
            now,
        );
        let id = tcng(&a)[0]["requestId"].as_i64().unwrap();
        assert_eq!(tcng(&a)[0]["command"], "getItem");
        let a = b.on_tcng(&json!({"command": "notifyCommandResult", "requestId": id, "ok": false,
            "error": {"reason": "rate_limited", "message": "429", "retryable": true, "retry_after_ms": 2000}}));
        assert_eq!(
            mediad_calls(&a)[0].1["error"],
            json!({"reason": "rate_limited", "message": "429", "retryable": true, "retry_after_ms": 2000})
        );
        // restart = seek to 0
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 11, "method": "restart", "params": {}}),
            now,
        );
        assert_eq!(tcng(&a)[0]["command"], "seek");
        assert_eq!(tcng(&a)[0]["position_ms"], 0);
    }

    #[test]
    fn decided_cancel_reports_the_receivers_answer_and_keeps_the_target() {
        let mut b = ready();
        let now = t();
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 1, "method": "play", "params": {"query": "x"}}),
            now,
        );
        let id = tcng(&a)[0]["requestId"].as_i64().unwrap();
        let a = b.on_mediad("provider.cancel", &json!({"rid": 1, "reply": 7}), now);
        let cancel = tcng(&a)[0].clone();
        assert_eq!(cancel["command"], "cancel");
        assert_eq!(cancel["target"], id);
        // The receiver had already applied it: mediad learns cancelled:false…
        let a = b.on_tcng(
            &json!({"command": "notifyCommandResult", "requestId": cancel["requestId"],
                                    "ok": true, "result": {"cancelled": false}}),
        );
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"rid": 7, "result": {"cancelled": false}})
        );
        // …and the play's own result still goes through.
        let a = b.on_tcng(
            &json!({"command": "notifyCommandResult", "requestId": id, "ok": true,
                                    "result": {"now": {"ref": "tidal:track:1"}}}),
        );
        assert_eq!(mediad_calls(&a)[0].1["rid"], 1);
        assert!(mediad_calls(&a)[0].1["result"].is_object());
        // Nothing in flight for that rid any more: answered at once.
        let a = b.on_mediad("provider.cancel", &json!({"rid": 1, "reply": 8}), now);
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"rid": 8, "result": {"cancelled": false}})
        );
    }

    #[test]
    fn cancel_timeout_and_disconnect() {
        let mut b = ready();
        let now = t();
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 1, "method": "search", "params": {"query": "x"}}),
            now,
        );
        let id = tcng(&a)[0]["requestId"].as_i64().unwrap();
        let a = b.on_mediad("provider.cancel", &json!({"rid": 1}), now);
        assert_eq!(tcng(&a)[0]["command"], "cancel");
        assert_eq!(tcng(&a)[0]["target"], id);
        // Its late answer is dropped.
        assert!(b.on_tcng(&json!({"command": "notifyCommandResult", "requestId": id, "ok": true, "result": {}})).is_empty());

        b.on_mediad(
            "provider.request",
            &json!({"rid": 2, "method": "search", "params": {"query": "x"}, "deadline_ms": 100}),
            now,
        );
        let a = b.tick(now + Duration::from_millis(100));
        assert_eq!(tcng(&a)[0]["command"], "cancel");
        assert_eq!(mediad_calls(&a)[0].1["error"]["reason"], "timeout");

        b.on_mediad(
            "provider.request",
            &json!({"rid": 3, "method": "search", "params": {"query": "x"}}),
            now,
        );
        let a = b.on_tcng_down();
        let calls = mediad_calls(&a);
        assert!(calls.iter().any(|(m, p)| *m == "provider.reply"
            && p["rid"] == 3
            && p["error"]["reason"] == "provider_unavailable"));
        assert!(calls
            .iter()
            .any(|(m, p)| *m == "player.register" && p["provider"]["status"] == "down"));
        let a = b.on_mediad(
            "provider.request",
            &json!({"rid": 4, "method": "search", "params": {"query": "x"}}),
            now,
        );
        assert_eq!(
            mediad_calls(&a)[0].1["error"]["reason"],
            "provider_unavailable"
        );
    }

    #[test]
    fn local_session_queue_items_and_errors() {
        let mut b = ready();
        let a = b.on_tcng(&json!({"command": "notifySessionState", "state": 2,
            "appInfo": {"appId": "tidal", "appName": "librestation", "local": true}}));
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"player": "tidal", "source": "local", "app": "librestation"})
        );
        let ctx = json!({"ref": "tidal:album:1", "kind": "album", "title": "A"});
        let a = b.on_tcng(
            &json!({"command": "notifyLocalQueue", "active": true, "context": ctx,
            "index": 2, "length": 12, "shuffle": false, "repeat": "off"}),
        );
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"player": "tidal", "context": ctx,
            "queue": {"index": 2, "length": 12, "shuffle": false, "repeat": "off"}})
        );
        let item = json!({"ref": "tidal:track:5", "kind": "track", "title": "S"});
        let a = b.on_tcng(
            &json!({"command": "notifyMediaChanged", "mediaInfo": {"mediaId": "5", "mediaType": 0,
            "metadata": {"title": "S"}, "item": item}}),
        );
        assert_eq!(mediad_calls(&a)[0].1["item"], item);
        let a = b.on_tcng(&json!({"command": "notifyLocalQueue", "active": false}));
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"player": "tidal", "context": null, "queue": null})
        );
        let a = b.on_tcng(
            &json!({"command": "notifyMusicError", "reason": "unavailable", "message": "m",
            "ref": "tidal:track:5", "skipped": true}),
        );
        assert_eq!(
            mediad_calls(&a),
            vec![(
                "provider.error",
                json!({"reason": "unavailable", "message": "m", "skipped": true, "ref": "tidal:track:5"})
            )]
        );
        // A phone casts: source app, the local queue is gone.
        let a = b.on_tcng(&json!({"command": "notifySessionState", "state": 2, "appInfo": {"appId": "tidal", "appName": "TIDAL"}}));
        assert_eq!(
            mediad_calls(&a)[0].1,
            json!({"player": "tidal", "source": "app", "app": "TIDAL", "context": null, "queue": null})
        );
    }

    #[test]
    fn app_items_are_built_from_media_info() {
        let mi = json!({"mediaId": "58990486", "mediaType": 0, "metadata": {"title": "Creep", "artists": ["Radiohead"],
            "albumTitle": "Pablo Honey", "duration": 238000, "images": {"low": {"url": "u", "width": 80}}}});
        assert_eq!(
            item_of(&mi),
            json!({"ref": "tidal:track:58990486", "kind": "track", "title": "Creep",
            "display": "Creep — Radiohead", "artists": [{"name": "Radiohead"}], "available": true,
            "album": {"title": "Pablo Honey"}, "duration_ms": 238000, "image": "u"})
        );
        assert_eq!(
            item_of(&json!({"mediaId": "1", "mediaType": 1, "metadata": {}})),
            Value::Null
        );
        assert_eq!(item_of(&json!({"metadata": {"title": "x"}})), Value::Null);
    }

    #[test]
    fn metadata_mapping() {
        let mi = json!({"metadata": {"title": "Song", "artists": ["A", "B"], "albumTitle": "Alb", "duration": 180000,
            "images": {"small": {"url": "s", "width": 80}, "large": {"url": "l", "width": 1280}}}});
        assert_eq!(
            metadata(&mi),
            json!({"title": "Song", "artist": "A, B", "album": "Alb", "art_url": "l", "duration_ms": 180000})
        );
    }

    #[test]
    fn commands_and_volume() {
        let mut b = Bridge::new(true, Some("LS Duck TIDAL Playback Volume".into()));
        let a = b.on_mediad(
            "player.command",
            &json!({"player": "tidal", "cmd": "next"}),
            t(),
        );
        assert!(matches!(&a[0], Action::Tcng(v) if v["command"] == "next"));
        assert!(b
            .on_mediad(
                "player.command",
                &json!({"player": "other", "cmd": "next"}),
                t()
            )
            .is_empty());
        let a = b
            .on_tcng(&json!({"command": "setVolumeMute", "volume": {"level": 0.4, "mute": false}}));
        assert_eq!(
            a,
            vec![Action::Mediad {
                method: "player.volume_request",
                params: json!({"level": 0.4, "muted": false})
            }]
        );
        let a =
            b.on_tcng(&json!({"command": "setVolumeMute", "volume": {"level": 0.4, "mute": true}}));
        assert_eq!(
            a,
            vec![Action::Mediad {
                method: "player.volume_request",
                params: json!({"level": 0.4, "muted": true})
            }]
        );
        let a = b.on_mediad("media.volume", &json!({"level": 30, "muted": false}), t());
        assert!(matches!(&a[0], Action::Tcng(v) if v["volume"]["level"] == json!(0.3)));
        assert!(
            matches!(b.register(), Action::Mediad { params, .. } if params["duck"]["control"] == "LS Duck TIDAL Playback Volume")
        );
    }
}
