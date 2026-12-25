//! Answers to questions about the station and the home.
use super::{
    action::Action,
    alarm,
    api::Intent::{self, *},
    forecast::Period,
    home, lighting,
    lights::Room,
    music,
};
use crate::thinker::DeviceCall;
use serde_json::Value;

/// None if there is no reliable answer.
pub(super) fn answer(
    intent: Intent,
    room: Room,
    day: Option<Period>,
    device: &DeviceCall,
) -> Option<Action> {
    let read = |service, method| device(service, method, Value::Null).ok();
    let text = match intent {
        LightState => return home::lights(room),
        LitRooms => return home::lights(Room::Everywhere),
        Indoor => return home::air(room),
        Now | Queue | Services => return music::inspect(intent, device),
        AlarmNext | AlarmRemaining if day.is_none() => {
            let now = (intent == AlarmRemaining).then(jiff::Timestamp::now);
            return alarm::next(&read("maind", "alarm.list")?, now);
        }
        Alarms | AlarmNext => {
            let list = read("maind", "alarm.list")?;
            if let Some(day) = day {
                let zone = crate::tools::clock::home_zone();
                let zone = zone.and_then(|z| jiff::tz::TimeZone::get(&z).ok());
                return alarm::on_day(&list, day, zone.as_ref());
            }
            clock(intent, &list)?
        }
        LocalTime | Date => clock(intent, &read("maind", "alarm.list")?)?,
        Timers => timer_list(&read("maind", "timer.list")?)?,
        DndState => match read("maind", "dnd.get")?["on"].as_bool()? {
            true => "Режим «Не беспокоить» включён.".into(),
            false => "Режим «Не беспокоить» выключен.".into(),
        },
        RingState => format!(
            "Светомузыка на кольце — {}.",
            lighting::ring_name(read("maind", "ring.music.get")?["style"].as_str()?)
        ),
        StripState => lighting::describe(&read("ambilightd", "ambient.get")?)?,
        Volume => {
            let v = read("maind", "volume.get")?;
            let level = v["level"].as_u64()?;
            let sound = if v["muted"].as_bool()? {
                "отключён"
            } else {
                "включён"
            };
            format!("Громкость {level}%. Звук {sound}.")
        }
        _ => return None,
    };
    Some(Action::Reply("live_answer", text))
}

fn timer_list(s: &Value) -> Option<String> {
    let timers = s["timers"].as_array()?;
    if timers.is_empty() {
        return Some("Запущенных таймеров нет.".into());
    }
    let mut remaining = timers
        .iter()
        .map(|t| t["remaining_ms"].as_u64().map(|ms| ms.div_ceil(1000)))
        .collect::<Option<Vec<_>>>()?;
    remaining.sort_unstable();
    let times = remaining
        .iter()
        .take(6)
        .map(|s| format!("{} мин {} с", s / 60, s % 60))
        .collect::<Vec<_>>();
    Some(format!(
        "Запущено таймеров — {}. До ближайших осталось {}.",
        timers.len(),
        times.join(", ")
    ))
}

fn clock(i: Intent, s: &Value) -> Option<String> {
    if i == Alarms {
        let alarms = s["alarms"].as_array()?;
        if alarms.is_empty() {
            return Some("Будильников нет.".into());
        }
        let mut times = vec![];
        for a in alarms.iter().take(8) {
            let t = jiff::civil::Time::strptime("%H:%M", a["time"].as_str()?).ok()?;
            times.push(format!(
                "{}{}",
                t.strftime("%H:%M"),
                if a["enabled"].as_bool()? {
                    ""
                } else {
                    " выключен"
                }
            ));
        }
        let limit = if alarms.len() > 8 {
            " Первые восемь"
        } else {
            ""
        };
        return Some(format!(
            "Всего будильников — {}.{limit} {}.",
            alarms.len(),
            times.join(", ")
        ));
    }
    let at = super::schedule::local(&s["local_now"])?;
    if i == LocalTime {
        return Some(format!("Сейчас {}.", at.strftime("%H:%M")));
    }
    let day = [
        "понедельник",
        "вторник",
        "среда",
        "четверг",
        "пятница",
        "суббота",
        "воскресенье",
    ][at.weekday().to_monday_zero_offset() as usize];
    let month = [
        "января",
        "февраля",
        "марта",
        "апреля",
        "мая",
        "июня",
        "июля",
        "августа",
        "сентября",
        "октября",
        "ноября",
        "декабря",
    ][at.month() as usize - 1];
    Some(format!(
        "Сегодня {day}, {} {month} {} года.",
        at.day(),
        at.year()
    ))
}
