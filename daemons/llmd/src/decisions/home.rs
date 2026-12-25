//! What Home Assistant knows about the rooms, read for this request only.
use super::{action::Action, lights::Room, open};
use crate::hass;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

/// Temperature and humidity of something other than the air of a room.
const NOT_AIR: &[&str] = &[
    "outdoor",
    "outside",
    "soil",
    "cpu",
    "processor",
    "water",
    "battery",
    "device_temperature",
    "улиц",
    "наруж",
    "балкон",
    "почв",
    "воды",
    "процессор",
    "корпус",
    "батаре",
    "холодил",
    "boiler",
    "fridge",
    "freezer",
    "balcony",
    "garden",
    "radiator",
    "oven",
    "chip",
    "engine",
    "аккумулятор",
];

/// All pages of a list, and the room of the speaker if the filter asks for it.
/// None if the list is too long or has changed half way.
pub(super) fn pages(
    mut filter: Value,
    mut call: impl FnMut(&Value) -> Option<Value>,
) -> Option<(Vec<Value>, Option<String>)> {
    let mut rows: Vec<Value> = Vec::new();
    let mut ids = HashSet::new();
    let mut first: Option<(Value, Value)> = None;
    loop {
        let page = call(&filter)?;
        let same = (page["total"].clone(), page["station_area_id"].clone());
        if first.get_or_insert_with(|| same.clone()) != &same {
            return None;
        }
        let total = page["total"].as_u64().filter(|n| *n <= 320)?;
        let entities = page["entities"].as_array()?;
        for e in entities {
            if !ids.insert(e["entity_id"].as_str()?.to_owned()) {
                return None;
            }
            rows.push(e.clone());
        }
        let offset = rows.len() as u64;
        if page["next_offset"].is_null() {
            let area = page["station_area_id"].as_str().map(str::to_owned);
            return (offset == total).then_some((rows, area));
        }
        if entities.is_empty() || page["next_offset"] != offset {
            return None;
        }
        filter["offset"] = json!(offset);
    }
}

