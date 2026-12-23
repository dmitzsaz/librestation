//! Mirror maind state without ever waiting on a socket in the voice loop.
use crate::{set_tz, tools, Daemon, Input, Msg, Place};
use ls_ipc::LinkEvent;
use serde_json::Value;
use std::time::{Duration, Instant};

const INITIAL: &[&str] = &[
    "mic.get",
    "volume.get",
    "timer.list",
    "alarm.list",
    "geo.get",
    "dnd.get",
];

#[derive(Default)]
pub(super) struct Refresh {
    running: bool,
    // Events carrying a full value win over an older read. For partial events
    // coalesce requests for another read after the current batch finishes.
    changed: Vec<&'static str>,
    queued: Vec<&'static str>,
}

pub(super) struct Snapshot {
    generation: u64,
    values: Vec<(&'static str, Value)>,
}

impl Daemon {
    pub(super) fn platform_event(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Connected => {
                self.refresh(INITIAL.to_vec());
                self.exec(self.assistant.state.ring());
            }
            LinkEvent::Disconnected => {
                self.sync = Refresh::default();
                self.dnd = true;
                self.timer_ringing = None;
                self.set_alarm_ringing(false);
            }
            LinkEvent::Event(e) => {
                let key = match e.event.as_str() {
                    "assistant.activate" => return self.input(Input::Activate),
                    "assistant.cancel" => return self.input(Input::Cancel),
                    "timer.finished" => {
                        // Block announcements immediately, even before timer.list arrives.
                        self.timer_ringing = e.data["id"].as_u64();
                        return self.refresh(vec!["timer.list"]);
                    }
                    "timer.dismissed" => return self.refresh(vec!["timer.list"]),
                    "geo.changed" => return self.refresh(vec!["geo.get"]),
                    "volume.changed" => "volume.get",
                    "mic.muted" => "mic.get",
                    "alarm.changed" => "alarm.list",
                    "dnd.changed" => "dnd.get",
                    _ => return,
                };
                if self.sync.running && !self.sync.changed.contains(&key) {
                    self.sync.changed.push(key);
                }
                self.station_value(key, &e.data);
            }
        }
    }

    fn refresh(&mut self, keys: Vec<&'static str>) {
        let Some(generation) = self.maind.generation() else {
            return;
        };
        if self.sync.running {
            for key in keys {
                if !self.sync.queued.contains(&key) {
                    self.sync.queued.push(key);
                }
            }
            return;
        }
        self.sync.running = true;
        let (maind, tx) = (self.maind.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut values = Vec::new();
            for key in keys {
                let left = deadline.saturating_duration_since(Instant::now());
                match maind.call_on_timeout(generation, key, Value::Null, left) {
                    Ok(value) => values.push((key, value)),
                    Err(e) if e.code == ls_ipc::codes::DISCONNECTED => return,
                    Err(e) if e.code == ls_ipc::codes::TIMEOUT => {
                        // Reconnect and request a fresh snapshot once maind recovers.
                        maind.reset(generation);
                        return;
                    }
                    Err(e) => log::warn!("maind {key}: {e}"),
                }
            }
            let _ = tx.send(Msg::Snapshot(Snapshot { generation, values }));
        });
    }

    pub(super) fn apply_snapshot(&mut self, snapshot: Snapshot) {
        if self.maind.generation() != Some(snapshot.generation) {
            return;
        }
        let refresh = std::mem::take(&mut self.sync);
        for (key, value) in snapshot.values {
            if !refresh.changed.contains(&key) && !refresh.queued.contains(&key) {
                self.station_value(key, &value);
            }
        }
        if !refresh.queued.is_empty() {
            self.refresh(refresh.queued);
        }
    }

    fn station_value(&mut self, key: &str, v: &Value) {
        match key {
            "volume.get" => self.volume(v),
            "mic.get" => self.input(Input::MicMuted(v["muted"] == true)),
            "dnd.get" => self.dnd = v["on"] != false,
            "timer.list" => self.timer_ringing = v["ringing"]["id"].as_u64(),
            "alarm.list" => self.sync_clock_alarm(v),
            "geo.get" => {
                let s = |x: &Value| x.as_str().map(str::to_string);
                let place = Place {
                    city: s(&v["geo"]["city"]),
                    country: s(&v["geo"]["country"]),
                    tz: s(&v["tz"]),
                };
                if let Some(tz) = place
                    .tz
                    .as_deref()
                    .filter(|tz| self.place.tz.as_deref() != Some(*tz))
                {
                    set_tz(tz);
                }
                tools::clock::set_home_zone(s(&v["geo"]["timezone"]));
                self.place = place;
            }
            _ => unreachable!(),
        }
    }
}
