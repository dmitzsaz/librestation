//! Fast, explicit GPT-Live delegations and the offline chime shared by timers and alarms.

use crate::audio::{Player, Sink};
use crate::thinker::DeviceCall;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub const VOICE: &str = "- This speaker has local countdown timers. For an explicit request to start one timer, immediately delegate exactly timer_start followed by a JSON object with total integer seconds (1 to 86400) and optional label. Example for eight minutes: timer_start {\"seconds\":480,\"label\":\"пельмени\"}. Ask for missing duration. To silence a ringing timer delegate exactly timer_dismiss. For remaining time, cancellation or complex requests delegate the full request in words. Always wait for confirmation. Never simulate a timer or end the conversation to stop a timer.\n";
pub const ALARM_VOICE: &str = "- This speaker also has alarms for local clock times. Delegate alarm requests in the user's words, preserving the time, date, repeat days and label. Ask for the time if missing. To silence an alarm ringing now, immediately delegate exactly alarm_dismiss. To cancel, disable or edit a scheduled alarm, delegate the full request. Wait for confirmation and keep the conversation open.\n";

pub fn start(device: &DeviceCall, args: &Value) -> Result<Value, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Start {
        seconds: u64,
        label: Option<String>,
    }
    if !args.is_object() {
        return Err("expected timer arguments as an object".into());
    }
    let Start { seconds, label } =
        serde_json::from_value(args.clone()).map_err(|_| "expected seconds and optional label")?;
    if !(1..=86400).contains(&seconds) {
        return Err("timer length must be 1 s … 24 h".into());
    }
    device(
        "maind",
        "timer.start",
        json!({"seconds":seconds,"label":label}),
    )
}

pub fn cancel(device: &DeviceCall, args: &Value) -> Result<Value, String> {
    // An empty maind request cancels *everything*. Never turn a malformed id into one.
    let params = match (args.get("id"), args.get("all")) {
        (Some(id), None | Some(Value::Bool(false))) if id.as_u64().is_some_and(|id| id > 0) => {
            json!({"id":id})
        }
        (None, Some(Value::Bool(true))) => json!({}),
        _ => return Err("provide a timer id or explicitly set all=true".into()),
    };
    device("maind", "timer.cancel", params)
}

/// Only handle a dedicated delegation, never scan a transcript or tool output.
/// Free-form delegations keep using the thinking model with the same device tools.
pub fn direct(device: &DeviceCall, text: &str) -> Option<String> {
    if text == "alarm_dismiss" {
        return Some(match device("maind", "alarm.dismiss", Value::Null) {
            Ok(v) if v["dismissed"] == true => "Сигнал будильника выключен.".into(),
            Ok(_) => "Сейчас ни один будильник не звонит.".into(),
            Err(e) => {
                log::warn!("alarm dismiss: {e}");
                "Не удалось подтвердить выключение сигнала будильника.".into()
            }
        });
    }
    let result = if text == "timer_dismiss" {
        device("maind", "timer.dismiss", Value::Null).map(|v| {
            if v["dismissed"] == true {
                "Сигнал таймера выключен.".to_owned()
            } else {
                "Сейчас ни один таймер не звонит.".to_owned()
            }
        })
    } else {
        let args = text.strip_prefix("timer_start ")?;
        let params = serde_json::from_str::<Value>(args).ok()?;
        start(device, &params).and_then(|v| {
            let seconds = v["duration_ms"].as_u64().ok_or("missing duration")? / 1000;
            let mut duration = Vec::new();
            for (value, unit) in [
                (seconds / 3600, "ч"),
                (seconds / 60 % 60, "мин"),
                (seconds % 60, "с"),
            ] {
                if value > 0 {
                    duration.push(format!("{value} {unit}"));
                }
            }
            Ok(format!("Таймер на {} запущен.", duration.join(" ")))
        })
    };
    Some(result.unwrap_or_else(|e| {
        log::warn!("timer request: {e}");
        "Не удалось подтвердить команду таймера.".into()
    }))
}

pub struct Chime {
    next: Instant,
    player: Player,
    pcm: Vec<i16>,
}

impl Chime {
    pub fn new(sink: Sink) -> Result<Self, String> {
        const RATE: u32 = 48_000;
        let mut pcm = Vec::new();
        // Three short notes with a soft attack and decay, distinct from the wake sound.
        for hz in [880.0, 1174.66, 880.0] {
            for i in 0..RATE / 5 {
                let t = i as f32 / RATE as f32;
                let envelope =
                    (t / 0.006).min(1.0) * (-t / 0.055).exp() * ((0.2 - t) / 0.02).min(1.0);
                pcm.push((7000.0 * envelope * (std::f32::consts::TAU * hz * t).sin()) as i16);
            }
        }
        let player = Player::start(&sink, RATE)?;
        Ok(Self {
            next: Instant::now(),
            player,
            pcm,
        })
    }

    pub fn tick(&mut self, now: Instant) {
        if now >= self.next {
            self.player.enqueue(self.pcm.clone());
            self.next = now + Duration::from_secs(4);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn only_dedicated_commands_skip_the_thinker() {
        let device: DeviceCall = Arc::new(|svc, method, params| {
            assert_eq!(svc, "maind");
            match method {
                "timer.start" => {
                    assert_eq!(params, json!({"seconds":480,"label":"пельмени"}));
                    Ok(json!({"duration_ms":480000,"id":2}))
                }
                "timer.dismiss" => Ok(json!({"dismissed":true})),
                "alarm.dismiss" => Ok(json!({"dismissed":true})),
                _ => panic!("unexpected {method}"),
            }
        });
        assert!(direct(&device, "расскажи про timer_dismiss").is_none());
        assert!(direct(&device, "расскажи про alarm_dismiss").is_none());
        assert!(direct(&device, "таймер на восемь минут").is_none());
        assert!(direct(&device, "timer_start {} extra").is_none());
        assert_eq!(
            direct(&device, r#"timer_start {"seconds":480,"label":"пельмени"}"#).unwrap(),
            "Таймер на 8 мин запущен."
        );
        assert_eq!(
            direct(&device, "timer_dismiss").unwrap(),
            "Сигнал таймера выключен."
        );
        assert_eq!(
            direct(&device, "alarm_dismiss").unwrap(),
            "Сигнал будильника выключен."
        );
    }

    #[test]
    fn no_accidental_cancellation_or_unconfirmed_success() {
        let device: DeviceCall = Arc::new(|_, _, _| panic!("should not call maind"));
        for args in [
            json!({}),
            json!({"id":"3"}),
            json!({"id":0}),
            json!({"id":1,"all":true}),
            Value::Null,
        ] {
            assert!(cancel(&device, &args).is_err());
        }
        for args in [
            json!([60, null]),
            json!({"seconds":0}),
            json!({"seconds":86401}),
            json!({"seconds":12,"minutes":2}),
        ] {
            assert!(start(&device, &args).is_err());
        }
        let offline: DeviceCall = Arc::new(|_, _, _| Err("offline".into()));
        assert!(direct(&offline, r#"timer_start {"seconds":30}"#)
            .unwrap()
            .starts_with("Не удалось"));
    }
}
