//! Changes of alarms and timers, checked against a fresh list from maind.
use super::{
    action::Action,
    clock::{Change, Clock},
};
use crate::{thinker::DeviceCall, timer::Direct};
use jiff::civil::{DateTime, Time};
use serde_json::{json, Value};

/// The local date and time as maind writes it.
pub(super) fn local(s: &Value) -> Option<DateTime> {
    DateTime::strptime("%Y-%m-%d %H:%M", s.as_str()?).ok()
}

fn hm(time: Time) -> String {
    time.strftime("%H:%M").to_string()
}

fn id(value: &Value) -> Option<u64> {
    value["id"].as_u64().filter(|n| *n > 0)
}

fn reply(reason: &'static str, text: &str) -> Option<Action> {
    Some(Action::Reply(reason, text.into()))
}

fn ask(reason: &'static str, text: &str) -> Option<Action> {
    Some(Action::Ask(reason, text.into()))
}

pub(super) fn prepare(clock: &Clock, device: &DeviceCall) -> Option<Action> {
    match clock {
        Clock::Start(seconds) => Some(Action::Timer(Direct::Start(json!({"seconds":seconds})))),
        Clock::Remaining(duration) => running(*duration, device, true),
        Clock::Cancel(duration) => running(*duration, device, false),
        _ => alarm(clock, device),
    }
}

/// One of the timers, told apart by its full length if there are several.
fn running(duration: Option<u64>, device: &DeviceCall, remaining: bool) -> Option<Action> {
    let list = device("maind", "timer.list", Value::Null).ok()?;
    // It asks for silence, not for the end of another countdown.
    if !remaining && duration.is_none() && !list["ringing"].is_null() {
        return Some(Action::Timer(Direct::TimerDismiss));
    }
    let wanted = duration.map(|seconds| seconds * 1000);
    let mut matching = list["timers"]
        .as_array()?
        .iter()
        .filter(|t| wanted.is_none() || t["duration_ms"].as_u64() == wanted);
    let Some(timer) = matching.next() else {
        return reply("no_timer", "Такого запущенного таймера нет.");
    };
    if matching.next().is_some() {
        return ask("clarify_timer", "Какой именно таймер?");
    }
    if !remaining {
        return Some(Action::CancelTimer(id(timer)?));
    }
    let seconds = timer["remaining_ms"].as_u64()?.div_ceil(1000);
    let left = format!(
        "На таймере осталось {} мин {} с.",
        seconds / 60,
        seconds % 60
    );
    reply("remaining", &left)
}

