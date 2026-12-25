use super::*;
use lights::{resolve, Room};

const KITCHEN: Room = Room::Named(&["кухня", "kitchen"]);

fn light(id: usize, room: &str) -> Value {
    json!({"entity_id":format!("light.d{id}"),"area":room,"state":"off"})
}

fn ids(group: Result<lights::Group, lights::Unknown>) -> Vec<Value> {
    let rows = group.unwrap().rows;
    rows.into_iter()
        .map(|row| row["entity_id"].clone())
        .collect()
}

#[test]
fn a_room_is_put_together_from_all_pages() {
    let rows: Vec<_> = (0..24)
        .map(|i| {
            light(
                i,
                if i % 2 == 0 {
                    "Kitchen"
                } else {
                    "Kitchen annex"
                },
            )
        })
        .collect();
    let mut calls = 0;
    let found = ids(resolve(KITCHEN, |p| {
        calls += 1;
        let start = p["offset"].as_u64().unwrap_or(0) as usize;
        let end = (start + 10).min(rows.len());
        let next = (end < rows.len()).then_some(end);
        Some(json!({"total":rows.len(),"entities":&rows[start..end],"next_offset":next}))
    }));
    let expected: Vec<_> = (0..12).map(|i| format!("light.d{}", i * 2)).collect();
    assert_eq!(found, expected);
    assert_eq!(calls, 3);
    // The room can have another name in Home Assistant.
    let mut row = light(9, "Food");
    row["area_aliases"] = json!(["Кухня"]);
    let page = json!({"total":1,"entities":[row]});
    assert_eq!(ids(resolve(KITCHEN, |_| Some(page.clone()))), ["light.d9"]);
}

#[test]
fn a_partial_ambiguous_or_unavailable_group_is_not_used() {
    let (a, b) = (light(1, "kitchen"), light(2, "kitchen"));
    let mut broken = light(3, "kitchen");
    broken["state"] = json!("unavailable");
    let mut alias = light(4, "Bar");
    alias["area_aliases"] = json!(["Кухня"]);
    for page in [
        json!({"total":2, "entities":[a]}),
        json!({"total":2, "entities":[a],"next_offset":0}),
        json!({"total":2, "entities":[a, a]}),
        json!({"total":33, "entities":[a, b],"next_offset":2}),
        json!({"total":0, "entities":[]}),
        json!({"total":1, "entities":[broken]}),
        // Two rooms share a name.
        json!({"total":2, "entities":[a, alias]}),
    ] {
        assert!(resolve(KITCHEN, |_| Some(page.clone())).is_err(), "{page}");
    }
    // One dead bulb does not keep the others from getting dark.
    let page = json!({"total":2,"entities":[a, broken]});
    for room in [KITCHEN, Room::Everywhere] {
        assert_eq!(ids(resolve(room, |_| Some(page.clone()))), ["light.d1"]);
    }
}

#[test]
fn the_room_of_the_speaker_must_be_known_and_the_same_on_every_page() {
    fn page(id: usize, room: Value, next: Option<u64>) -> Value {
        let mut row = light(id, "Kitchen");
        row["area_id"] = room.clone();
        json!({"entities":[row],"total":2,"station_area_id":room,"next_offset":next})
    }
    let run = |last: Value| {
        resolve(Room::Here, |p| {
            assert_eq!(p["station_area"], true);
            Some(match p["offset"].is_null() {
                true => page(1, json!("k"), Some(1)),
                false => last.clone(),
            })
        })
    };
    let good = page(2, json!("k"), None);
    let group = run(good.clone()).unwrap();
    assert_eq!(group.station_area_id.as_deref(), Some("k"));
    assert_eq!(ids(Ok(group)), ["light.d1", "light.d2"]);
    assert!(run(page(2, json!("x"), None)).is_err());
    assert!(run(page(2, Value::Null, None)).is_err());
    let mut stale = good;
    stale["entities"][0]["area_id"] = json!("another");
    assert!(run(stale).is_err());
    // The room is asked for only when it is not known where the speaker is.
    let mut dead = page(1, json!("k"), None);
    dead["total"] = json!(1);
    dead["entities"][0]["state"] = json!("unavailable");
    let nowhere = json!({"entities":[],"total":0,"station_area_id":null});
    for (page, why) in [
        (dead, lights::Unknown::Lamps),
        (nowhere, lights::Unknown::Here),
    ] {
        assert_eq!(resolve(Room::Here, |_| Some(page.clone())).err(), Some(why));
    }
}

