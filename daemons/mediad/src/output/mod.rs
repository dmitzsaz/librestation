//! The one way of all music to the speakers. PCM never passes through the JSON event loop.
mod dsp;
mod rate;
mod stream;

use crate::coordinator::{Coordinator, FocusMode, PlayState};
use dsp::Settings;
use ls_ipc::{
    params,
    room::{Observation, Profile, Switch, MAX_BANDS},
    RpcError, RpcResult, Server,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub pcm: String,
    /// How much quieter the music gets while the assistant speaks.
    pub duck_db: f64,
    pub duck_ramp_ms: u64,
    /// Room correction: the speaker, its measured profiles and the saved switch.
    pub model: String,
    pub profile_dir: PathBuf,
    pub state_file: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pcm: "speakers".into(),
            duck_db: -20.,
            duck_ramp_ms: 300,
            model: "orion".into(),
            profile_dir: "/data/librestation/etc/room".into(),
            state_file: "/data/librestation/var/room-enabled".into(),
        }
    }
}

#[derive(Deserialize)]
struct Capture {
    rate: u32,
    mics: usize,
    refs: usize,
    ready: bool,
}

pub struct Output {
    state_file: PathBuf,
    /// Gain of the music under a `duck` focus.
    ducked: f64,
    profile: Option<Arc<Profile>>,
    settings: Arc<Mutex<Settings>>,
    capture: Option<u64>,
    epoch: u64,
    ready: bool,
    // Keep windows from different sources or volume settings separate.
    measuring: Option<(u64, u64, u64)>,
    previous: [Option<f64>; MAX_BANDS],
    updates: u64,
}

impl Output {
    pub fn start(config: Config) -> Result<Self, String> {
        if config.pcm.is_empty() {
            return Err("empty output PCM".into());
        }
        let profile = Profile::load(&config.model, &config.profile_dir)
            .map(Arc::new)
            .inspect_err(|e| log::warn!("room correction unavailable: {e}"))
            .ok();
        let enabled = profile.is_some()
            && match std::fs::read(&config.state_file).as_deref() {
                Ok(b"1") => true,
                Ok(b"0") => false,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                _ => {
                    log::warn!(
                        "invalid or unreadable room switch: {}",
                        config.state_file.display()
                    );
                    false
                }
            };
        let settings = Arc::new(Mutex::new(Settings {
            enabled,
            ramp_ms: config.duck_ramp_ms,
            ..Settings::default()
        }));
        stream::serve(config.pcm, profile.clone(), settings.clone()).map_err(|e| e.to_string())?;
        Ok(Self {
            state_file: config.state_file,
            ducked: 10f64.powf(config.duck_db.min(0.) / 20.),
            profile,
            settings,
            capture: None,
            epoch: 0,
            ready: false,
            measuring: None,
            previous: [None; MAX_BANDS],
            updates: 0,
        })
    }

    pub fn room(&mut self, client: u64, method: &str, p: &Value, api: &Server) -> RpcResult {
        let profile = self
            .profile
            .as_deref()
            .ok_or_else(|| RpcError::refused("room profile unavailable"))?;
        match method {
            "room.capture" => {
                let info: Capture = params(p)?;
                if self.capture.is_some_and(|id| id != client) {
                    return Err(RpcError::refused("analyzer already connected"));
                }
                self.capture = profile
                    .supports_capture(info.rate, info.mics, info.refs)
                    .then_some(client);
                self.ready = info.ready;
                self.measuring = None;
            }
            "room.sample" => {
                let sample: Observation = params(p)?;
                if self.capture != Some(client)
                    || self.measuring.is_none()
                    || sample.epoch != self.epoch
                {
                    return Err(RpcError::refused("stale room measurement"));
                }
                if sample.excess.len() != profile.center_bins.len() {
                    return Err(RpcError::bad_params("invalid band count"));
                }
                if !adapt(
                    &mut self.settings.lock().unwrap(),
                    &mut self.previous,
                    &sample.excess,
                    profile.max_cut_db,
                ) {
                    return Ok(Value::Null);
                }
                self.updates += 1;
            }
            "room.get" | "room.set" => {
                let current = self.settings.lock().unwrap().enabled;
                let enabled = match method {
                    "room.set" => params::<Switch>(p)?.enabled,
                    _ => current,
                };
                // Allow disabling a saved preference after losing the analyzer.
                if !self.available() && (enabled || !current) {
                    return Err(RpcError::refused("room analyzer unavailable"));
                }
                if current == enabled {
                    return Ok(self.status());
                }
                ls_ipc::write_atomic(&self.state_file, if enabled { b"1" } else { b"0" })
                    .map_err(|e| RpcError::new(RpcError::INTERNAL, e.to_string()))?;
                self.settings.lock().unwrap().enabled = enabled;
                let state = self.status();
                api.emit("room.changed", state.clone());
                return Ok(state);
            }
            _ => return Err(RpcError::no_method(method)),
        }
        api.emit("room.changed", self.status());
        Ok(Value::Null)
    }