fn alarm(clock: &Clock, device: &DeviceCall) -> Option<Action> {
    let list = device("maind", "alarm.list", Value::Null).ok()?;
    let alarms = list["alarms"].as_array()?;
    let at = |time: Option<Time>, enabled: Option<bool>| {
        let time = time.map(hm);
        alarms.iter().filter(move |a| {
            time.as_ref().is_none_or(|time| a["time"] == time.as_str())
                && enabled.is_none_or(|on| a["enabled"] == on)
        })
    };
    let ringing = list["ringing"].as_array()?;
    if !ringing.is_empty() {
        // "Выключи будильник" now is about the noise. The schedule stays.
        return match clock {
            Clock::Edit {
                from,
                change: Change::Enabled(false),
            } if at(*from, None).any(|a| ringing.contains(&a["id"])) => {
                Some(Action::Timer(Direct::AlarmDismiss))
            }
            _ => None,
        };
    }
    match clock {
        Clock::Repeat(time, days) => Some(Action::SetAlarm(
            json!({"time":hm(*time),"weekdays":days}),
            None,
        )),
        Clock::Set { time, date } => {
            if *date == Some("today") && *time <= local(&list["local_now"])?.time() {
                return ask(
                    "past_time",
                    "Сегодня это время уже прошло. На какой день поставить будильник?",
                );
            }
            let mut params = json!({"time":hm(*time)});
            if let Some(date) = date {
                params["date"] = json!(date);
            }
            Some(Action::SetAlarm(params, None))
        }
        Clock::Delete(time) => {
            // An alarm that has rung stays in the list, turned off.
            let any = || at(Some(*time), None);
            let mut matching: Vec<_> = at(Some(*time), Some(true)).collect();
            if matching.is_empty() {
                matching = any().collect();
            }
            let alarm = match matching[..] {
                [] => return reply("no_matching_alarm", "Нет такого будильника."),
                [alarm] => alarm,
                // The thinker sees their names and days.
                _ => return None,
            };
            id(alarm)?;
            Some(Action::DeleteAlarm(alarm.clone()))
        }
        Clock::Edit { from, change } => {
            let mut matching = at(*from, Some(*change != Change::Enabled(true)));
            let Some(alarm) = matching.next() else {
                return match change {
                    Change::Enabled(true) if at(*from, None).next().is_some() => {
                        reply("already_set", "Будильник уже включён.")
                    }
                    Change::Enabled(false) if at(*from, None).next().is_some() => {
                        reply("already_set", "Будильник уже выключен.")
                    }
                    _ => reply("no_matching_alarm", "Нет подходящего будильника."),
                };
            };
            if matching.next().is_some() {
                // The time does not tell them apart, so asking for it is no use.
                return match from {
                    None => ask("clarify_alarm", "Какой именно будильник?"),
                    Some(_) => None,
                };
            }
            let mut params = json!({"id":id(alarm)?});
            match change {
                Change::Enabled(on) => params["enabled"] = json!(on),
                Change::At(time) => {
                    // Do not silently roll a one-shot to a different day.
                    if alarm["weekdays"].as_array()?.is_empty() {
                        let day = local(&alarm["next_local"])?.date();
                        if day.to_datetime(*time) <= local(&list["local_now"])? {
                            return ask(
                                "past_time",
                                "Это время уже прошло. На какой день перенести будильник?",
                            );
                        }
                        params["date"] = json!(day.to_string());
                    }
                    params["time"] = json!(hm(*time));
                }
            }
            Some(Action::SetAlarm(params, Some(alarm.clone())))
        }
        Clock::Start(_) | Clock::Cancel(_) | Clock::Remaining(_) => None,
    }
}

/// Is the alarm still as it was when the request was understood?
fn unchanged(device: &DeviceCall, before: &Value) -> Option<bool> {
    let fresh = device("maind", "alarm.list", Value::Null).ok()?;
    Some(fresh["ringing"].as_array()?.is_empty() && fresh["alarms"].as_array()?.contains(before))
}

const CHANGED: &str = "Расписание изменилось. Повторите запрос.";

pub(super) fn delete_alarm(device: &DeviceCall, before: &Value) -> Option<String> {
    if !unchanged(device, before)? {
        return Some(CHANGED.into());
    }
    let result = device("maind", "alarm.delete", json!({"id":id(before)?})).ok()?;
    (result["deleted"] == true).then(|| "Будильник удалён.".into())
}

pub(super) fn set_alarm(
    device: &DeviceCall,
    params: Value,
    before: Option<Value>,
) -> Option<String> {
    if let Some(before) = before.as_ref() {
        if !unchanged(device, before)? {
            return Some(CHANGED.into());
        }
    }
    let result = device("maind", "alarm.set", params.clone()).ok()?;
    id(&result)?;
    if params
        .as_object()?
        .iter()
        .any(|(k, v)| k != "date" && result[k] != *v)
    {
        return None;
    }
    if params["enabled"] == false {
        return Some(format!(
            "Будильник на {} выключен.",
            result["time"].as_str()?
        ));
    }
    if result["enabled"] != true {
        return None;
    }
    let at = local(&result["next_local"])?;
    let changes = if before.is_none() {
        "поставлен"
    } else if params["enabled"] == true {
        "включён"
    } else {
        "перенесён"
    };
    let schedule = if result["weekdays"].as_array()?.is_empty() {
        ""
    } else if before.is_none() {
        " Повтор включён."
    } else {
        " Дни повтора сохранены."
    };
    Some(format!(
        "Будильник {changes}. Сработает {}.{schedule}",
        at.strftime("%d.%m в %H:%M")
    ))
}