/// The whole home, as the integration tells about it.
fn inventory() -> Vec<Value> {
    let mut bedroom = light(8, "Bedroom");
    bedroom["area_id"] = json!("br");
    bedroom["supported_color_modes"] = json!(["hs", "color_temp"]);
    bedroom["state"] = json!("on");
    bedroom["brightness"] = json!(128);
    let mut broken = light(6, "Office");
    broken["state"] = json!("unavailable");
    let sensor = |id: &str, area, class, key: &str, value: f64| json!({"entity_id":id,"area":area,"device_class":class,"state":"x",key:value});
    vec![
        bedroom,
        light(3, "Kitchen"),
        light(5, "Kitchen"),
        broken,
        sensor(
            "sensor.temp",
            "Bedroom",
            "temperature",
            "measured_celsius",
            21.36,
        ),
        sensor(
            "sensor.outdoor",
            "Bedroom",
            "temperature",
            "measured_celsius",
            3.0,
        ),
        sensor(
            "sensor.other",
            "Kitchen",
            "temperature",
            "measured_celsius",
            24.0,
        ),
        // The built-in sensor yields to the one of the room.
        json!({"entity_id":"climate.room","area":"Bedroom","state":"heat",
            "measured_celsius":20.0,"measured_humidity_pct":44.0}),
    ]
}

