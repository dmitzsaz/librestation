//! The lamps of the requested room.
use super::{action::Action, home};
use crate::hass;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Room {
    /// Where the speaker is.
    Here,
    Everywhere,
    /// The names of one room in Home Assistant.
    Named(&'static [&'static str]),
}

pub(super) struct Group {
    pub rows: Vec<Value>,
    pub station_area_id: Option<String>,
}

impl Group {
    pub fn command(&self, action: &str) -> Value {
        let ids: Vec<_> = self.rows.iter().map(|e| &e["entity_id"]).collect();
        let mut args = json!({"entity_ids":ids,"action":action});
        if let Some(id) = &self.station_area_id {
            args["station_area_id"] = json!(id);
        }
        args
    }
}

pub(super) fn prepare(room: Room, on: bool) -> Option<Action> {
    let mut home = hass::Home::default();
    let (action, verb) = if on {
        ("turn_on", "включить")
    } else {
        ("turn_off", "выключить")
    };
    let group = match resolve(room, home::lister(&mut home)) {
        Ok(group) => group,
        Err(why) => return why.ask(verb),
    };
    let done = format!("Команда {verb} свет принята.");
    Some(Action::Home(home, group.command(action), done))
}

#[derive(Debug, PartialEq)]
pub(super) enum Unknown {
    /// The speaker is not assigned to any room.
    Here,
    /// The lamps of the room are not known for certain.
    Lamps,
}

impl Unknown {
    /// Only where the speaker is can be missing without the user knowing it.
    pub fn ask(self, verb: &str) -> Option<Action> {
        (self == Self::Here)
            .then(|| Action::Ask("clarify_room", format!("В какой комнате {verb} свет?")))
    }
}

pub(super) fn resolve(
    room: Room,
    call: impl FnMut(&Value) -> Option<Value>,
) -> Result<Group, Unknown> {
    let mut filter = json!({"domain":"light"});
    if room == Room::Here {
        filter["station_area"] = json!(true);
    }
    let (mut rows, area) = home::pages(filter, call).ok_or(Unknown::Lamps)?;
    let mut station_area_id = None;
    match room {
        // The lamps of another room must never pass for those of this one.
        Room::Here => {
            let area = area.filter(|id| !id.trim().is_empty());
            let area = area.ok_or(Unknown::Here)?;
            if rows.iter().any(|e| e["area_id"] != *area) {
                return Err(Unknown::Lamps);
            }
            station_area_id = Some(area);
        }
        Room::Everywhere => {}
        Room::Named(names) => {
            rows.retain(|e| home::inside(e, names));
            // Two rooms can share an alias.
            if rows.windows(2).any(|w| w[0]["area"] != w[1]["area"]) {
                return Err(Unknown::Lamps);
            }
        }
    }
    // One unreachable bulb must not keep the others from responding.
    let all = rows.len();
    rows.retain(available);
    if rows.len() != all {
        // With a room Home Assistant wants all of its lamps.
        station_area_id = None;
    }
    match rows.len() {
        1..=32 => Ok(Group {
            rows,
            station_area_id,
        }),
        _ => Err(Unknown::Lamps),
    }
}

fn available(e: &Value) -> bool {
    matches!(e["state"].as_str(), Some("on" | "off"))
}
