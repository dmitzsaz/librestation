//! One merged picture of the station, kept current from the daemons' events. Every daemon
//! restarts independently: its part turns `null` while it is away and is read again when it
//! returns.
use ls_ipc::{services, socket_path, Link, LinkEvent, RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// An event's name and whether it carries the whole state (otherwise it is read again).
type Change = (&'static str, bool);

/// `(service, state key, method that reads it, events that announce a change)`.
const PARTS: &[(&str, &str, &str, &[Change])] = &[
    ("maind", "volume", "volume.get", &[("volume.changed", true)]),
    ("maind", "mic", "mic.get", &[("mic.muted", true)]),
    ("maind", "dnd", "dnd.get", &[("dnd.changed", false)]),
    (
        "maind",
        "brightness",
        "brightness.get",
        &[("brightness.changed", false)],
    ),
    (
        "maind",
        "ring_music",
        "ring.music.get",
        &[("ring.music.changed", true)],
    ),
    (
        "maind",
        "timers",
        "timer.list",
        &[
            ("timer.started", false),
            ("timer.cancelled", false),
            ("timer.finished", false),
            ("timer.dismissed", false),
        ],
    ),
    ("maind", "alarms", "alarm.list", &[("alarm.changed", false)]),
    ("maind", "geo", "geo.get", &[("geo.changed", false)]),
    (
        "mediad",
        "media",
        "media.status",
        &[("media.changed", true)],
    ),
    (
        "mediad",
        "room_correction",
        "room.get",
        &[("room.changed", true)],
    ),
    (
        "airplay",
        "airplay",
        "airplay.status",
        &[("airplay.changed", true)],
    ),
    (
        "ambilightd",
        "ambient",
        "ambient.get",
        &[("ambient.changed", true)],
    ),
    (
        "llmd",
        "assistant",
        "assistant.status",
        &[("assistant.state", false), ("thinker.changed", false)],
    ),
    (
        "hassd",
        "home_assistant",
        "hass.status",
        &[("hass.changed", true)],
    ),
];

/// A changed part of the state.
pub type Patch = (&'static str, Value);

#[derive(Clone)]
pub struct Station {
    pub maind: Link,
    pub airplay: Link,
    pub tidal: Link,
    pub mediad: Link,
    pub ambilightd: Link,
    pub llmd: Link,
    pub hassd: Link,
    shared: Arc<Shared>,
    tx: mpsc::Sender<Msg>,
}

struct Shared {
    frames: crate::frames::Frames,
    state: Mutex<Parts>,
    patches: broadcast::Sender<Patch>,
}

/// What the daemons last said and when. A timer's rest and a track's position run on by
/// themselves without an event, so they are brought up to now whenever they are given out.
struct Parts {
    said: Map<String, Value>,
    timers_at: Instant,
    /// Per player: what its position belongs to, and since when.
    positions: HashMap<String, (Value, Instant)>,
}

impl Parts {
    fn new() -> Parts {
        Parts {
            said: PARTS.iter().map(|p| (p.1.into(), Value::Null)).collect(),
            timers_at: Instant::now(),
            positions: HashMap::new(),
        }
    }

    /// Takes in a part; false if it says nothing new.
    fn set(&mut self, key: &str, value: Value, now: Instant) -> bool {
        if key == "timers" {
            self.timers_at = now;
        }
        if key == "media" {
            let old = std::mem::take(&mut self.positions);
            for p in value["players"].as_array().into_iter().flatten() {
                let id = p["id"].as_str().unwrap_or_default();
                // Another change, such as shuffle, repeats the position reported long before.
                let mark = json!([p["state"], p["position_ms"], p["metadata"]["title"]]);
                let at = match old.get(id) {
                    Some((m, at)) if *m == mark => *at,
                    _ => now,
                };
                self.positions.insert(id.into(), (mark, at));
            }
        }
        if self.said.get(key) == Some(&value) {
            return false;
        }
        self.said.insert(key.into(), value);
        true
    }

    fn get(&self, key: &str, now: Instant) -> Value {
        let mut value = self.said.get(key).cloned().unwrap_or_default();
        // Indexing would turn the `null` of an absent daemon into an object.
        fn list<'a>(value: &'a mut Value, name: &str) -> impl Iterator<Item = &'a mut Value> {
            let list = value.get_mut(name).and_then(Value::as_array_mut);
            list.into_iter().flatten()
        }
        let passed = |at: Instant| now.saturating_duration_since(at).as_millis() as u64;
        if key == "timers" {
            for t in list(&mut value, "timers") {
                if let Some(ms) = t["remaining_ms"].as_u64() {
                    t["remaining_ms"] = ms.saturating_sub(passed(self.timers_at)).into();
                }
            }
        }
        if key == "media" {
            for p in list(&mut value, "players") {
                let at = self.positions.get(p["id"].as_str().unwrap_or_default());
                if let (Some((_, at)), "playing", Some(ms)) = (
                    at,
                    p["state"].as_str().unwrap_or_default(),
                    p["position_ms"].as_u64(),
                ) {
                    let end = p["metadata"]["duration_ms"].as_u64().unwrap_or(u64::MAX);
                    p["position_ms"] = (ms + passed(*at)).min(end.max(ms)).into();
                }
            }
        }
        value
    }

    fn all(&self) -> Value {
        let now = Instant::now();
        let parts = self.said.keys().map(|k| (k.clone(), self.get(k, now)));
        Value::Object(parts.collect())
    }
}

impl Shared {
    fn set(&self, key: &'static str, value: Value) {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if state.set(key, value, now) {
            // Sent under the lock: a subscriber's snapshot and patches stay in order.
            let _ = self.patches.send((key, state.get(key, now)));
        }
    }
}

