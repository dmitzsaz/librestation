//! Shared slots for room lights and the two independent speaker outputs.
use super::{
    action::Action,
    home,
    lights::{self, Room},
};
use crate::{
    hass,
    thinker::{station_tool, DeviceCall},
};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Setting {
    Room(Room, Value),
    Strip(Value),
    Cycle,
    Ring(&'static str),
}

/// The new level in percent. `now` is 0 to 255, as Home Assistant has it.
/// Dimming never turns a lamp off.
pub(super) fn stepped(now: u64, step: i64) -> i64 {
    ((now * 100 / 255) as i64 + step).clamp(5, 100)
}

pub(super) fn supports(e: &Value, data: &Value) -> bool {
    let Some(modes) = e["supported_color_modes"].as_array() else {
        return false;
    };
    let has = |names: &[&str]| {
        modes
            .iter()
            .any(|m| m.as_str().is_some_and(|s| names.contains(&s)))
    };
    has(&["rgb", "rgbw", "rgbww", "hs", "xy"])
        || (data["rgb_color"].is_null() && has(&["brightness", "color_temp", "white"]))
}

impl Setting {
    pub fn prepare(&self) -> Option<Action> {
        let Self::Room(room, data) = self else {
            return Some(Action::Lighting(self.clone()));
        };
        let mut home = hass::Home::default();
        let mut group = match lights::resolve(*room, home::lister(&mut home)) {
            Ok(group) => group,
            Err(why) => return why.ask("изменить"),
        };
        let mut data = data.clone();
        if let Some(step) = data["brightness_step"].as_i64() {
            let level = |e: &Value| e["brightness"].as_u64().filter(|_| e["state"] == "on");
            // Lamps that are off stay off.
            group.rows.retain(|e| level(e).is_some());
            let lit: Vec<_> = group.rows.iter().filter_map(level).collect();
            if lit.is_empty() {
                return Some(Action::Reply(
                    "no_lit_lamps",
                    "Свет сейчас выключен.".into(),
                ));
            }
            data =
                json!({"brightness_pct":stepped(lit.iter().sum::<u64>() / lit.len() as u64, step)});
            // With a room Home Assistant wants all of its lamps.
            group.station_area_id = None;
        }
        if !group.rows.iter().all(|e| supports(e, &data)) {
            return Some(Action::Reply(
                "unsupported_setting",
                "Не все эти лампы поддерживают такую настройку.".into(),
            ));
        }
        let mut args = group.command("turn_on");
        args["data"] = data;
        Some(Action::Home(
            home,
            args,
            "Команда изменить свет принята.".into(),
        ))
    }
    pub fn execute(self, device: &DeviceCall) -> Option<String> {
        let (tool, args) = match self {
            Self::Ring(style) => {
                let v = station_tool(device, "ring_music_set", &json!({"style":style}))?.ok()?;
                return (v["style"] == style)
                    .then(|| format!("Светомузыка на кольце — {}.", ring_name(style)));
            }
            Self::Cycle => ("ambient_next_effect", Value::Null),
            Self::Strip(data) => ("ambient_set", data),
            Self::Room(..) => return None,
        };
        describe(&station_tool(device, tool, &args)?.ok()?)
    }
}

pub(super) fn ring_name(style: &str) -> &'static str {
    match style {
        "auto" => "автоматическая смена",
        "ball" => "шарик",
        "blink" => "мигание",
        "disco" => "диско",
        "polar" => "полярное сияние",
        "off" => "выключена",
        _ => "неизвестный режим",
    }
}
pub(super) fn describe(v: &Value) -> Option<String> {
    if v["output"] != "device" {
        return None;
    }
    if !v["on"].as_bool()? {
        return Some("Подсветка выключена.".into());
    }
    let effect = match v["effect"].as_str()? {
        "static" => "постоянный свет",
        "rainbow" => "радуга",
        "breathe" => "дыхание",
        "candle" => "свеча",
        _ => return None,
    };
    let muted = if v["dnd"] == true {
        " Сейчас её гасит режим «Не беспокоить»."
    } else {
        ""
    };
    Some(format!(
        "Подсветка — {effect}, яркость {:.0}%.{muted}",
        v["brightness"].as_f64()? * 100.0
    ))
}
