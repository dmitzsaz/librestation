//! Live station settings. Keep the current detector until its replacement
//! has loaded and the new selection has been saved successfully.
use crate::{config, dnd, spotter, tzdb, Maind, Msg};
use ls_ipc::voice::WakeWord;
use ls_ipc::{params, Request, RpcError, RpcResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::mpsc::Sender;
use std::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    city: Option<String>,
    timezone: Option<String>,
    time_format: Option<config::TimeFormat>,
    dnd_schedule: Option<Vec<config::DndWindow>>,
    wake_word: Option<WakeWord>,
}

pub(super) struct Pending {
    client: u64,
    id: Option<u64>,
    patch: Patch,
}

impl Maind {
    // The stored preference can differ after a failed load at boot.
    fn active_word(&self) -> WakeWord {
        self.voice_hub
            .as_ref()
            .and_then(|hub| hub.lock().unwrap().spotter.as_ref().map(|w| w.word))
            .unwrap_or_default()
    }

    /// A deferred reply keeps buttons, alarms and rendering responsive while
    /// the child loads its model. Other settings can still be updated.
    pub(super) fn prepare_settings(
        &mut self,
        tx: &Sender<Msg>,
        client: u64,
        req: &Request,
    ) -> Result<Option<Value>, RpcError> {
        for key in ["wake_word", "city", "timezone"] {
            if req.params.get(key).is_some_and(|v| !v.is_string()) {
                return Err(RpcError::bad_params(format!("{key} must be a string")));
            }
        }
        let mut patch: Patch = params(&req.params)?;
        if let Some(city) = &mut patch.city {
            let trimmed = city.trim_matches(' ');
            if !city.is_empty() && !ls_ipc::valid_place_name(trimmed) {
                return Err(RpcError::bad_params("invalid city"));
            }
            *city = trimmed.to_owned();
        }
        if let Some(zone) = &patch.timezone {
            if !zone.is_empty() && !tzdb::names().any(|name| name == zone) {
                return Err(RpcError::bad_params("unknown time zone"));
            }
        }
        if patch.wake_word.is_some() && self.pending_settings.is_some() {
            return Err(RpcError::refused("wake word change in progress"));
        }
        let Some(word) = patch
            .wake_word
            .filter(|w| *w != WakeWord::Custom && *w != self.active_word())
        else {
            return self.set_settings(patch, None).map(Some);
        };
        if !spotter::options(&self.cfg.voice).contains(&word) {
            return Err(RpcError::bad_params("wake word unavailable on this device"));
        }
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("wake-load".into())
            .spawn(move || {
                let _ = tx.send(Msg::WakeReady(spotter::Worker::start(word)));
            })
            .map_err(|e| RpcError::refused(e.to_string()))?;
        self.pending_settings = Some(Pending {
            client,
            id: req.id,
            patch,
        });
        Ok(None)
    }

    pub(super) fn finish_settings(&mut self, worker: std::io::Result<spotter::Worker>) {
        if let Some(p) = self.pending_settings.take() {
            let result = worker
                .map_err(|e| RpcError::refused(format!("wake word: {e}")))
                .and_then(|worker| self.set_settings(p.patch, Some(worker)));
            self.api.reply(p.client, p.id, result);
        }
    }

    pub(super) fn settings(&self) -> Value {
        json!({"city":self.cfg.geo.city.as_deref().unwrap_or_default(),
            "timezone":self.cfg.display.tz.as_deref().unwrap_or_default(),
            "time_format":self.cfg.display.time_format,"dnd_schedule":self.cfg.dnd.schedule,
            "wake_word":self.active_word(),"wake_word_options":spotter::options(&self.cfg.voice)})
    }

    fn set_settings(&mut self, patch: Patch, worker: Option<spotter::Worker>) -> RpcResult {
        let format = patch.time_format.unwrap_or(self.cfg.display.time_format);
        let schedule = patch.dnd_schedule.filter(|s| *s != self.cfg.dnd.schedule);
        let valid = |time: &str| {
            time.len() == 5
                && time.as_bytes()[2] == b':'
                && time
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| i == 2 || b.is_ascii_digit())
                && dnd::parse_hhmm(time).is_some()
        };
        if schedule.as_ref().is_some_and(|schedule| {
            schedule.len() > 8
                || schedule
                    .iter()
                    .any(|w| !valid(&w.from) || !valid(&w.to) || w.from == w.to)
        }) {
            return Err(RpcError::bad_params("invalid DND schedule"));
        }
        let word = patch.wake_word.unwrap_or(self.cfg.voice.wake_word);
        let changed = word != self.cfg.voice.wake_word;
        // An omitted field keeps its current value. An empty string restores GeoIP.
        let manual = |s: String| (!s.is_empty()).then_some(s);
        let city = patch.city.map(manual).filter(|v| v != &self.cfg.geo.city);
        let timezone = patch
            .timezone
            .map(manual)
            .filter(|v| self.cfg.display.utc_offset_minutes.is_some() || v != &self.cfg.display.tz);
        let mut fields = Vec::new();
        if let Some(v) = &city {
            fields.push(("geo.city", json!(v)));
        }
        if let Some(v) = &timezone {
            fields.push(("display.tz", json!(v)));
            if self.cfg.display.utc_offset_minutes.is_some() {
                fields.push(("display.utc_offset_minutes", Value::Null));
            }
        }
        if format != self.cfg.display.time_format {
            fields.push(("display.time_format", json!(format)));
        }
        if let Some(schedule) = &schedule {
            fields.push(("dnd.schedule", json!(schedule)));
        }
        if changed {
            fields.push(("voice.wake_word", json!(word)));
        }
        if !fields.is_empty() {
            ls_ipc::save_settings(self.config_path.as_deref(), &fields)?;
        }
        if city.is_some() || timezone.is_some() {
            if let Some(v) = city {
                self.cfg.geo.city = v;
            }
            if let Some(v) = timezone {
                self.cfg.display.tz = v;
                self.cfg.display.utc_offset_minutes = None;
                self.update_timezone();
            }
            self.emit("geo.changed", json!(self.geo));
        }
        if changed || worker.is_some() {
            self.cfg.voice.wake_word = word;
            if let Some(hub) = &self.voice_hub {
                hub.lock().unwrap().spotter = worker;
            }
        }
        self.cfg.display.time_format = format;
        if let Some(schedule) = schedule {
            let old = self.dnd.on();
            self.dnd = dnd::Dnd::new(&schedule);
            self.cfg.dnd.schedule = schedule;
            self.dnd.update(self.local_minute());
            self.last_dnd = None;
            self.dnd_changed(
                Instant::now(),
                (old != self.dnd.on()).then_some(self.dnd.on()),
                false,
            );
        }
        Ok(self.settings())
    }
}