enum Msg {
    Watch,
    Maind(LinkEvent),
    Airplay(LinkEvent),
    Tidal(LinkEvent),
    Mediad(LinkEvent),
    Ambilightd(LinkEvent),
    Llmd(LinkEvent),
    Hassd(LinkEvent),
}

impl Station {
    pub fn start() -> Station {
        let (tx, rx) = mpsc::channel();
        let link = |svc: &str, wrap: fn(LinkEvent) -> Msg| {
            let topics = PARTS
                .iter()
                .filter(|p| p.0 == svc)
                .flat_map(|p| p.3.iter().map(|(event, _)| event.to_string()))
                .collect();
            Link::spawn(svc, socket_path(svc), topics, tx.clone(), wrap)
        };
        let shared = Arc::new(Shared {
            frames: crate::frames::Frames::new(),
            state: Mutex::new(Parts::new()),
            patches: broadcast::channel(64).0,
        });
        let station = Station {
            maind: link(services::MAIND, Msg::Maind),
            airplay: link(services::AIRPLAY, Msg::Airplay),
            tidal: link(services::TIDAL, Msg::Tidal),
            mediad: link(services::MEDIAD, Msg::Mediad),
            ambilightd: link(services::AMBILIGHTD, Msg::Ambilightd),
            llmd: link(services::LLMD, Msg::Llmd),
            hassd: link(services::HASSD, Msg::Hassd),
            shared,
            tx,
        };
        // One thread per daemon would let one hang without the others noticing; the calls are
        // local and bounded (2 s), and a daemon that hangs is restarted by its supervisor.
        let s = station.clone();
        std::thread::spawn(move || {
            let frames = &s.shared.frames;
            let mut active = false;
            loop {
                // Check for the last WebSocket closing even when the LEDs are static.
                let msg = if active {
                    rx.recv_timeout(Duration::from_millis(250)).ok()
                } else {
                    rx.recv().ok()
                };
                let watching = frames.watched();
                if active != watching {
                    active = watching;
                    if !active {
                        frames.clear();
                    }
                    frames.subscribe(&s.maind, "display.frame", active);
                    frames.subscribe(&s.ambilightd, "ambient.frame", active);
                }
                let Some(msg) = msg else { continue };
                match msg {
                    Msg::Watch => {}
                    Msg::Maind(e) => {
                        if active {
                            frames.on(&s.maind, "display.frame", &e);
                        }
                        s.on("maind", &s.maind, e)
                    }
                    Msg::Airplay(e) => s.on("airplay", &s.airplay, e),
                    Msg::Tidal(e) => s.on("tidal", &s.tidal, e),
                    Msg::Mediad(e) => s.on("mediad", &s.mediad, e),
                    Msg::Ambilightd(e) => {
                        if active {
                            frames.on(&s.ambilightd, "ambient.frame", &e);
                        }
                        s.on("ambilightd", &s.ambilightd, e)
                    }
                    Msg::Llmd(e) => s.on("llmd", &s.llmd, e),
                    Msg::Hassd(e) => s.on("hassd", &s.hassd, e),
                }
            }
        });
        station
    }

