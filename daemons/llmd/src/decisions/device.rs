//! One particular lamp or appliance. The model picks it from the devices that
//! Home Assistant has right now, so any name, nickname or translation will do.
use super::{action::Action, api::Intent, home, lighting};
use crate::hass;
use serde_json::{json, Value};

const DOMAINS: &[&str] = &[
    "light",
    "switch",
    "fan",
    "cover",
    "humidifier",
    "vacuum",
    "media_player",
    "climate",
];
/// The API takes this many choices, and no home has more.
const MOST: usize = 150;

/// What to do with one device. Without an action it is a question about it.
#[derive(Debug, PartialEq)]
pub(super) struct Order {
    pub id: String,
    pub action: Option<&'static str>,
    pub data: Value,
}

/// The values that the model has found in the request.
#[derive(Default)]
pub(super) struct Values {
    /// "off", "stop", "pause" or "dock".
    pub act: Option<String>,
    pub level: Option<u64>,
    pub step: Option<i64>,
    pub degrees: bool,
    pub color: Option<[u8; 3]>,
}

/// Everything that can be controlled. None if Home Assistant is unavailable.
pub(super) fn discover() -> Option<Vec<Value>> {
    let list = |filter: Value| home::pages(filter, home::lister(&mut hass::Home::default()));
    let lists = |domains: &[&str]| -> Option<Vec<Value>> {
        let mut rows = Vec::new();
        for domain in domains {
            rows.extend(list(json!({"domain":domain}))?.0);
        }
        Some(rows)
    };
    // hassd refuses more than eight requests at once, and we are not the only
    // one who asks.
    let (first, rest) = DOMAINS.split_at(DOMAINS.len() / 2);
    let (first, rest, here) = std::thread::scope(|scope| {
        let first = scope.spawn(|| lists(first));
        let here = scope.spawn(|| list(json!({"domain":"light","station_area":true})));
        let rest = lists(rest);
        (
            first.join().ok().flatten(),
            rest,
            here.join().ok().flatten(),
        )
    });
    let mut rows = first?;
    rows.extend(rest?);
    // An older component does not know the room of the speaker.
    let here = here.and_then(|(lights, _)| lights.first()?["area"].as_str().map(str::to_owned));
    rows.retain(|e| domain(e) != Some("media_player") || e["device_class"] == "tv");
    for row in &mut rows {
        row["here"] = json!(here.is_some() && row["area"].as_str() == here.as_deref());
    }
    (rows.len() <= MOST).then_some(rows)
}

fn domain(e: &Value) -> Option<&str> {
    Some(e["entity_id"].as_str()?.split_once('.')?.0)
}

/// Its names, its room and what it is, for the model to choose by.
pub(super) fn title(e: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in [&e["name"], &e["device"]]
        .into_iter()
        .chain(e["aliases"].as_array().into_iter().flatten())
        .chain([&e["area"], &e["device_class"]])
        .filter_map(Value::as_str)
        .map(str::trim)
        .chain(domain(e))
    {
        if !part.is_empty() && !parts.contains(&part) {
            parts.push(part);
        }
    }
    if e["here"] == true {
        parts.push("in the room of the speaker");
    }
    parts.join(", ")
}

/// None if this device cannot do that.
pub(super) fn order(intent: Intent, device: &Value, v: &Values) -> Option<Order> {
    let id = device["entity_id"].as_str()?.to_owned();
    let mut data = json!({});
    if intent == Intent::DeviceState {
        let action = None;
        return Some(Order { id, action, data });
    }
    let act = v.act.as_deref().unwrap_or("off");
    let percent = |key: &str, range: std::ops::RangeInclusive<u64>| {
        let level = v.level.filter(|n| range.contains(n) && !v.degrees)?;
        Some(json!({ key: level }))
    };
    let action = match (intent, domain(device)?, act) {
        (Intent::DeviceOn, "cover", _) => "open_cover",
        (Intent::DeviceOn, "vacuum", _) => "start",
        (Intent::DeviceOn, ..) => "turn_on",
        (Intent::DeviceOff, "cover", "off") => "close_cover",
        (Intent::DeviceOff, "cover", "stop") => "stop_cover",
        (Intent::DeviceOff, "vacuum", "off" | "stop") => "stop",
        (Intent::DeviceOff, "vacuum", "pause") => "pause",
        (Intent::DeviceOff, "vacuum", "dock") => "return_to_base",
        (Intent::DeviceOff, "cover" | "vacuum", _) => return None,
        (Intent::DeviceOff, _, "off") => "turn_off",
        (Intent::DeviceSet, "light", _) => {
            if let Some(step) = v.step {
                let lit = device["state"] == "on";
                let now = device["brightness"].as_u64().filter(|_| lit)?;
                data["brightness_pct"] = json!(lighting::stepped(now, step));
            } else if v.level.is_some() {
                data = percent("brightness_pct", 1..=100)?;
            }
            if let Some(color) = v.color {
                data["rgb_color"] = json!(color);
            }
            if data == json!({}) {
                return None;
            }
            "turn_on"
        }
        // A step or a color means nothing to the others.
        _ if v.step.is_some() || v.color.is_some() => return None,
        (Intent::DeviceSet, "climate", _) => {
            let degrees = v.level.filter(|n| v.degrees && (16..=30).contains(n))?;
            data["temperature"] = json!(degrees);
            "set_temperature"
        }
        (Intent::DeviceSet, "fan", _) => {
            data = percent("percentage", 0..=100)?;
            "set_percentage"
        }
        (Intent::DeviceSet, "cover", _) => {
            data = percent("position", 0..=100)?;
            "set_cover_position"
        }
        (Intent::DeviceSet, "humidifier", _) => {
            data = percent("humidity", 30..=70)?;
            "set_humidity"
        }
        _ => return None,
    };
    let action = Some(action);
    Some(Order { id, action, data })
}

