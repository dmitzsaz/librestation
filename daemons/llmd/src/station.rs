//! Mirror maind state without ever waiting on a socket in the voice loop.
use crate::{tools, Daemon, Input, Msg, Place};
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

/// Where the alarms ring, whatever city the user has chosen for the weather.
pub(super) fn set_home_zone(geo: &Value) {
    let zone = geo["home_timezone"].as_str();
    let zone = zone.or_else(|| geo["geo"]["timezone"].as_str());
    tools::clock::set_home_zone(zone.map(str::to_owned));
}

impl Place {
    pub(super) fn from_geo(v: &Value) -> Self {
        let geo = &v["geo"];
        if let Some(city) = v["city_override"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // Provider coordinates describe the detected city only.
            return Self {
                city: Some(city.into()),
                tz: v["tz"].as_str().map(str::to_string),
                ..Self::default()
            };
        }
        // Only retain city-scale precision for local forecasts.
        let coords = geo["lat"]
            .as_f64()
            .zip(geo["lon"].as_f64())
            .filter(|(lat, lon)| (-90.0..=90.0).contains(lat) && (-180.0..=180.0).contains(lon))
            .map(|(lat, lon)| ((lat * 10.0).round() / 10.0, (lon * 10.0).round() / 10.0));
        Self {
            coords,
            city: geo["city"].as_str().map(str::to_string),
            country: geo["country"].as_str().map(str::to_string),
            tz: v["tz"].as_str().map(str::to_string),
        }
    }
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
                set_home_zone(v);
                self.place = Place::from_geo(v);
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overriding_the_clock_keeps_the_city_and_overriding_the_city_drops_old_coordinates() {
        let mut v = json!({"geo":{"city":"First","lat":11.123,"lon":-24.562,"country":"AA","timezone":"Europe/Amsterdam"},
             "tz_source":"config","home_timezone":"Asia/Nicosia","tz":"EET-2EEST,M3.5.0/3,M10.5.0/4"});
        let p = Place::from_geo(&v);
        assert_eq!(p.city.as_deref(), Some("First"));
        assert_eq!(p.coords, Some((11.1, -24.6)));
        v["city_override"] = json!("Second");
        let p = Place::from_geo(&v);
        assert_eq!(p.city.as_deref(), Some("Second"));
        assert_eq!(p.coords, None);
        assert_eq!(p.country, None);
        assert_eq!(p.tz.as_deref(), v["tz"].as_str());
    }
}
