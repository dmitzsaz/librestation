//! What a command comes down to, and how it is carried out.
use super::{
    api::Intent::{self, *},
    forecast, lighting,
    lights::{self, Room},
    music, query, schedule, Target,
};
use crate::{
    hass,
    thinker::{station_tool, DeviceCall},
    timer,
};
use serde_json::{json, Value};

pub(super) enum Action {
    /// Independent operations in the order they were asked for.
    Sequence(Vec<(Intent, Action)>),
    Speaker(Intent),
    Lighting(lighting::Setting),
    Playback(music::Plan),
    /// A request to Home Assistant, and what to say when it is accepted.
    Home(hass::Home, Value, String),
    Readings(String, hass::Readings),
    Forecast(forecast::Request),
    Media(&'static str, String),
    Level(u8),
    Timer(timer::Direct),
    CancelTimer(u64),
    /// With the alarm as it was, if it is not a new one.
    SetAlarm(Value, Option<Value>),
    DeleteAlarm(Value),
    /// The reason is for the log.
    Reply(&'static str, String),
    /// Nothing can be done until the user answers.
    Ask(&'static str, String),
}

impl Action {
    /// Reads state and changes nothing. None if it cannot be done.
    pub fn prepare(
        target: &Target,
        intent: Intent,
        device: &DeviceCall,
        choose: &music::Choose,
    ) -> Option<Self> {
        match target {
            Target::Answer(room, day) => query::answer(intent, *room, *day, device),
            Target::Lights(room) => lights::prepare(*room, intent == LightsOn),
            Target::Lighting(setting) => setting.prepare(),
            Target::Playback(request) => request.prepare(device, choose),
            Target::Device(Some(order)) => order.prepare(),
            Target::Device(None) => Some(Self::Ask(
                "clarify_device",
                "Какое именно устройство?".into(),
            )),
            Target::Clock(clock) => schedule::prepare(clock, device),
            Target::Level(level) => Some(Self::Level(*level)),
            Target::LevelBy(step) => {
                let now = device("maind", "volume.get", Value::Null).ok()?;
                let level = i64::try_from(now["level"].as_u64()?).ok()? + i64::from(*step);
                log::info!("decisions: volume={} step={step}", now["level"]);
                Some(Self::Level(level.clamp(0, 100) as u8))
            }
            Target::Plain => match intent {
                AllOff => all_off(device),
                Play | Resume | Pause | Stop | Next | Previous => player(intent, device, choose),
                _ => Some(Self::Speaker(intent)),
            },
        }
    }

    pub fn outcome(&self) -> &'static str {
        match self {
            Self::Sequence(_) => "sequence",
            Self::Reply(reason, _) | Self::Ask(reason, _) => reason,
            Self::Readings(..) => "live_measurement",
            Self::Forecast(_) => "forecast_lookup",
            _ => "ready",
        }
    }

    /// None if there is no confirmation. A write may have succeeded even so.
    /// Never repeat it, and never retry through a thinker.
    pub fn execute(self, device: &DeviceCall) -> Option<String> {
        let call = |name, args| station_tool(device, name, &args)?.ok();
        match self {
            Self::Sequence(steps) => {
                let mut said = Vec::new();
                // Who plays the first music, if anybody does. The queue of an
                // idle player would start at once and replace it.
                let mut playing: Option<Option<String>> = None;
                for (intent, step) in steps {
                    let service = match &step {
                        Self::Playback(plan) => plan.service().map(str::to_owned),
                        _ => None,
                    };
                    if intent == Enqueue && playing.as_ref().is_some_and(|p| *p != service) {
                        said.push("Вторую музыку в очередь не добавляю.".to_owned());
                        continue;
                    }
                    let done = step.execute(device);
                    if intent == NamedPlay {
                        playing = Some(service.filter(|_| done.is_some()));
                    }
                    said.push(done.unwrap_or_else(|| {
                        log::warn!("decisions: action_unconfirmed");
                        "Для одной из команд подтверждения нет.".into()
                    }));
                }
                Some(said.join(" "))
            }
            Self::Reply(_, text) | Self::Ask(_, text) | Self::Readings(text, _) => Some(text),
            // The daemon looks it up.
            Self::Forecast(_) => None,
            Self::Lighting(setting) => setting.execute(device),
            Self::Playback(plan) => plan.execute(device),
            Self::Home(mut home, args, done) => {
                let result = home.call("hass_control", &args).ok()?;
                (result["accepted"] == true).then_some(done)
            }
            Self::DeleteAlarm(before) => schedule::delete_alarm(device, &before),
            Self::SetAlarm(params, before) => schedule::set_alarm(device, params, before),
            Self::Timer(command) => Some(command.run(device)),
            Self::CancelTimer(id) => {
                let result = call("timer_cancel", json!({"id":id}))?;
                let [timer] = result["cancelled"].as_array()?.as_slice() else {
                    return None;
                };
                (timer["id"] == id).then(|| "Таймер отменён.".into())
            }
            Self::Level(level) => {
                let result = call("volume_set", json!({"level":level}))?;
                Some(format!("Громкость {}%.", result["level"].as_u64()?))
            }
            Self::Media(cmd, player) => {
                call("media", json!({"cmd":cmd, "player":player}))?;
                let text = match cmd {
                    "play" => "Возобновляю музыку.",
                    "stop" => "Останавливаю музыку.",
                    "pause" => "Ставлю на паузу.",
                    "next" => "Переключаю на следующий трек.",
                    _ => "Возвращаюсь к предыдущему треку.",
                };
                Some(text.into())
            }
            Self::Speaker(intent) => speaker(intent, device),
        }
    }
}

fn speaker(intent: Intent, device: &DeviceCall) -> Option<String> {
    let text = match intent {
        Louder | Quieter => {
            let steps = if intent == Louder { 1 } else { -1 };
            let result = device("maind", "volume.step", json!({"steps":steps})).ok()?;
            return Some(format!("Громкость {}%.", result["level"].as_u64()?));
        }
        DndOn | DndOff => {
            let on = intent == DndOn;
            let v = device("maind", "dnd.set", json!({"on":on})).ok()?;
            match on {
                _ if v["on"] != on => return None,
                true => "Режим «Не беспокоить» включён.",
                false => "Режим «Не беспокоить» выключен.",
            }
        }
        StripOn | StripOff => {
            let on = intent == StripOn;
            let v = station_tool(device, "ambient_set", &json!({"on":on}))?.ok()?;
            match on {
                _ if v["output"] != "device" || v["on"] != on => return None,
                true if v["dnd"] == true => {
                    "Подсветка останется тёмной до конца режима «Не беспокоить»."
                }
                true => "Подсветка включена.",
                false => "Подсветка выключена.",
            }
        }
        _ => return None,
    };
    Some(text.into())
}

/// The lights of the whole home, the strip and the music.
fn all_off(device: &DeviceCall) -> Option<Action> {
    let mut steps = vec![
        (LightsOff, lights::prepare(Room::Everywhere, false)?),
        (StripOff, Action::Speaker(StripOff)),
    ];
    let status = device("mediad", "media.status", Value::Null).ok()?;
    let sounding = music::current(&status).filter(|p| {
        // The conversation itself has paused it, only to go on afterwards.
        matches!(p["state"].as_str(), Some("playing" | "buffering")) || p["paused_by_focus"] == true
    });
    if let Some(id) = sounding.and_then(|p| p["id"].as_str()) {
        steps.push((Stop, Action::Media("stop", id.to_owned())));
    }
    Some(Action::Sequence(steps))
}

/// A button of the active player.
fn player(intent: Intent, device: &DeviceCall, choose: &music::Choose) -> Option<Action> {
    let status = device("mediad", "media.status", Value::Null).ok()?;
    let player = music::current(&status);
    let state = player.and_then(|p| p["state"].as_str());
    let idle = matches!(state, None | Some("idle" | "stopped"));
    // Between two tracks the player is loading the next one.
    let playing = matches!(state, Some("playing" | "buffering"));
    if intent == Play && idle && status["source"] != "app" {
        return music::Request::Library.prepare(device, choose);
    }
    if intent == Resume && idle {
        let text = "Нет музыки на паузе.".into();
        return Some(Action::Reply("no_paused_player", text));
    }
    if matches!(intent, Play | Resume) && playing {
        let text = "Музыка уже играет.".into();
        return Some(Action::Reply("already_playing", text));
    }
    let player = player?;
    let cmd = match intent {
        Play | Resume if state == Some("paused") => "play",
        Stop => "stop",
        Pause => "pause",
        Next => "next",
        Previous => "previous",
        _ => return None,
    };
    let can = player["caps"].as_array()?.iter().any(|c| c == cmd);
    let id = player["id"].as_str()?.to_owned();
    can.then_some(Action::Media(cmd, id))
}