/// Is it in the room with one of these names?
pub(super) fn inside(e: &Value, names: &[&str]) -> bool {
    std::iter::once(&e["area"])
        .chain(e["area_aliases"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .any(|name| names.contains(&name.to_lowercase().as_str()))
}

/// A client for the lists of one request, all within the same time limit.
pub(super) fn lister(home: &mut hass::Home) -> impl FnMut(&Value) -> Option<Value> + '_ {
    let start = Instant::now();
    move |args| {
        let left = super::DISCOVERY.checked_sub(start.elapsed())?;
        home.list_with_timeout(args, left).ok()
    }
}

/// The name of the room, for speech.
fn label(e: &Value) -> Option<String> {
    let name = e["area"].as_str()?;
    let Some(russian) = open::room_name(&name.to_lowercase()) else {
        return Some(name.to_owned());
    };
    let mut letters = russian.chars();
    let first = letters.next()?.to_uppercase();
    Some(first.chain(letters).collect())
}

/// How many lamps are on, room by room.
pub(super) fn lights(room: Room) -> Option<Action> {
    let mut home = hass::Home::default();
    let mut filter = json!({"domain":"light"});
    if room == Room::Here {
        filter["station_area"] = json!(true);
    }
    let (rows, area) = pages(filter, lister(&mut home))?;
    if room == Room::Here && area.is_none() {
        let text = "Про свет в какой комнате сказать?".into();
        return Some(Action::Ask("clarify_room", text));
    }
    lit(&only(rows, room)?)
}

/// The rows of a named room. None if there are none: the home may use another
/// name for it, so it is not known that the room has nothing.
fn only(mut rows: Vec<Value>, room: Room) -> Option<Vec<Value>> {
    if let Room::Named(names) = room {
        rows.retain(|e| inside(e, names));
        if rows.is_empty() {
            return None;
        }
    }
    Some(rows)
}

fn lit(rows: &[Value]) -> Option<Action> {
    if rows.is_empty() {
        return Some(Action::Reply("no_device", "Ламп не нашлось.".into()));
    }
    let mut rooms = BTreeMap::new();
    for e in rows {
        let (on, total) = rooms.entry(label(e)?).or_insert((0, 0));
        *total += 1;
        match e["state"].as_str()? {
            "on" => *on += 1,
            "off" => {}
            _ => {
                return Some(Action::Reply(
                    "incomplete",
                    "Не все устройства доступны для проверки.".into(),
                ))
            }
        }
    }
    if rooms.len() > 10 {
        return None;
    }
    let text = rooms
        .into_iter()
        .map(|(name, (on, total))| format!("{name} — горит {on} из {total}."))
        .collect::<Vec<_>>()
        .join(" ");
    Some(Action::Reply("live_answer", text))
}

/// The temperature and humidity of the air. Without a room, of all of them.
pub(super) fn air(room: Room) -> Option<Action> {
    let mut home = hass::Home::default();
    let mut list = lister(&mut home);
    let mut rows = Vec::new();
    for domain in ["sensor", "climate", "humidifier"] {
        rows.extend(pages(json!({"domain":domain}), &mut list)?.0);
    }
    measured(&only(rows, room)?, room)
}

fn measured(rows: &[Value], asked: Room) -> Option<Action> {
    let mut readings = hass::Readings::default();
    let mut lines = Vec::new();
    // A sensor of the room is better than the one built into an appliance.
    let mut known: HashMap<(String, &str), &str> = HashMap::new();
    for e in rows {
        let Some(room) = label(e) else { continue };
        let domain = e["entity_id"].as_str()?.split_once('.')?.0;
        let name = format!("{} {} {} {room}", e["entity_id"], e["name"], e["device"]);
        let name = name.to_lowercase();
        // The balcony is outdoors, unless the user asks about the balcony.
        let meant = |word: &str| matches!(asked, Room::Named(names) if names.iter().any(|n| n.contains(word)));
        if NOT_AIR.iter().any(|w| name.contains(w) && !meant(w))
            || domain == "sensor"
                && !matches!(e["device_class"].as_str(), Some("temperature" | "humidity"))
        {
            continue;
        }
        let mut parts = Vec::new();
        for (what, value) in [
            ("temperature", e["measured_celsius"].as_f64()),
            ("humidity", e["measured_humidity_pct"].as_f64()),
        ] {
            let Some(n) = value else { continue };
            match known.insert((room.clone(), what), domain) {
                None => {}
                // The thinker sees the names of the sensors.
                Some(before) if before == domain => return None,
                Some(before) => {
                    known.insert((room.clone(), what), before);
                    continue;
                }
            }
            if what == "temperature" {
                readings.temperatures.push((10.0 * n).round() as i16);
                parts.push(format!("{n:.1} °C").replace('.', ","));
            } else {
                readings.humidity.push(n as u8);
                parts.push(format!("влажность {n}%"));
            }
        }
        if !parts.is_empty() {
            lines.push(format!("{room} — {}.", parts.join(", ")));
        }
    }
    if lines.len() > 8 {
        return None;
    }
    if readings.temperatures.is_empty() {
        lines.push("Нет доступных показаний температуры воздуха.".into());
    }
    if readings.humidity.is_empty() {
        lines.push("Нет доступных показаний влажности воздуха.".into());
    }
    let text = lines.join(" ");
    if readings.temperatures.is_empty() && readings.humidity.is_empty() {
        return Some(Action::Reply("no_measurement", text));
    }
    Some(Action::Readings(text, readings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_air_that_was_asked_about_is_told() {
        let sensor = |id: &str, area: &str| json!({"entity_id":id,"area":area,"device_class":"temperature","measured_celsius":21.0});
        let balcony = [sensor("sensor.a", "Balcony")];
        let outcome = |rows: &[Value], room| measured(rows, room).map(|a| a.outcome());
        let named = Room::Named(&["балкон", "balcony"]);
        assert_eq!(outcome(&balcony, named), Some("live_measurement"));
        assert_eq!(outcome(&balcony, Room::Everywhere), Some("no_measurement"));
        // Which of the two is meant?
        let two = [sensor("sensor.a", "Bedroom"), sensor("sensor.b", "Bedroom")];
        assert_eq!(outcome(&two, Room::Everywhere), None);
    }
}