#[test]
fn commands_reach_only_what_was_found_and_are_never_repeated() {
    // The socket directory is process-wide, so use a process of our own.
    const CHILD: &str = "LLMD_TEST_HOME_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let name =
            "decisions::tests::home::commands_reach_only_what_was_found_and_are_never_repeated";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, "1")
            .env("LS_RUN_DIR", dir.path())
            .output()
            .unwrap();
        let passed = String::from_utf8_lossy(&output.stdout).contains("1 passed");
        assert!(output.status.success() && passed, "{output:?}");
        return;
    }
    use ls_ipc::{RpcError, Server, ServerMsg};
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    static PLACED: AtomicBool = AtomicBool::new(false);
    static LOST: AtomicBool = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel();
    let server = Server::bind(ls_ipc::socket_path("hassd"), tx, |m| m).unwrap();
    let (tx, controls) = mpsc::channel();
    std::thread::spawn(move || {
        for msg in rx {
            let ServerMsg::Request { client, req } = msg else {
                continue;
            };
            let p = &req.params;
            if req.method == "hass.control" {
                tx.send(req.params).unwrap();
                let lost = LOST.load(SeqCst);
                let result = if lost {
                    Err(RpcError::refused("outcome unknown"))
                } else {
                    Ok(json!({"accepted":true}))
                };
                server.reply(client, req.id, result);
                continue;
            }
            assert_eq!(req.method, "hass.list");
            let here = p["station_area"] == true;
            let placed = PLACED.load(SeqCst);
            let mut rows = inventory();
            rows.retain(|row| {
                let id = row["entity_id"].as_str().unwrap();
                p["query"].as_str().is_none_or(|query| query == id)
                    && p["domain"]
                        .as_str()
                        .is_none_or(|d| id.split('.').next() == Some(d))
                    && (!here || placed && row["area_id"] == "br")
            });
            let area = (here && placed).then_some("br");
            let page = json!({"total":rows.len(),"entities":rows,"station_area_id":area});
            server.reply(client, req.id, Ok(page));
        }
    });
    let (tx, stopped) = mpsc::channel();
    let device: DeviceCall = Arc::new(move |_, method, p| {
        Ok(match method {
            // The conversation has paused the music.
            "media.status" => json!({"active":"p","players":[
                {"id":"p","state":"paused","paused_by_focus":true}]}),
            "ambient.set" => json!({"on":false,"output":"device"}),
            "media.command" => {
                tx.send(p).unwrap();
                Value::Null
            }
            _ => panic!("unexpected {method}"),
        })
    });
    let here = || Target::Lights(Room::Here);
    let unplaced = prepare(here(), LightsOn, &device).unwrap();
    assert_eq!(unplaced.outcome(), "clarify_room");
    let question = unplaced.execute(&device).unwrap();
    assert_eq!(question, "В какой комнате включить свет?");
    PLACED.store(true, SeqCst);

    let set = |room, data| Target::Lighting(lighting::Setting::Room(room, data));
    let order = |id: &str, action, data| {
        let id = id.to_owned();
        Target::Device(Some(device::Order { id, action, data }))
    };
    let blue = json!({"brightness_pct":35,"rgb_color":[0,0,255]});
    for (target, intent, sent) in [
        (
            here(),
            LightsOff,
            json!({"action":"turn_off","entity_ids":["light.d8"],"station_area_id":"br"}),
        ),
        (
            Target::Lights(KITCHEN),
            LightsOn,
            json!({"action":"turn_on","entity_ids":["light.d3","light.d5"]}),
        ),
        (
            set(Room::Here, blue.clone()),
            AdjustLights,
            json!({"action":"turn_on","entity_ids":["light.d8"],"station_area_id":"br","data":blue}),
        ),
        // Half of the full brightness, and a quarter more.
        (
            set(Room::Here, json!({"brightness_step":25})),
            AdjustLights,
            json!({"action":"turn_on","entity_ids":["light.d8"],"data":{"brightness_pct":75}}),
        ),
        (
            order("light.d3", Some("turn_on"), json!({})),
            DeviceOn,
            json!({"action":"turn_on","entity_ids":["light.d3"],"data":{}}),
        ),
    ] {
        let action = prepare(target, intent, &device).unwrap();
        assert!(controls.try_recv().is_err());
        assert!(action.execute(&device).unwrap().contains("принята"));
        assert_eq!(controls.try_iter().collect::<Vec<_>>(), [sent]);
    }
    for (target, intent, reason) in [
        (
            set(KITCHEN, json!({"rgb_color":[255,0,0]})),
            AdjustLights,
            "unsupported_setting",
        ),
        (
            set(KITCHEN, json!({"brightness_step":25})),
            AdjustLights,
            "no_lit_lamps",
        ),
        (
            order("light.d3", Some("turn_on"), json!({"brightness_pct":30})),
            DeviceSet,
            "unsupported_setting",
        ),
        (
            order("light.d6", Some("turn_on"), json!({})),
            DeviceOn,
            "device_unavailable",
        ),
        (
            order("light.d3", None, json!({})),
            DeviceState,
            "live_answer",
        ),
    ] {
        assert_eq!(prepare(target, intent, &device).unwrap().outcome(), reason);
    }

    // The whole home gets dark and quiet.
    let all = prepare(Target::Plain, AllOff, &device).unwrap();
    all.execute(&device).unwrap();
    let sent = controls.try_recv().unwrap();
    assert_eq!(
        sent["entity_ids"],
        json!(["light.d8", "light.d3", "light.d5"])
    );
    assert_eq!(stopped.try_recv().unwrap()["cmd"], "stop");

    let bedroom = Room::Named(&["спальня", "bedroom"]);
    let air = prepare(Target::Answer(bedroom, None), Indoor, &device);
    let Some(Action::Readings(text, readings)) = air else {
        panic!("no readings")
    };
    assert_eq!(
        (readings.temperatures, readings.humidity),
        (vec![214], vec![44])
    );
    assert!(text.contains("21,4") && text.contains("44%"), "{text}");
    let lit = prepare(Target::Answer(bedroom, None), LightState, &device);
    let lit = lit.unwrap().execute(&device).unwrap();
    assert_eq!(lit, "Спальня — горит 1 из 1.");

    // It may have worked, so do not try again.
    LOST.store(true, SeqCst);
    let action = prepare(here(), LightsOff, &device).unwrap();
    assert!(action.execute(&device).is_none());
    assert_eq!(controls.try_iter().count(), 1);
}
