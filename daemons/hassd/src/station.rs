//! Maintain a small snapshot from local event streams. Each service can restart independently.
use ls_ipc::{services::*, socket_path, Link, LinkEvent, RpcError, RpcResult};
use serde_json::{json, Value};
use std::sync::mpsc;
use tokio::sync::watch;

#[derive(Clone)]
pub struct Station {
    main: Link,
    media: Link,
    ambient: Link,
}

enum Update {
    Main(LinkEvent),
    Media(LinkEvent),
    Ambient(LinkEvent),
    Assistant(LinkEvent),
}

fn player(status: &Value) -> Value {
    let Some(p) = status["players"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["id"] == status["active"]))
    else {
        return json!({"state":"idle"});
    };
    json!({"state":p["state"], "metadata":p["metadata"], "app":p["app"],
           "position_ms":p["position_ms"], "caps":p["caps"]})
}

impl Station {
    pub fn start(state: watch::Sender<Value>) -> Self {
        let (tx, rx) = mpsc::channel();
        let link = |svc, topics: &[&str], wrap| {
            Link::spawn(
                svc,
                socket_path(svc),
                topics.iter().map(|s| s.to_string()).collect(),
                tx.clone(),
                wrap,
            )
        };
        let main = link(
            MAIND,
            &[
                "volume.changed",
                "dnd.changed",
                "mic.muted",
                "ring.music.changed",
                "alarm.changed",
            ],
            Update::Main as fn(_) -> _,
        );
        let media = link(MEDIAD, &["media.changed"], Update::Media);
        let ambient = link(AMBILIGHTD, &["ambient.changed"], Update::Ambient);
        let assistant = link(LLMD, &["assistant.state"], Update::Assistant);
        let station = Self {
            main: main.clone(),
            media: media.clone(),
            ambient: ambient.clone(),
        };
        std::thread::spawn(move || {
            let mut snapshot = json!({});
            for update in rx {
                use LinkEvent::*;
                use Update::*;
                match update {
                    Main(Connected) => {
                        snapshot["ring_music"] =
                            main.call("ring.music.get", Value::Null).unwrap_or_default();
                        snapshot["alarms"] =
                            main.call("alarm.list", Value::Null).unwrap_or_default();
                        for k in ["volume", "dnd", "mic"] {
                            snapshot[k] = main
                                .call(&format!("{k}.get"), Value::Null)
                                .unwrap_or_default();
                        }
                    }
                    Main(Disconnected) => {
                        for k in ["volume", "dnd", "mic", "ring_music", "alarms"] {
                            snapshot[k] = Value::Null;
                        }
                    }
                    Main(Event(e)) => match e.event.as_str() {
                        "volume.changed" => snapshot["volume"] = e.data,
                        "dnd.changed" => snapshot["dnd"] = e.data,
                        "mic.muted" => snapshot["mic"] = e.data,
                        "ring.music.changed" => snapshot["ring_music"] = e.data,
                        "alarm.changed" => {
                            // A queued event can predate our snapshot on connect.
                            snapshot["alarms"] =
                                main.call("alarm.list", Value::Null).unwrap_or(e.data);
                        }
                        _ => continue,
                    },
                    Media(Connected) => {
                        snapshot["media"] = media
                            .call("media.status", Value::Null)
                            .map(|s| player(&s))
                            .unwrap_or_default()
                    }
                    Media(Disconnected) => snapshot["media"] = Value::Null,
                    Media(Event(e)) => snapshot["media"] = player(&e.data),
                    Ambient(Connected) => {
                        snapshot["ambient"] =
                            ambient.call("ambient.get", Value::Null).unwrap_or_default()
                    }
                    Ambient(Disconnected) => snapshot["ambient"] = Value::Null,
                    Ambient(Event(e)) => snapshot["ambient"] = e.data,
                    Assistant(Connected) => {
                        snapshot["assistant"] = assistant
                            .call("assistant.status", Value::Null)
                            .unwrap_or_default()["state"]
                            .clone()
                    }
                    Assistant(Disconnected) => snapshot["assistant"] = Value::Null,
                    Assistant(Event(e)) => snapshot["assistant"] = e.data["state"].clone(),
                }
                state.send_if_modified(|old| {
                    if *old == snapshot {
                        return false;
                    }
                    *old = snapshot.clone();
                    true
                });
            }
        });
        station
    }

    pub fn command(&self, method: &str, p: Value) -> RpcResult {
        let (link, params) = match method {
            // ambilightd validates the complete set of fields and their ranges.
            "ambient.set" => (&self.ambient, p),
            "ring.music" => (&self.main, json!({"style":p["style"]})),
            "volume.set" if p["level"].as_u64().is_some_and(|n| n <= 100) => {
                (&self.main, json!({"level":p["level"]}))
            }
            "volume.mute" if p["muted"].is_boolean() => (&self.main, json!({"muted":p["muted"]})),
            "dnd.set" if p.get("on").is_some_and(|v| v.is_boolean() || v.is_null()) => {
                (&self.main, json!({"on":p["on"]}))
            }
            "media.command"
                if matches!(
                    p["cmd"].as_str(),
                    Some("play" | "pause" | "play_pause" | "stop" | "previous" | "next")
                ) =>
            {
                (
                    &self.media,
                    json!({"cmd":p["cmd"],"source":"home_assistant"}),
                )
            }
            _ => {
                return Err(RpcError::refused(
                    "unsupported speaker command or parameters",
                ))
            }
        };
        link.call(method, params).map(|_| json!({"ok":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_active_player_is_forwarded() {
        let p = player(
            &json!({"active":"b","players":[{"id":"a"},{"id":"b","app":"TIDAL","state":"playing","queue":{"private":true}}]}),
        );
        assert_eq!(p["state"], "playing");
        assert!(p.get("queue").is_none());
        assert_eq!(player(&json!({"players":[]}))["state"], "idle");
    }
}