impl Order {
    /// Looks the device up again: its state may have changed by now.
    pub fn prepare(&self) -> Option<Action> {
        let mut home = hass::Home::default();
        let page = home
            .list_with_timeout(&json!({"query":self.id}), super::DISCOVERY)
            .ok()?;
        let row = page["entities"]
            .as_array()?
            .iter()
            .find(|e| e["entity_id"] == self.id.as_str())?;
        let name = row["name"].as_str().unwrap_or("Устройство");
        if matches!(row["state"].as_str()?, "" | "unknown" | "unavailable") {
            return Some(Action::Reply(
                "device_unavailable",
                format!("Устройство «{name}» сейчас недоступно."),
            ));
        }
        let Some(action) = self.action else {
            return Some(Action::Reply("live_answer", state(name, row)?));
        };
        let light = self.id.starts_with("light.") && self.data != json!({});
        if light && !lighting::supports(row, &self.data) {
            return Some(Action::Reply(
                "unsupported_setting",
                format!("Лампа «{name}» не поддерживает такую настройку."),
            ));
        }
        let verb = match action {
            "turn_on" if self.data == json!({}) => "включить",
            "turn_off" => "выключить",
            "open_cover" => "открыть",
            "close_cover" => "закрыть",
            "stop_cover" | "stop" => "остановить",
            "start" => "запустить",
            "pause" => "приостановить",
            "return_to_base" => "вернуть на базу",
            _ => "настроить",
        };
        let args = json!({"entity_ids":[self.id],"action":action,"data":self.data});
        let done = format!("Команда {verb} «{name}» принята.");
        Some(Action::Home(home, args, done))
    }
}

fn state(name: &str, e: &Value) -> Option<String> {
    let state = match e["state"].as_str()? {
        "on" => "включено",
        "off" => "выключено",
        "open" => "открыто",
        "opening" => "открывается",
        "closed" => "закрыто",
        "closing" => "закрывается",
        "cleaning" => "убирает",
        "docked" => "на базе",
        "returning" => "возвращается на базу",
        "paused" => "на паузе",
        // The voice says it in its own words anyway.
        other => other,
    };
    let mut text = format!("«{name}» — {state}.");
    if let Some(n) = e["brightness"].as_u64().filter(|_| e["state"] == "on") {
        text.push_str(&format!(" Яркость {}%.", (n.min(255) * 100 + 127) / 255));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Intent::*;

    #[test]
    fn a_device_gets_only_what_it_can_do() {
        let device = |id: &str| json!({"entity_id":id,"state":"on","brightness":128});
        let get = |intent, id: &str, v: Values| {
            let order = order(intent, &device(id), &v)?;
            Some((order.action, order.data))
        };
        let act = |act: &str| Values {
            act: Some(act.into()),
            ..Default::default()
        };
        let level = |n| Values {
            level: Some(n),
            ..Default::default()
        };
        let some = |action, data| Some((Some(action), data));
        for (intent, id, v, wanted) in [
            (
                DeviceOn,
                "light.a",
                Values::default(),
                some("turn_on", json!({})),
            ),
            (
                DeviceOff,
                "switch.a",
                act("off"),
                some("turn_off", json!({})),
            ),
            (
                DeviceOn,
                "cover.a",
                Values::default(),
                some("open_cover", json!({})),
            ),
            (
                DeviceOff,
                "cover.a",
                act("off"),
                some("close_cover", json!({})),
            ),
            (
                DeviceOff,
                "cover.a",
                act("stop"),
                some("stop_cover", json!({})),
            ),
            (
                DeviceOff,
                "vacuum.a",
                act("pause"),
                some("pause", json!({})),
            ),
            (
                DeviceOff,
                "vacuum.a",
                act("dock"),
                some("return_to_base", json!({})),
            ),
            // "Поставь телевизор на паузу" must not turn it off.
            (DeviceOff, "media_player.a", act("pause"), None),
            (
                DeviceSet,
                "light.a",
                level(30),
                some("turn_on", json!({"brightness_pct":30})),
            ),
            (DeviceSet, "light.a", level(0), None),
            (DeviceSet, "light.a", Values::default(), None),
            (
                DeviceSet,
                "light.a",
                Values {
                    step: Some(-25),
                    color: Some([255, 0, 0]),
                    ..Default::default()
                },
                some(
                    "turn_on",
                    json!({"brightness_pct":25,"rgb_color":[255,0,0]}),
                ),
            ),
            (DeviceSet, "climate.a", level(22), None),
            (
                DeviceSet,
                "climate.a",
                Values {
                    degrees: true,
                    ..level(22)
                },
                some("set_temperature", json!({"temperature":22})),
            ),
            (
                DeviceSet,
                "fan.a",
                level(40),
                some("set_percentage", json!({"percentage":40})),
            ),
            (DeviceSet, "humidifier.a", level(80), None),
            (DeviceSet, "switch.a", level(40), None),
            (
                DeviceState,
                "light.a",
                Values::default(),
                Some((None, json!({}))),
            ),
        ] {
            assert_eq!(get(intent, id, v), wanted, "{intent:?} {id}");
        }
    }
}
