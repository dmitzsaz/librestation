//! Live LED snapshots and deltas. Only subscribe while the app has a viewer.
use base64::{engine::general_purpose::STANDARD, Engine};
use ls_ipc::{Link, LinkEvent};
use serde_json::{json, Map, Value};
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::broadcast;

type Picture = Map<String, Value>;

pub struct Frames {
    last: Mutex<Picture>,
    tx: broadcast::Sender<String>,
    start: Instant,
}

impl Frames {
    pub fn new() -> Self {
        Self {
            last: Mutex::default(),
            tx: broadcast::channel(64).0,
            start: Instant::now(),
        }
    }
    pub fn watched(&self) -> bool {
        self.tx.receiver_count() > 0
    }

    pub fn watch(&self) -> (Option<String>, broadcast::Receiver<String>) {
        let last = self.last.lock().unwrap();
        let now = last
            .contains_key("t")
            .then(|| Value::Object(last.clone()).to_string());
        (now, self.tx.subscribe())
    }

    pub fn subscribe(&self, link: &Link, topic: &str, active: bool) {
        let Some(g) = link.generation() else {
            if active {
                self.set(topic, &Value::Null);
            }
            return;
        };
        let method = if active { "subscribe" } else { "unsubscribe" };
        let result = link.call_on(g, method, json!({"topics":[topic]}));
        if result.is_err() {
            link.reset(g);
            return;
        }
        if active {
            match link.call_on(g, topic, Value::Null) {
                Ok(data) => self.set(topic, &data),
                Err(_) => link.reset(g),
            }
        }
    }

    pub fn on(&self, link: &Link, topic: &str, event: &LinkEvent) {
        match event {
            LinkEvent::Connected => self.subscribe(link, topic, true),
            LinkEvent::Disconnected => self.set(topic, &Value::Null),
            LinkEvent::Event(e) if e.event == topic => self.set(topic, &e.data),
            _ => {}
        }
    }

    pub fn clear(&self) {
        self.last.lock().unwrap().clear();
    }

    fn set(&self, topic: &str, data: &Value) {
        let mut last = self.last.lock().unwrap();
        let mut delta = Picture::new();
        let mut part = |key: &str, leds: Vec<u8>| {
            let encoded = Value::String(STANDARD.encode(leds));
            if last.get(key) != Some(&encoded) {
                delta.insert(key.into(), encoded);
            }
        };
        if topic == "display.frame" {
            part("screen", bytes(&data["screen"]));
            part("ring", bytes(&data["ring"]));
        } else {
            part("light", zones(&bytes(data)));
        }
        if !delta.is_empty() {
            last.extend(delta.clone());
            if !last.contains_key("t") {
                if !last.contains_key("screen") || !last.contains_key("light") {
                    return;
                }
                delta = last.clone();
            }
            delta.insert("t".into(), json!(self.start.elapsed().as_millis() as u64));
            last.insert("t".into(), delta["t"].clone());
            let _ = self.tx.send(Value::Object(delta).to_string());
        }
    }
}

/// All numbers in it, however nested.
fn bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Array(a) => a.iter().flat_map(bytes).collect(),
        v => v.as_u64().map(|n| n.min(255) as u8).into_iter().collect(),
    }
}

/// Framebuffer of the rear light (B, G, R words up to 511 per zone, gamma 2) → RGB before gamma.
fn zones(fb: &[u8]) -> Vec<u8> {
    let level = |lo: u8, hi: u8| {
        let v = u16::from_le_bytes([lo, hi]).min(511) as f32 / 511.0;
        (v.sqrt() * 255.0).round() as u8
    };
    fb.as_chunks::<6>()
        .0
        .iter()
        .flat_map(|z| [level(z[4], z[5]), level(z[2], z[3]), level(z[0], z[1])])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leds_as_bytes() {
        assert_eq!(
            bytes(&json!([[1, 2, 3], [255, 0, 7]])),
            [1, 2, 3, 255, 0, 7]
        );
        assert!(bytes(&Value::Null).is_empty());
        // The stock violet #6B0FFF at full brightness.
        let violet = zones(&[0xff, 0x01, 0x02, 0x00, 0x5a, 0x00]);
        assert_eq!(violet, [107, 16, 255]);
    }

    #[test]
    fn snapshot_and_only_changed_parts() {
        let f = Frames::new();
        let (initial, mut rx) = f.watch();
        assert!(initial.is_none());
        f.set("display.frame", &json!({"screen":[1],"ring":[[2,3,4]]}));
        assert!(rx.try_recv().is_err());
        f.set("ambient.frame", &Value::Null);
        let first: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(first["screen"], "AQ==");
        f.set("display.frame", &json!({"screen":[1],"ring":[[2,3,5]]}));
        let delta: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert!(delta.get("screen").is_none());
        let latest: Value = serde_json::from_str(&f.watch().0.unwrap()).unwrap();
        assert_eq!(latest["ring"], delta["ring"]);
        assert_eq!(latest["screen"], first["screen"]);
    }
}