    fn on(&self, svc: &str, link: &Link, event: LinkEvent) {
        let read = |method| link.call(method, Value::Null).unwrap_or_default();
        for &(_, key, method, events) in PARTS.iter().filter(|p| p.0 == svc) {
            match &event {
                LinkEvent::Connected => self.shared.set(key, read(method)),
                LinkEvent::Disconnected => self.shared.set(key, Value::Null),
                LinkEvent::Event(e) => match events.iter().find(|(name, _)| *name == e.event) {
                    Some((_, true)) => self.shared.set(key, e.data.clone()),
                    Some((_, false)) => self.shared.set(key, read(method)),
                    None => {}
                },
            }
        }
    }

    /// Reads a part again now, for daemons that do not announce every change.
    pub fn refresh(&self, key: &str) {
        for &(svc, k, method, _) in PARTS {
            if k == key {
                let link = self.link(svc).expect("PARTS names known services");
                if let Ok(v) = link.call(method, Value::Null) {
                    self.shared.set(k, v);
                }
            }
        }
    }

    /// The station's name is a part of the state like any other.
    pub fn set_name(&self, name: &str) {
        self.shared.set("name", name.into());
    }

    pub fn watch_frames(&self) -> (Option<String>, broadcast::Receiver<String>) {
        let stream = self.shared.frames.watch();
        if stream.0.is_none() {
            let _ = self.tx.send(Msg::Watch);
        }
        stream
    }

    pub fn snapshot(&self) -> Value {
        self.shared.state.lock().unwrap().all()
    }

    /// The state now and every change after it, with nothing lost in between.
    pub fn subscribe(&self) -> (Value, broadcast::Receiver<Patch>) {
        let state = self.shared.state.lock().unwrap();
        (state.all(), self.shared.patches.subscribe())
    }

    fn link(&self, svc: &str) -> Option<&Link> {
        Some(match svc {
            services::MAIND => &self.maind,
            "airplay" => &self.airplay,
            "tidal" => &self.tidal,
            services::MEDIAD => &self.mediad,
            services::AMBILIGHTD => &self.ambilightd,
            services::LLMD => &self.llmd,
            services::HASSD => &self.hassd,
            _ => return None,
        })
    }

    pub fn services(&self) -> Value {
        [
            "maind",
            "airplay",
            "tidal",
            "mediad",
            "ambilightd",
            "llmd",
            "hassd",
        ]
        .iter()
        .map(|s| (s.to_string(), self.link(s).unwrap().is_connected().into()))
        .collect::<Map<_, _>>()
        .into()
    }

    /// One request to a daemon. Music goes to a provider on the internet and takes as long as
    /// `lsctl` allows it.
    pub fn call(&self, svc: &str, method: &str, params: Value) -> RpcResult {
        let link = self
            .link(svc)
            .ok_or_else(|| RpcError::bad_params("unknown service"))?;
        let slow = method.starts_with("music.") || method == "media.command";
        link.call_timeout(
            method,
            params,
            Duration::from_secs(if slow { 40 } else { 5 }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_and_position_run_on() {
        let mut parts = Parts::new();
        assert!(parts
            .all()
            .as_object()
            .unwrap()
            .values()
            .all(Value::is_null));
        let start = Instant::now();
        let later = |s| start + Duration::from_secs(s);
        parts.set(
            "timers",
            json!({"timers": [{"id": 1, "remaining_ms": 5000}]}),
            start,
        );
        let rest = |p: &Parts, s| p.get("timers", later(s))["timers"][0]["remaining_ms"].clone();
        assert_eq!(rest(&parts, 2), 3000);
        assert_eq!(rest(&parts, 9), 0);

        let media = |state: &str, shuffle: bool| {
            json!({"queue": {"shuffle": shuffle}, "players": [{
                "id": "tidal", "state": state, "position_ms": 1000,
                "metadata": {"title": "T", "duration_ms": 60_000}}]})
        };
        let at = |p: &Parts, s| p.get("media", later(s))["players"][0]["position_ms"].clone();
        assert!(parts.set("media", media("playing", false), start));
        assert_eq!(at(&parts, 10), 11_000);
        assert!(parts.set("media", media("playing", true), later(10)));
        assert_eq!(at(&parts, 20), 21_000, "shuffle does not turn it back");
        assert_eq!(at(&parts, 90), 60_000);
        assert!(!parts.set("media", media("playing", true), later(20)));
        assert!(parts.set("media", media("paused", true), later(20)));
        assert_eq!(at(&parts, 30), 1000);
    }
}
