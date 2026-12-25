//! Fast, explicit GPT-Live delegations for timers and alarms.

use crate::thinker::DeviceCall;
use serde::Deserialize;
use serde_json::{json, Value};

pub const VOICE: &str = "- This speaker has local countdown timers. For an explicit request to start one timer, immediately delegate exactly timer_start followed by a JSON object with total integer seconds (1 to 86400) and optional label. Example for eight minutes: timer_start {\"seconds\":480}. Add \"label\" only when the user says what the timer is for, in their own words. Ask for missing duration. To silence a ringing timer delegate exactly timer_dismiss. For remaining time, cancellation or complex requests delegate the full request in words. Always wait for confirmation. Never simulate a timer or end the conversation to stop a timer.\n";
pub const ALARM_VOICE: &str = "- This speaker also has alarms for local clock times. To silence a ringing alarm, immediately delegate exactly alarm_dismiss without a preamble. Confirm briefly in a clear voice only after success. For scheduling, disabling or editing alarms delegate the user's words, preserving the time, date, repeat days and label. Ask for a missing time when scheduling. Wait for confirmation and keep the conversation open.\n";
pub const RINGING: &str = "A clock alarm is ringing on this speaker right now. For a direct request to stop this sound (e.g. «выключи будильник» or «стоп» directed at the alarm), use alarm_dismiss immediately. Keep its schedule and the conversation open. Only use end_session to end the conversation. If the target is unclear, ask. Do nothing on this status update alone.";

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

/// A clock command that runs without the thinking model.
pub enum Direct {
    AlarmDismiss,
    TimerDismiss,
    Start(Value),
}

impl Direct {
    /// Only an exact protocol line. Words around it mean a normal request.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "alarm_dismiss" => Some(Self::AlarmDismiss),
            "timer_dismiss" => Some(Self::TimerDismiss),
            text => serde_json::from_str(text.strip_prefix("timer_start ")?)
                .ok()
                .map(Self::Start),
        }
    }

    pub fn run(self, device: &DeviceCall) -> String {
        let result = match self {
            Self::AlarmDismiss => {
                return match device("maind", "alarm.dismiss", Value::Null) {
                    Ok(v) if v["dismissed"] == true => "Сигнал будильника выключен.".into(),
                    Ok(_) => "Сейчас ни один будильник не звонит.".into(),
                    Err(e) => {
                        log::warn!("alarm dismiss: {e}");
                        "Не удалось подтвердить выключение сигнала будильника.".into()
                    }
                }
            }
            Self::TimerDismiss => device("maind", "timer.dismiss", Value::Null).map(|v| {
                if v["dismissed"] == true {
                    "Сигнал таймера выключен.".to_owned()
                } else {
                    "Сейчас ни один таймер не звонит.".to_owned()
                }
            }),
            Self::Start(params) => start(device, &params).and_then(|v| {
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
            }),
        };
        result.unwrap_or_else(|e| {
            log::warn!("timer request: {e}");
            "Не удалось подтвердить команду таймера.".into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn direct(device: &DeviceCall, text: &str) -> Option<String> {
        Direct::parse(text).map(|cmd| cmd.run(device))
    }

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
        assert!(direct(&offline, "alarm_dismiss")
            .unwrap()
            .starts_with("Не удалось"));
        let inactive: DeviceCall = Arc::new(|_, _, _| Ok(json!({"dismissed":false})));
        assert_eq!(
            direct(&inactive, "alarm_dismiss").unwrap(),
            "Сейчас ни один будильник не звонит."
        );
        assert!(direct(&offline, r#"timer_start {"seconds":30}"#)
            .unwrap()
            .starts_with("Не удалось"));
    }
}
