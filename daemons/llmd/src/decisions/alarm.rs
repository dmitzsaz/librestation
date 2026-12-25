//! Answers about the alarms that are set.
use super::{action::Action, forecast::Period, schedule::local};
use jiff::{civil::Time, tz::TimeZone, Timestamp};
use serde_json::Value;

pub(super) fn next(snapshot: &Value, remaining_from: Option<Timestamp>) -> Option<Action> {
    if !snapshot["ringing"].as_array()?.is_empty() {
        return None;
    }
    let Some(next) = snapshot["alarms"]
        .as_array()?
        .iter()
        .filter(|a| a["enabled"] == true && a["next_at_ms"].is_i64())
        .min_by_key(|a| a["next_at_ms"].as_i64())
    else {
        return Some(Action::Reply(
            "no_alarm",
            "Нет активных будильников.".into(),
        ));
    };
    if let Some(now) = remaining_from {
        // Absolute instants also handle overnight alarms and clock changes.
        let ms = next["next_at_ms"]
            .as_i64()?
            .checked_sub(now.as_millisecond())?;
        let seconds = u64::try_from(ms).ok()?.div_ceil(1000);
        let minutes = seconds.div_ceil(60);
        let duration = match (minutes / 60, minutes % 60) {
            _ if seconds < 60 => format!("{seconds} с"),
            (0, mins) => format!("{mins} мин"),
            (hours, 0) => format!("{hours} ч"),
            (hours, mins) => format!("{hours} ч {mins} мин"),
        };
        return Some(Action::Reply(
            "alarm_remaining",
            format!("До ближайшего будильника осталось {duration}."),
        ));
    }
    let at = local(&next["next_local"])?;
    Some(Action::Reply(
        "next_alarm",
        format!("Следующий будильник на {}.", at.strftime("%d.%m в %H:%M")),
    ))
}

// maind supplies the first actual local occurrence. A repeating alarm can
// also ring on the requested day after that first occurrence.
pub(super) fn on_day(snapshot: &Value, period: Period, zone: Option<&TimeZone>) -> Option<Action> {
    if !snapshot["ringing"].as_array()?.is_empty() {
        return None;
    }
    let today = local(&snapshot["local_now"])?.date();
    let offset = match period {
        Period::Today => 0,
        Period::Tomorrow => 1,
        Period::DayAfterTomorrow => 2,
        day => {
            let weekday = Period::WEEK.iter().position(|d| *d == day)?;
            (weekday + 7 - today.weekday().to_monday_zero_offset() as usize) % 7
        }
    };
    let date = today
        .checked_add(jiff::Span::new().days(offset as i64))
        .ok()?;
    let weekday = date.strftime("%a").to_string().to_ascii_lowercase();
    let mut rings = Vec::new();
    for alarm in snapshot["alarms"].as_array()? {
        if !alarm["enabled"].as_bool()? || alarm["next_at_ms"].is_null() {
            continue;
        }
        let next = local(&alarm["next_local"])?;
        if next.date() == date {
            rings.push(next.time());
        } else if next.date() < date && alarm["weekdays"].as_array()?.iter().any(|d| d == &weekday)
        {
            let zone = zone?;
            let first = Timestamp::from_millisecond(alarm["next_at_ms"].as_i64()?).ok()?;
            if zone.to_datetime(first) != next {
                return None;
            }
            let time = Time::strptime("%H:%M", alarm["time"].as_str()?).ok()?;
            // Use the same gap and fold policy as maind.
            let at = zone.to_datetime(zone.to_timestamp(date.to_datetime(time)).ok()?);
            if at.date() == date {
                rings.push(at.time());
            }
        }
    }
    rings.sort_unstable();
    let day = date.strftime("%d.%m");
    let reply = if rings.is_empty() {
        format!("На {day} предстоящих звонков нет.")
    } else {
        let times = rings
            .iter()
            .take(8)
            .map(|t| t.strftime("%H:%M").to_string())
            .collect::<Vec<_>>();
        let limit = if rings.len() > 8 {
            " Первые восемь"
        } else {
            ""
        };
        format!(
            "На {day} запланировано звонков — {}.{limit} {}.",
            rings.len(),
            times.join(", ")
        )
    };
    Some(Action::Reply("alarm_day", reply))
}