    pub fn disconnect(&mut self, client: u64) -> bool {
        if self.capture == Some(client) {
            self.capture = None;
            self.measuring = None;
            true
        } else {
            false
        }
    }

    fn available(&self) -> bool {
        self.capture.is_some() || self.updates > 0
    }

    pub fn status(&self) -> Value {
        let Some(profile) = self.profile.as_deref().filter(|_| self.available()) else {
            return Value::Null;
        };
        let settings = *self.settings.lock().unwrap();
        json!({"enabled":settings.enabled,"profile":profile.model,
            "analyzer_available":self.capture.is_some(),"updates":self.updates,
            "bands":profile.center_bins.iter().enumerate().map(|(i,&k)|
                json!({"hz":profile.hz(k),"gain_db":-settings.cut_db[i]})).collect::<Vec<_>>()})
    }

    pub fn sync(&mut self, coord: &Coordinator, volume: Option<&Value>, api: &Server) {
        let focus = coord.focus_mode();
        let on = {
            let mut s = self.settings.lock().unwrap();
            s.duck = if matches!(focus, Some(FocusMode::Duck)) {
                self.ducked
            } else {
                1.
            };
            s.enabled
        };
        let Some(client) = self.capture else { return };
        let level = volume
            .filter(|v| v["muted"] == false)
            .and_then(|v| v["level"].as_u64())
            .filter(|&n| n > 0);
        let requested = coord
            .active()
            .filter(|p| on && self.ready && focus.is_none() && p.state == PlayState::Playing)
            .zip(level)
            .map(|(p, level)| (p.client, p.played_seq, level));
        if requested != self.measuring {
            self.measuring = requested;
            self.epoch = self.epoch.wrapping_add(1);
            self.previous.fill(None);
            let request = if requested.is_some() {
                json!({"epoch":self.epoch,"profile":self.profile.as_deref()})
            } else {
                Value::Null
            };
            api.send_to(client, "media.room", request);
        }
    }
}

// Two independent windows must agree. Estimate an absolute target from the
// post-processing speaker reference, never integrate the same cut repeatedly.
fn adapt(
    settings: &mut Settings,
    last: &mut [Option<f64>],
    sample: &[Option<f64>],
    limit: f64,
) -> bool {
    let mut changed = false;
    for ((gain, old), &new) in settings.cut_db.iter_mut().zip(last).zip(sample) {
        if let (Some(a), Some(b)) = (*old, new) {
            if (a - b).abs() <= 1.5 {
                let target = ((a + b) * 0.5 - 0.4).clamp(0., limit);
                let delta = (target - *gain).clamp(-0.5, 0.5);
                if delta.abs() >= 0.05 {
                    *gain += delta;
                    changed = true
                }
            }
        }
        *old = new;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unreliable_input_freezes_and_moving_releases_old_cuts() {
        let mut s = Settings::default();
        let mut old = [None; 2];
        for _ in 0..10 {
            adapt(&mut s, &mut old, &[Some(8.), None], 3.);
        }
        assert_eq!(&s.cut_db[..2], &[3., 0.]);
        assert!(!adapt(&mut s, &mut old, &[None, Some(3.)], 3.));
        assert!(!adapt(&mut s, &mut old, &[Some(-2.), Some(-3.)], 3.));
        for _ in 0..10 {
            adapt(&mut s, &mut old, &[Some(-2.), Some(2.)], 3.);
        }
        assert_eq!(&s.cut_db[..2], &[0., 1.6]);
    }
}
