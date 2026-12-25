//! What the user wants, in any wording. The model selects up to two operations
//! and then their values from closed lists. Targets are built here and pass
//! the same discovery and checks whatever the words were.
use super::{
    api::{Answer, Intent::*, Selection},
    clock::{Change, Clock},
    device,
    forecast::Period,
    lighting::Setting,
    lights::Room,
    music,
    natural::{self, Earlier},
    Intent, Target, UNCLEAR_MUSIC,
};
use serde_json::{json, Value};
use std::collections::HashMap;

/// What happened before. These are hints, never a new request.
#[derive(Debug, PartialEq, Default)]
pub(super) struct Open {
    pub period: Option<Period>,
    /// The previous exchange. The request may answer or correct it.
    pub earlier: Option<Earlier>,
    /// "alarm clock" or "timer", if it is ringing now.
    pub ringing: Option<&'static str>,
}

/// A bare "хватит" is about what makes the noise.
pub(super) fn ringing(what: &str) -> String {
    format!("The {what} of the speaker is ringing right now. A request to stop, be quiet or turn it off that names nothing else is about the {what}: turn it off.\n")
}

#[derive(Debug, PartialEq)]
pub(super) struct Pick {
    pub intent: Intent,
    pub room: Room,
    /// Music known by its name alone.
    pub titled: bool,
    /// The day a question about the alarms is about.
    pub day: Option<Period>,
}

pub(super) const TOPICS: &[(&str, &str)] = &[
    ("weather", "Outdoor weather or forecast. Includes what to expect outside at a place and time, even without the word weather"),
    ("rain_protection", "Risk of getting wet outdoors, need for an umbrella or raincoat"),
    ("home", "Switch, adjust or check lights and devices: свет, освещение, лампа, шторы, пылесос, розетка, подсветка колонки, светомузыка. Also a wish for the room to be dark or bright, and turning off everything at once: выключи всё"),
    ("sound", "Music and loudness on the smart speaker: start, stop, pause, the next or the previous track (дальше, следующий, предыдущую), artists, tracks, playlists, favorites (избранное), likes, queue, rewinding (мотни, перекрути), repeat (по кругу), which song is playing, louder, quieter, volume level"),
    ("schedule", "Alarm clocks and countdown timers: будильник, разбудить, таймер, засечь время"),
    ("dnd", "The do not disturb mode of the speaker"),
    ("local_time", "Current local time"),
    ("date", "Calendar date or day of the week"),
    ("indoor", "Indoor temperature or humidity"),
    ("other", "Reminders about something, sending anything to a person or a messenger, whatever it is about, conversation, facts, calculations, or anything else"),
];

struct Family {
    topic: &'static str,
    with: &'static str,
    operations: &'static [(Intent, &'static str)],
}

/// The operation is chosen within its topic. A flat list of everything splits
/// the confidence between neighbours and loses plain commands.
const FAMILIES: &[Family] = &[
    Family {
        topic: "home",
        with: "with the lights or devices",
        operations: &[
            (LightsOn, "Room lights (свет, освещение): turn on"),
            (LightsOff, "Room lights (свет, освещение): turn off, or make it dark: сделай темно"),
            (AdjustLights, "Room lights: set a brightness or a color, make them brighter or dimmer. Also a complaint that it is too bright or too dim"),
            (DeviceOn, "One particular lamp (лампа, люстра, торшер, ночник), curtains, vacuum or appliance: turn on, open, start"),
            (DeviceOff, "One particular lamp, curtains, vacuum or appliance: turn off, close, stop"),
            (DeviceSet, "One particular lamp or appliance: set a brightness, color, percentage or temperature"),
            (StripOn, "Speaker backlight (подсветка, амбилайт): turn on"),
            (StripOff, "Speaker backlight (подсветка, амбилайт): turn off"),
            (AdjustStrip, "Speaker backlight (подсветка, амбилайт): set a color, brightness or named effect"),
            (CycleStrip, "Speaker backlight: next effect"),
            (RingOn, "Light show (светомузыка): turn on"),
            (RingOff, "Light show (светомузыка): turn off"),
            (LightState, "Question about the room lights: are they on, which ones are on (какой свет включён, что горит)?"),
            (DeviceState, "Question: is one particular lamp or device on?"),
            (AllOff, "Everything in the whole home at once, with no room named: выключи всё, всё выруби"),
            (LitRooms, "Question: in which rooms are the lights on?"),
            (StripState, "Question about the speaker backlight"),
            (RingState, "Question about the light show"),
        ],
    },
    Family {
        topic: "sound",
        with: "with music or volume",
        operations: &[
            (Play, "Play or bring back music without naming any and without a genre, mood, purpose or how new it is"),
            (NamedPlay, "Play a named track, artist, album, playlist, the user's favorites or the last release of an artist, who may be known from the earlier exchange"),
            (Resume, "Continue after a pause"),
            (Pause, "Pause: поставь на паузу"),
            (Stop, "Stop or turn off music, enough music"),
            (Next, "Next track, skip: дальше, следующий, пропусти"),
            (Previous, "Previous track: предыдущую, верни прошлую"),
            (Restart, "Current track from the beginning"),
            (Forward, "Fast-forward by a duration, not to a stated position"),
            (Back, "Rewind by a duration, not to a stated position"),
            (Like, "Like the current track"),
            (Unlike, "Remove the like"),
            (ShuffleOn, "Shuffle on"),
            (ShuffleOff, "Shuffle off"),
            (Repeat, "Repeat, play in a loop: по кругу"),
            (RepeatOff, "Stop repeating"),
            (Enqueue, "Add named music to the queue or play it next"),
            (Search, "Only find named music"),
            (Now, "Question: what is playing, what is this song? Only its name, not its story, facts or meaning"),
            (Queue, "Question: what is in the queue?"),
            (Services, "Question: which music services?"),
            (VolumeSet, "Volume: with any number, an exact level or by how much louder or quieter, half, maximum"),
            (Louder, "Volume: louder, without a number"),
            (Quieter, "Volume: quieter, without a number"),
            (Volume, "Question: what is the volume level?"),
        ],
    },
    Family {
        topic: "schedule",
        with: "with an alarm or a timer",
        operations: &[
            (TimerStart, "Timer: start for a duration, засечь"),
            (TimerCancel, "Timer: cancel, stop, remove one, not all of them"),
            (TimerRemaining, "Question: how much time is left on the timer?"),
            (Timers, "Question: which timers are running?"),
            (AlarmSet, "Alarm: set a new one, wake up or get up at a time"),
            (AlarmMove, "Alarm: move an existing one to another time"),
            (AlarmEnable, "Alarm: turn an existing one on"),
            (AlarmDisable, "Alarm: turn an existing one off, it is not needed. Not all of them"),
            (AlarmDelete, "Alarm: delete one from the list"),
            (AlarmNext, "Question: when will the alarm ring?"),
            (AlarmRemaining, "Question: how long until the alarm?"),
            (Alarms, "Question: which alarms are set?"),
        ],
    },
    Family {
        topic: "dnd",
        with: "with the do not disturb mode",
        operations: &[
            (DndOn, "Turn on"),
            (DndOff, "Turn off"),
            (DndState, "Question: is it on?"),
        ],
    },
];
/// What looks like an operation and is left to the thinker.
const UNSUPPORTED: &[(&str, &str)] = &[
    ("sound", "Music by genre, mood or purpose (спокойную, для сна), other music than what is playing without naming any, a complaint about the music that was chosen, a dislike, moving to a stated minute of the track"),
    ("schedule", "All timers or all alarms at once, or one that has a name or gets a name: what it is for"),
];

/// Questions. They change nothing.
const READS: &[Intent] = &[
    DeviceState,
    LightState,
    LitRooms,
    StripState,
    RingState,
    Now,
    Queue,
    Services,
    Volume,
    Timers,
    AlarmNext,
    AlarmRemaining,
    Alarms,
    DndState,
    LocalTime,
    Date,
    Indoor,
];

pub(super) fn read(intent: Intent) -> bool {
    READS.contains(&intent)
}

fn describe(intent: Intent) -> Option<&'static str> {
    FAMILIES
        .iter()
        .flat_map(|f| f.operations)
        .find(|(i, _)| *i == intent)
        .map(|(_, text)| *text)
}

const HERE: &str = "here";
const ROOMS: &[(&str, Room)] = &[
    (HERE, Room::Here),
    ("everywhere", Room::Everywhere),
    ("kitchen", Room::Named(&["кухня", "kitchen"])),
    ("bedroom", Room::Named(&["спальня", "bedroom"])),
    (
        "living_room",
        Room::Named(&["гостиная", "зал", "living room"]),
    ),
    ("bathroom", Room::Named(&["ванная", "bathroom"])),
    ("nursery", Room::Named(&["детская", "nursery"])),
    ("hallway", Room::Named(&["коридор", "hallway"])),
    ("office", Room::Named(&["кабинет", "office"])),
    ("entryway", Room::Named(&["прихожая", "entryway"])),
    ("dining_room", Room::Named(&["столовая", "dining room"])),
    ("garage", Room::Named(&["гараж", "garage"])),
    ("balcony", Room::Named(&["балкон", "balcony"])),
];
const COLORS: &[(&str, [u8; 3])] = &[
    ("red", [255, 0, 0]),
    ("green", [0, 255, 0]),
    ("blue", [0, 0, 255]),
    ("light_blue", [0, 180, 255]),
    ("yellow", [255, 255, 0]),
    ("orange", [255, 100, 0]),
    ("pink", [255, 32, 120]),
    ("violet", [107, 15, 255]),
    ("white", [255, 255, 255]),
    ("turquoise", [0, 255, 200]),
    ("magenta", [255, 0, 255]),
    ("lime", [140, 255, 0]),
];
const NONE: &str = "none";
const OTHER: &str = "other";
const OTHER_ROOM: &str = "another";
const KEEP: &str = "keep";
/// The questions about a time, for `Values::time`.
const TIME: [&str; 2] = ["hour", "minute"];
/// No such word was said.
pub(super) const ABSENT: &str = "_none";

fn room(label: &str) -> Result<Room, &'static str> {
    ROOMS
        .iter()
        .find(|(l, _)| *l == label)
        .map(|(_, room)| *room)
        .ok_or("unsupported_room")
}

/// What to call the room with this name in Home Assistant.
pub(super) fn room_name(name: &str) -> Option<&'static str> {
    ROOMS.iter().find_map(|(_, room)| match room {
        Room::Named(names) if names.contains(&name) => Some(names[0]),
        _ => None,
    })
}

fn question(
    name: String,
    text: &str,
    choices: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Value {
    let choices: Vec<_> = choices
        .into_iter()
        .map(|(value, about)| match about {
            "" => json!({"value":value}),
            _ => json!({"value":value,"description":about}),
        })
        .collect();
    json!({"name":name,"type":"choice","instructions":text,"choices":choices})
}

fn label(intent: Intent) -> Value {
    serde_json::to_value(intent).unwrap()
}

fn operations(family: &Family, name: String, text: &str, none: &str) -> Value {
    let mut choices: Vec<_> = family
        .operations
        .iter()
        .map(|(i, about)| json!({"value":label(*i),"description":about}))
        .collect();
    if let Some((_, about)) = UNSUPPORTED.iter().find(|(t, _)| *t == family.topic) {
        choices.push(json!({"value":"unsupported","description":about}));
    }
    choices.push(json!({"value":KEEP,"description":"NOT to do it, leave it as it is: не включай, не выключай, не надо, не трогай, оставь"}));
    choices.push(json!({"value":NONE,"description":none}));
    json!({"name":name,"type":"choice","instructions":text,"choices":choices})
}

fn rooms() -> impl Iterator<Item = (&'static str, &'static str)> {
    ROOMS
        .iter()
        .map(|(l, _)| {
            (
                *l,
                match *l {
                    HERE => "No room is named, or this room (в комнате, здесь, тут)",
                    "everywhere" => "Explicitly the whole home or all rooms: весь дом, везде, во всех комнатах, весь свет",
                    _ => "",
                },
            )
        })
        .chain([(OTHER_ROOM, "Another named room")])
}

/// A bare title says nothing about its topic: "включи sicko mode" looks like a
/// mode of the speaker. So ask what is named as well.
pub(super) const NAMED: &str = "named";

/// Whether the speaker has asked for a title and this is it. A title alone can
/// look like a command: "Burn This Shit Down" stopped the music.
const TITLE: &str = "title_answer";

pub(super) fn title_question() -> Value {
    question(TITLE.into(), "Did the speaker ask what a song or an album is called, and is the new request the answer?", [
        ("yes", "Yes, the new request is a title or a name, with or without words such as она называется"),
        ("no", "No, it is a different command or question, a refusal, or the speaker asked about something else"),
    ])
}

/// Asked together with the topic, so a plain command takes one round trip.
pub(super) fn questions() -> Vec<Value> {
    let second = [(NONE, "At most one room is named")]
        .into_iter()
        .chain(ROOMS[2..].iter().map(|(l, _)| (*l, "")))
        .chain([(OTHER_ROOM, "Another named room, or more than two rooms")]);
    let mut out = vec![
        question("count".into(), "How many different operations or questions are in the request? Several details of one forecast are one. The same operation in two rooms is one. Turning everything off is one.", [
            ("one", "One operation or question. A title and its artist are one. A request to be quiet or to hurry, politeness and insults do not add to it: останови музыку и замолчи"),
            ("two", "Two operations: включи музыку и погромче, выключи одно и включи другое. Or two questions: сколько времени и какой день"),
            ("more", "Three or more operations, or everything except something: выключи всё, кроме одного"),
        ]),
        question("when".into(), "When should the operation with a device or music be done? A question is always now.", [
            ("now", "Right away, or no time is mentioned"),
            ("later", "After a delay, at a stated time, or on a condition: через час, когда, если, потом"),
        ]),
        question("polarity".into(), "Does the user want the operation done, or forbid it?", [
            ("do", "Wants it done: включи, выключи, погаси, потуши, убери, хватит, останови"),
            ("forbid", "Forbids it with a negated verb: не включай, не выключай, не гаси, не надо, не трогай, оставь"),
        ]),
        question("room".into(), "Which room does the user name for the lights or the sensor? If there are two, the first one.", rooms()),
        question("second_room".into(), "Which second room does the user name for the same operation?", second),
        question(NAMED.into(), "Could the request be asking to play a song, an album or an artist by name?", [
            ("yes", "It says включи, поставь or play with a title or a name that is not a household object. Foreign titles can be written in Russian letters"),
            ("no", "It names a light, a lamp, an appliance or режим, or only музыка, a genre or a mood, or it asks for something else"),
        ]),
    ];
    for f in FAMILIES {
        out.push(operations(
            f,
            format!("{}_op", f.topic),
            &format!(
                "Which operation {} is requested? If there are two operations, the first one.",
                f.with
            ),
            "Something else",
        ));
    }
    out
}

/// Checked answers of one request, by question name.
#[derive(Default)]
pub(super) struct Answers(HashMap<String, String>);

impl Answers {
    pub fn read(asked: &[Value], answers: Vec<Answer>) -> Result<Self, &'static str> {
        if asked.len() != answers.len() {
            return Err("invalid_answer");
        }
        let mut map = HashMap::new();
        for (question, answer) in asked.iter().zip(answers) {
            // The model can refuse one question. That must not void the others.
            if question["name"] == answer.name && answer.kind == "refusal" {
                continue;
            }
            let mut offered = question["choices"].as_array().into_iter().flatten();
            let choice = answer.choice.unwrap_or_default();
            if answer.kind != "choice"
                || question["name"] != answer.name
                || !offered.any(|c| c["value"] == choice)
            {
                log::warn!("decisions: invalid answer to {}", question["name"]);
                return Err("invalid_answer");
            }
            map.insert(answer.name, choice);
        }
        Ok(Self(map))
    }

    /// Empty if the model has refused to answer.
    pub fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }

    /// The operation of a topic. Some topics are a single question each.
    pub fn operation(&self, topic: &str, suffix: &str) -> Result<Intent, &'static str> {
        let choice = match topic {
            "local_time" | "date" | "indoor" => topic,
            _ => self.get(&format!("{topic}_op{suffix}")),
        };
        if matches!(choice, "" | KEEP | NONE | "unsupported") {
            return Err("other");
        }
        serde_json::from_value(json!(choice)).map_err(|_| "invalid_answer")
    }

    /// A room matters to lights and sensors only.
    pub fn place(&self, intent: Intent, name: &str) -> Result<Room, &'static str> {
        let label = self.get(name);
        match intent {
            LightsOn | LightsOff | AdjustLights | LightState | Indoor => room(label),
            // "Выключи всё на кухне" is not the whole home.
            AllOff if !matches!(label, HERE | "everywhere") => Err("unsupported_room"),
            _ => Ok(Room::Here),
        }
    }

    /// How many operations, unless there are too many to handle.
    pub fn two(&self) -> Result<bool, &'static str> {
        match self.get("count") {
            "one" => Ok(false),
            "two" => Ok(true),
            _ => Err("other"),
        }
    }

    pub fn delayed(&self, intent: Intent, suffix: &str) -> bool {
        // These carry their own time.
        !matches!(
            intent,
            TimerStart
                | TimerCancel
                | AlarmSet
                | AlarmMove
                | AlarmEnable
                | AlarmDisable
                | AlarmDelete
                | Forward
                | Back
        ) && self.get(&format!("when{suffix}")) != "now"
    }

    /// Music asked for by its name alone, whatever the topic seemed to be.
    pub fn title(&self, topic: &str) -> bool {
        self.get(TITLE) == "yes"
            || self.get(NAMED) == "yes"
                && match topic {
                    "other" | "dnd" => true,
                    // "Спокойной ночи" is a song and no operation at all.
                    "sound" => matches!(self.get("sound_op"), "" | NONE | "play" | "unsupported"),
                    _ => false,
                }
    }

    pub fn wanted(&self) -> bool {
        self.get("polarity") == "do"
    }

    pub fn second_room(&self) -> Result<Option<Room>, &'static str> {
        match self.get("second_room") {
            "" | NONE => Ok(None),
            label => room(label).map(Some),
        }
    }
}

/// The latest line, cut before the word that begins the second request.
fn halves(text: &str, seam: &str) -> Option<(String, String)> {
    let words = lines(text).into_iter().next()?;
    // The same verb can begin both: "выключи свет, выключи музыку".
    let mut found = (1..words.len()).filter(|at| words[*at] == seam);
    // Said twice, it does not tell where the second request begins.
    let (Some(at), None) = (found.next(), found.next()) else {
        return None;
    };
    Some((words[..at].join(" "), words[at..].join(" ")))
}

/// Two different operations are told apart by a request of their own.
pub(super) fn split(
    text: &str,
    seam: Option<&str>,
    send: impl FnOnce(&Value) -> Result<natural::Decision, &'static str>,
) -> Result<Vec<Pick>, &'static str> {
    let two = match seam.and_then(|w| halves(text, w)) {
        Some((a, b)) => format!(
            "The request consists of two operations or questions. The first one is \"{a}\". The second one is \"{b}\"."
        ),
        None => "The request consists of two operations or questions. The second one usually comes after и, а, потом or a comma.".into(),
    };
    let mut asked = Vec::new();
    for (i, which) in [(1, "first"), (2, "second")] {
        asked.push(question(
            format!("topic_{i}"),
            &format!("{two} What is the {which} one about?"),
            TOPICS
                .iter()
                .copied()
                .filter(|(t, _)| !matches!(*t, "weather" | "rain_protection" | OTHER))
                .chain([
                    (
                        OTHER,
                        "Weather, facts, messages, reminders or anything else",
                    ),
                    (NONE, "Unrelated or misheard words that request nothing"),
                ]),
        ));
        for f in FAMILIES {
            asked.push(operations(
                f,
                format!("{}_op_{i}", f.topic),
                &format!(
                    "{two} If the {which} one is {}, what should be done?",
                    f.with
                ),
                &format!("The {which} operation is not {}", f.with),
            ));
        }
        asked.push(question(
            format!("polarity_{i}"),
            &format!("{two} Should the {which} one be done, or is it something to leave alone?"),
            [
                ("do", "Do it or answer it: выключи, останови, убавь, скажи, сколько"),
                (KEEP, "Leave it as it is: оставь, не трогай, не выключай, кроме, пусть играет, пусть горит"),
            ],
        ));
        asked.push(question(
            format!("when_{i}"),
            &format!("{two} When should the {which} one be done?"),
            [
                ("now", "Right away, or simply after the other one: потом, затем"),
                ("later", "After a stated delay, at a stated time, or on a condition: через час, в семь, когда, если"),
            ],
        ));
        asked.push(question(
            format!("room_{i}"),
            &format!("{two} Which room is named for the {which} one?"),
            rooms().chain([("several", "Two or more rooms are named for it")]),
        ));
    }
    let body = json!({"input":natural::input(text),"questions":asked});
    let answers = Answers::read(&asked, send(&body)?.answers)?;
    let picks: Vec<_> = ["_1", "_2"]
        .into_iter()
        // Noise, or something to leave alone, is not a command.
        .filter(|n| answers.get(&format!("topic{n}")) != NONE)
        .filter(|n| answers.get(&format!("polarity{n}")) != KEEP)
        .map(|n| {
            if answers.get(&format!("polarity{n}")) != "do" {
                return Err("invalid_answer");
            }
            let intent = answers.operation(answers.get(&format!("topic{n}")), n)?;
            if answers.delayed(intent, n) {
                return Err("other");
            }
            Ok(Pick {
                intent,
                room: answers.place(intent, &format!("room{n}"))?,
                titled: false,
                day: None,
            })
        })
        .collect::<Result<_, _>>()?;
    if picks.is_empty() {
        return Err("other");
    }
    Ok(picks)
}

#[derive(Clone, Copy, PartialEq)]
enum Detail {
    Level,
    Step,
    Unit,
    Color,
    Effect,
    Ring,
    Device,
    Act,
    Name,
    Kind,
    Newest,
    Clues,
    From,
    Of,
    Position,
    Loop,
    Length,
    Time,
    OldTime,
    Day,
}
use Detail::*;

fn details(intent: Intent) -> &'static [Detail] {
    match intent {
        VolumeSet => &[Level, Step],
        AdjustLights => &[Level, Step, Color],
        AdjustStrip => &[Level, Step, Color, Effect],
        RingOn => &[Ring],
        DeviceOn | DeviceState => &[Device],
        DeviceOff => &[Device, Act],
        DeviceSet => &[Device, Level, Step, Unit, Color],
        NamedPlay => &[Kind, Newest, Clues, Name, From, Of],
        Enqueue => &[Kind, Newest, Clues, Name, From, Of, Position],
        Search => &[Kind, Name],
        Repeat => &[Loop],
        TimerStart | Forward | Back => &[Length],
        AlarmSet | AlarmEnable | AlarmDisable | AlarmDelete => &[Time, Day],
        AlarmMove => &[Time, OldTime, Day],
        _ => &[],
    }
}

fn numbers(range: std::ops::RangeInclusive<u32>, extra: &[&str]) -> Vec<Value> {
    extra
        .iter()
        .map(|s| json!({"value":s}))
        .chain(range.map(|n| json!({"value":n.to_string()})))
        .collect()
}

fn labels(values: &[&str]) -> Vec<Value> {
    values.iter().map(|s| json!({"value":s})).collect()
}

/// The words of this turn, latest line first. Names are copied from here.
fn lines(text: &str) -> Vec<Vec<&str>> {
    text.lines()
        .rev()
        .map(|line| {
            natural::unlabelled(line)
                .split_whitespace()
                .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
                .filter(|w| !w.is_empty() && w.chars().count() <= 64)
                .collect()
        })
        .collect()
}

fn ask(
    index: usize,
    pick: &Pick,
    part: Option<&str>,
    words: &[&str],
    devices: &[Value],
    length: bool,
) -> Vec<Value> {
    let about = describe(pick.intent).unwrap_or_default();
    let scope = match part {
        Some(part) => format!("Only for the part \"{part}\" ({about})."),
        None => format!("Only for operation {} ({about}).", index + 1),
    };
    let mut out = Vec::new();
    let mut add = |name: &str, text: &str, choices: Vec<Value>| {
        out.push(json!({"name":format!("{name}_{index}"),"type":"choice",
            "instructions":format!("{scope} {text}"),"choices":choices}));
    };
    let mut said = labels(words);
    said.push(json!({"value":ABSENT}));
    for detail in details(pick.intent) {
        match detail {
            Level => add("level", "The exact requested number: percent, volume level or degrees. Half is 50, maximum or full is 100. none if no number is given or the change is relative.", numbers(0..=100, &[NONE])),
            Step => {
                add("change", "Is it a change from the current level? up: louder, brighter, погромче, поярче, too dim, too quiet. down: quieter, dimmer, потише, потемнее, too bright, too loud. exact: a level is given to set. none: no level is mentioned.", labels(&["up", "down", "exact", NONE]));
                add("by", "By how many percent to change it. none if no number is given or the number is the level itself.", numbers(1..=100, &[NONE]));
            }
            Unit => add("unit", "The unit of that number.", labels(&["percent", "degrees", NONE])),
            Color => {
                let mut colors: Vec<_> = COLORS.iter().map(|(c, _)| *c).collect();
                colors.extend([OTHER, NONE]);
                add("color", "The requested color. other for one that is not listed, and for a warm or a cold white.", labels(&colors));
            }
            Effect => add("effect", "The requested light effect. other if it is not listed.", labels(&["rainbow", "breathe", "candle", "static", OTHER, NONE])),
            Ring => add("ring", "Which light show? ball: шарик. blink: мигание. disco: диско. polar: полярное сияние. auto if none is named. other if it is not listed.", labels(&["auto", "ball", "blink", "disco", "polar", OTHER])),
            Device => {
                let mut choices: Vec<_> = devices
                    .iter()
                    .enumerate()
                    .map(|(i, e)| json!({"value":i.to_string(),"description":device::title(e)}))
                    .collect();
                choices.push(json!({"value":"unclear","description":"Several devices fit equally well"}));
                choices.push(json!({"value":NONE,"description":"No such device in this list"}));
                add("device", "Which device does the user mean? Names can be translated, misheard or replaced by a description of the place: настольная is Table, у кровати is Bed. A bare word such as лампа is the device with that very name, if there is one. Prefer the room of the speaker unless another one is named. A pronoun is the device from the earlier exchange.", choices);
            }
            Act => add("act", "What exactly? off: turn it off or close it. stop: halt it half way. pause: pause it. dock: send a vacuum to its base.", labels(&["off", "stop", "pause", "dock"])),
            Kind => add("kind", "What is the named music? favorites means the user's own liked songs, without any name. any if a name is given but it can be a song, an album or an artist. A song from an album is a track: in \"X с альбома Y\" the word album is about Y, not about X. unknown if there is no name: a genre, a mood or a description.", labels(&["track", "album", "artist", "playlist", "favorites", "any", "unknown"])),
            Newest => add("newest", "Does the user want whatever an artist has released last, without giving its title? yes: последний трек X, новый альбом X, свежее от X, his latest song. no: a title is given, even if it has such a word in it, or nothing is said about how new the music is.", labels(&["no", "yes"])),
            Clues => add("clues", "Is the user trying to recall a certain song, so that somebody has to find out which one it is? talk: they want to be told about music, an album or an artist, its story, facts or meaning, rather than to hear it: расскажи про альбом, который играет. yes: they want to hear it and they tell what it is about, words from it, what happens in its video, when it came out or who sings with whom, even if a title or an artist is named as well, because then that name may be wrong. Also yes if the earlier exchange is such a search and the new request adds or corrects a clue, or only names the artist. no: a plain title, album or artist, the missing artist or album of a title that was asked for without such clues, or they agree to the song that the speaker suggested.", labels(&["yes", "no", "talk"])),
            Of => {
                for (name, end) in [("only_first", "first"), ("only_last", "last")] {
                    add(name, &format!("Select the {end} word of the title of the wanted song or album alone, without its artist, verbs, prepositions or words such as song or group. Copy the exact word. _none if there is no title."), said.clone());
                }
                for (name, end) in [("of_first", "first"), ("of_last", "last")] {
                    add(name, &format!("If a song is wanted, select the {end} word of the name of the album it is from, or of its artist if no album is named: от X, у X, с X, с альбома X, с X альбома, группы X, or just X after the title. Only the name itself, without prepositions or words such as album or group. Copy the exact word. _none if neither is named."), said.clone());
                }
            }
            From => add("from", "Must the music come from what is playing right now? album: a song of the album that is playing: из этого альбома, с того же альбома. artist: by the artist who is playing: этого исполнителя, его песню. none if the user names the album or the artist, or does not refer to the current music.", labels(&["album", "artist", NONE])),
            Name => {
                for end in ["first", "last"] {
                    add(end, &format!("Select the {end} word of the title and artist, without words such as track, album or group. Copy the exact word. A single word is both the first and the last. Prefer the user's own words."), said.clone());
                }
            }
            Position => add("position", "Where in the queue? next: right after the current song. end: just added to the queue.", labels(&["next", "end"])),
            Loop => add("loop", "What should repeat? one: the current song. all: the album, the playlist, the queue or all the music.", labels(&["one", "all"])),
            Length if length => {}
            Length => {
                add("hours", "Hours of the requested duration, 0 if none.", numbers(0..=24, &[]));
                add("minutes", "Minutes of the requested duration, 0 if none. Half an hour is 30.", numbers(0..=59, &[]));
                add("seconds", "Seconds of the requested duration, 0 if none.", numbers(0..=59, &[]));
            }
            Time => {
                add("hour", "Hour of the alarm on a 24-hour clock. For a new time use the new one. ambiguous if it could be morning or evening. none if no time is given. relative for a shift such as ten minutes later.", numbers(0..=23, &[NONE, "ambiguous", "relative"]));
                add("minute", "Minute of that time, 0 if not stated.", numbers(0..=59, &[]));
            }
            OldTime => {
                add("old_hour", "Hour that the alarm is set to now, before the change, on a 24-hour clock. ambiguous if it could be morning or evening. none if only the new time is given.", numbers(0..=23, &[NONE, "ambiguous"]));
                add("old_minute", "Minute of that old time, 0 if not stated.", numbers(0..=59, &[]));
            }
            Day => add("day", "Which day is named for the alarm? unspecified if none is.", labels(&["unspecified", "today", "tomorrow", "every_day", "workdays", "weekend", OTHER])),
        }
    }
    out
}

/// The index of the answers about the earlier words.
const WAS: usize = 9;

fn references(user: &[Vec<&str>], reply: &[Vec<&str>]) -> Vec<Value> {
    let ask = |name: &str, text: &str, choices| json!({"name":format!("{name}_{WAS}"),"type":"choice","instructions":text,"choices":choices});
    let mut out = vec![ask(
        "reference",
        "How does the new request relate to the earlier exchange?",
        vec![
            json!({"value":"mentioned","description":"It names no music itself, but points at music from the earlier exchange or agrees to it: включи его, поставь этот альбом, давай её, включи, да, ага"}),
            json!({"value":"title","description":"The wrong song was played or found, or the speaker asked for the title, and it says the right title: нет, она называется X; нет, X; X"}),
            json!({"value":"artist","description":"The wrong song was played or found, and it says whose song or which album was meant, without a title: нужен был X; нет, у X"}),
            json!({"value":"no","description":"It names different music, or gives both the title and the artist"}),
        ],
    )];
    for (prefix, said, lines) in [
        ("", "what the user said earlier", user),
        ("reply_", "the speaker's reply", reply),
    ] {
        let mut choices: Vec<Value> = Vec::new();
        for word in lines.iter().flatten().take(80) {
            if !choices.iter().any(|c| c["value"] == *word) {
                choices.push(json!({"value":word}));
            }
        }
        // A reply can be a lone ".", and the API rejects a single choice.
        if choices.is_empty() {
            continue;
        }
        choices.push(json!({"value":ABSENT}));
        for (name, what) in [
            ("title", "title of the song or the album"),
            ("of", "name of the artist"),
        ] {
            for end in ["first", "last"] {
                out.push(ask(
                    &format!("{prefix}{name}_{end}"),
                    &format!("In {said}, select the {end} word of the {what}. Only the name itself. Copy the exact word. _none if it was not said."),
                    choices.clone(),
                ));
            }
        }
    }
    out
}

/// The quoted words that begin with this one.
fn quoted(text: &str, first: &str) -> Option<String> {
    text.split('«').skip(1).find_map(|rest| {
        let inside = rest.split_once('»')?.0.trim();
        let word = inside.split_whitespace().next()?;
        (word.trim_matches(|c: char| !c.is_alphanumeric()) == first).then(|| inside.to_owned())
    })
}

/// The answers about the values, and what is taken from the words themselves.
struct Values<'a> {
    answers: Answers,
    lines: Vec<Vec<&'a str>>,
    /// Read from the words. Better at numbers than the model.
    length: Option<u64>,
}

impl Values<'_> {
    fn get(&self, name: &str, i: usize) -> Option<&str> {
        let choice = self.answers.get(&format!("{name}_{i}"));
        (!matches!(choice, "" | NONE | ABSENT)).then_some(choice)
    }

    fn number(&self, name: &str, i: usize) -> Option<u64> {
        self.get(name, i)?.parse().ok()
    }

    /// A change from the current level, with the usual size if none is given.
    fn step(&self, i: usize, usual: i64) -> Option<i64> {
        let by = self.number("by", i).map_or(usual, |n| n as i64);
        match self.get("change", i)? {
            "up" => Some(by),
            "down" => Some(-by),
            _ => None,
        }
    }

    fn color(&self, i: usize) -> Option<[u8; 3]> {
        let label = self.get("color", i)?;
        COLORS
            .iter()
            .find(|(c, _)| *c == label)
            .map(|(_, rgb)| *rgb)
    }

    fn length(&self, i: usize) -> Option<u64> {
        if self.length.is_some() {
            return self.length;
        }
        let total = self.number("hours", i)? * 3600
            + self.number("minutes", i)? * 60
            + self.number("seconds", i)?;
        (1..=86400).contains(&total).then_some(total)
    }

    fn time(
        &self,
        i: usize,
        [hour, minute]: [&str; 2],
    ) -> Result<Option<jiff::civil::Time>, &'static str> {
        if self.get(hour, i).is_none() {
            return Ok(None);
        }
        let part = |name| self.number(name, i).and_then(|n| i8::try_from(n).ok());
        part(hour)
            .zip(part(minute))
            .and_then(|(h, m)| jiff::civil::Time::new(h, m, 0, 0).ok())
            .map(Some)
            .ok_or("unclear_time")
    }

    /// The words from the first to the last one, as recognized. Both must
    /// belong to one phrase that was actually said.
    fn name(&self, name: &str, i: usize, lines: &[Vec<&str>]) -> Option<String> {
        let first = self.get(&format!("{name}first"), i)?;
        let last = self.get(&format!("{name}last"), i)?;
        lines.iter().find_map(|words| {
            words.iter().enumerate().find_map(|(at, w)| {
                let near = words[at..].iter().take(10);
                let mut end =
                    at + (*w == first).then(|| near.clone().position(|w| *w == last))??;
                // The choices are unique, but a name can repeat its last word: "Duran Duran".
                while words.get(end + 1) == Some(&last) {
                    end += 1;
                }
                Some(words[at..=end].join(" "))
            })
        })
    }

    /// The title without the artist, and whose it is.
    fn title(&self, i: usize) -> Option<String> {
        self.name("only_", i, &self.lines)
    }

    fn of(&self, i: usize) -> Option<String> {
        self.name("of_", i, &self.lines)
    }
}

fn build(
    pick: &Pick,
    i: usize,
    v: &Values,
    devices: &[Value],
) -> Result<(Target, Intent), &'static str> {
    // Never do just the part that is understood.
    if ["color", "effect", "ring"]
        .iter()
        .any(|name| v.get(name, i) == Some(OTHER))
    {
        return Err("unsupported_setting");
    }
    let intent = pick.intent;
    let level = v.number("level", i);
    let transport = |cmd, args| Target::Playback(music::Request::Transport(cmd, args));
    let target = match intent {
        LightsOn | LightsOff => Target::Lights(pick.room),
        AdjustLights => {
            let mut data = json!({});
            let color = v.color(i);
            match v.step(i, 25) {
                // The lamps are set either by a step or to a color.
                Some(_) if color.is_some() => return Err("unsupported_setting"),
                Some(step) => data["brightness_step"] = json!(step),
                None if level == Some(0) => return Err("unsupported_setting"),
                None => {
                    if let Some(n) = level {
                        data["brightness_pct"] = json!(n);
                    }
                    if let Some(c) = color {
                        data["rgb_color"] = json!(c);
                    }
                }
            }
            if data == json!({}) {
                return Err("unsupported_setting");
            }
            Target::Lighting(Setting::Room(pick.room, data))
        }
        // The strip knows no steps.
        AdjustStrip if v.step(i, 25).is_some() => return Err("unsupported_setting"),
        AdjustStrip => {
            let mut data = json!({});
            if let Some([r, g, b]) = v.color(i) {
                data["color"] = json!([r, g, b, 0]);
                data["effect"] = json!("static");
            }
            if let Some(e) = v.get("effect", i) {
                data["effect"] = json!(e);
            }
            if let Some(n) = level {
                data["brightness"] = json!(n as f64 / 100.0);
            }
            if data == json!({}) {
                return Err("unsupported_setting");
            }
            Target::Lighting(Setting::Strip(data))
        }
        CycleStrip => Target::Lighting(Setting::Cycle),
        RingOff => Target::Lighting(Setting::Ring("off")),
        RingOn => {
            let styles = ["auto", "ball", "blink", "disco", "polar"];
            let style = styles.into_iter().find(|s| v.get("ring", i) == Some(s));
            Target::Lighting(Setting::Ring(style.ok_or("invalid_answer")?))
        }
        DeviceOn | DeviceOff | DeviceSet | DeviceState => {
            let values = device::Values {
                act: v.get("act", i).map(str::to_owned),
                level,
                step: v.step(i, 25),
                degrees: v.get("unit", i) == Some("degrees"),
                color: v.color(i),
            };
            Target::Device(match v.get("device", i) {
                Some("unclear") => None,
                Some(n) => {
                    let device = n.parse().ok().and_then(|n: usize| devices.get(n));
                    let order = device::order(intent, device.ok_or("invalid_answer")?, &values);
                    Some(order.ok_or("unsupported_setting")?)
                }
                None => return Err("unknown_device"),
            })
        }
        VolumeSet => match v.step(i, 10) {
            Some(step) => Target::LevelBy(step as i8),
            None => Target::Level(level.ok_or("missing_level")? as u8),
        },
        _ if read(intent) => Target::Answer(pick.room, pick.day),
        TimerStart => Target::Clock(Clock::Start(v.length(i).ok_or("missing_time")?)),
        // "Убери таймер на пять минут" is about that one.
        TimerCancel => Target::Clock(Clock::Cancel(v.length)),
        TimerRemaining => Target::Clock(Clock::Remaining(v.length)),
        Forward | Back => {
            let ms = v.length(i).ok_or("missing_time")? as i64 * 1000;
            let ms = if intent == Forward { ms } else { -ms };
            transport("seek", json!({"delta_ms":ms}))
        }
        Restart => transport("restart", json!({})),
        ShuffleOn | ShuffleOff => transport("shuffle", json!({"on":intent == ShuffleOn})),
        RepeatOff => transport("repeat", json!({"mode":"off"})),
        Repeat => transport(
            "repeat",
            json!({"mode":v.get("loop", i).ok_or("invalid_answer")?}),
        ),
        Like | Unlike => Target::Playback(music::Request::Favorite(intent == Like)),
        AlarmSet => {
            const WEEK: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
            let time = v.time(i, TIME)?.ok_or("missing_time")?;
            let date = match v.get("day", i) {
                Some("unspecified") => None,
                Some("today") => Some("today"),
                Some("tomorrow") => Some("tomorrow"),
                Some("every_day") => return Ok((Target::Clock(Clock::Repeat(time, WEEK)), intent)),
                Some("workdays") => {
                    return Ok((Target::Clock(Clock::Repeat(time, &WEEK[..5])), intent))
                }
                Some("weekend") => {
                    return Ok((Target::Clock(Clock::Repeat(time, &WEEK[5..])), intent))
                }
                _ => return Err("unsupported_period"),
            };
            Target::Clock(Clock::Set { time, date })
        }
        // One day of a repeating alarm is not the whole alarm.
        AlarmMove | AlarmEnable | AlarmDisable | AlarmDelete
            if v.get("day", i) != Some("unspecified") =>
        {
            return Err("unsupported_period")
        }
        AlarmMove => Target::Clock(Clock::Edit {
            from: v.time(i, ["old_hour", "old_minute"])?,
            change: Change::At(v.time(i, TIME)?.ok_or("missing_time")?),
        }),
        AlarmEnable | AlarmDisable => Target::Clock(Clock::Edit {
            from: v.time(i, TIME)?,
            change: Change::Enabled(intent == AlarmEnable),
        }),
        AlarmDelete => Target::Clock(Clock::Delete(v.time(i, TIME)?.ok_or("missing_time")?)),
        NamedPlay | Enqueue | Search => Target::Playback(named(pick, i, v)?),
        _ => Target::Plain,
    };
    Ok((target, intent))
}

/// Music that the request names itself.
fn named(pick: &Pick, i: usize, v: &Values) -> Result<music::Request, &'static str> {
    if let Some(music) = newest(pick, i, v, || None) {
        return music;
    }
    let kind = match v.get("kind", i) {
        Some("favorites") if pick.intent == NamedPlay => return Ok(music::Request::Library),
        Some("track") => "track",
        Some("album") => "album",
        Some("artist") => "artist",
        Some("playlist") => "playlist",
        // A list of everything with this name helps nobody.
        Some("any") if pick.intent != Search => "any",
        Some("unknown") if pick.titled => "any",
        // The thinker must not start what was only to be found.
        _ if pick.intent == Search => return Err("other"),
        _ => return Err(UNCLEAR_MUSIC),
    };
    let from = match v.get("from", i) {
        Some("album") if kind != "album" => Some("album"),
        Some("artist") if kind != "artist" => Some("artist"),
        _ => None,
    };
    // The whole answer to "Как она называется?" is the title.
    let whole = || {
        let words = v.lines.first().filter(|w| pick.titled && w.len() <= 10)?;
        Some(words.join(" "))
    };
    let (of, title) = (v.of(i), v.title(i));
    let query = match (&of, &title) {
        // The words between the two would only confuse the catalog.
        (Some(_), Some(title)) => title.clone(),
        _ => v
            .name("", i, &v.lines)
            .or(title)
            .or_else(whole)
            .ok_or(UNCLEAR_MUSIC)?,
    };
    let title = music::Title::new(pick.intent, kind, query, from, of);
    Ok(music::Request::Title(title))
}

/// The last release of an artist, who may have been named only `before`.
fn newest(
    pick: &Pick,
    i: usize,
    v: &Values,
    before: impl FnOnce() -> Option<String>,
) -> Option<Result<music::Request, &'static str>> {
    let asked = v.get("newest", i) == Some("yes") && pick.intent != Search;
    let kind = match v.get("kind", i) {
        _ if !asked => return None,
        Some("playlist" | "favorites") => return None,
        Some("album") => "album",
        _ => "track",
    };
    let named = v.of(i).or_else(|| v.name("", i, &v.lines));
    let playing = named.is_none() && v.get("from", i) == Some("artist");
    let (from, query) = match named {
        _ if playing => (Some("artist"), String::new()),
        name => match name.or_else(before) {
            Some(artist) => (None, artist),
            None => return Some(Err(UNCLEAR_MUSIC)),
        },
    };
    let mut title = music::Title::new(pick.intent, kind, query, from, None);
    title.newest = true;
    Some(Ok(music::Request::Title(title)))
}

/// Music for which the earlier exchange has a part of the name.
fn referred(
    pick: &Pick,
    i: usize,
    v: &Values,
    earlier: &Earlier,
) -> Result<music::Request, &'static str> {
    let (user, reply) = (lines(&earlier.user), lines(&earlier.reply));
    let title = || v.name("title_", WAS, &user);
    let kind = v.get("kind", i);
    // "Это старый трек, мне нужен последний": the artist is the same.
    let artist = || {
        let of = v.name("reply_of_", WAS, &reply);
        of.or_else(|| v.name("of_", WAS, &user))
    };
    if let Some(music) = newest(pick, i, v, artist) {
        return music;
    }
    match v.get("reference", WAS) {
        // "Включи его": only the last reply has the name.
        Some("mentioned") => {
            // A title in quotes ends where they do.
            let title = v
                .get("reply_title_first", WAS)
                .and_then(|first| quoted(&earlier.reply, first))
                .or_else(|| v.name("reply_title_", WAS, &reply))
                .or_else(title);
            let of = v.name("reply_of_", WAS, &reply);
            let of = of.or_else(|| v.name("of_", WAS, &user));
            let kind = match kind {
                Some("album") if title.is_none() => return Err(UNCLEAR_MUSIC),
                // "Найди его песни" is a list, not a name.
                Some("track" | "any") | None
                    if pick.intent == Search && (title.is_none() || kind != Some("track")) =>
                {
                    return Err("other")
                }
                // Only the name of the artist is left.
                _ if title.is_none() => "artist",
                Some("track") => "track",
                Some("album") => "album",
                _ => "any",
            };
            let query = title.or_else(|| of.clone()).ok_or(UNCLEAR_MUSIC)?;
            let title = music::Title::new(pick.intent, kind, query, None, of);
            Ok(music::Request::Title(title))
        }
        // "Нужен был альбом X": the title has not changed.
        Some("artist") => match (title(), v.of(i).or_else(|| v.name("", i, &v.lines))) {
            (Some(title), Some(of)) => {
                let title = music::Title::new(pick.intent, "track", title, None, Some(of));
                Ok(music::Request::Title(title))
            }
            _ => named(pick, i, v),
        },
        Some("title") => {
            let mut music = named(pick, i, v)?;
            // "Не удалось найти такую песню у Travis Scott" has the name as the catalog spells it.
            let of = v.name("reply_of_", WAS, &reply);
            let of = of.filter(|_| earlier.question());
            if let music::Request::Title(title) = &mut music {
                title.renamed(of.or_else(|| v.name("of_", WAS, &user)));
            }
            Ok(music)
        }
        _ => named(pick, i, v),
    }
}

/// From the request to complete commands or a forecast, in one to three calls.
pub(super) fn choose(
    plan: &natural::Plan,
    text: &str,
    open: &Open,
    send: impl Fn(&Value) -> Result<natural::Decision, &'static str>,
    discover: impl FnOnce() -> Option<Vec<Value>>,
) -> Result<Selection, &'static str> {
    use natural::Choice;
    let answers = plan.read(send(&plan.body)?)?;
    let (picks, seam) = match plan.select(&answers, false)? {
        Choice::Forecast(selection) => return Ok(selection),
        Choice::One(picks) => (picks, None),
        Choice::Two(seam) => {
            // "Король и Шут", "Janice STFU": one name, and one request by
            // the count, though it can be cut at a word.
            let one = answers.two() == Ok(false);
            let titled = answers.title(answers.get("source"));
            let named = |picks: &[Pick]| {
                let music = |p: &Pick| matches!(p.intent, NamedPlay | Enqueue);
                picks.iter().all(music)
            };
            let whole = |picks: &[Pick]| one && (named(picks) || titled && picks.len() == 1);
            match split(text, seam.as_deref(), &send) {
                Ok(picks) if !whole(&picks) => (picks, seam),
                // The words of a title alone can be counted as two as well.
                Err(reason) if reason != "other" || !(one || titled) => return Err(reason),
                _ => match plan.select(&answers, true)? {
                    Choice::One(picks) if named(&picks) => (picks, None),
                    // The other half asks for something that is not offered.
                    _ => return Err("other"),
                },
            }
        }
    };
    let earlier = open.earlier.as_ref();
    complete(text, &picks, seam.as_deref(), earlier, send, discover).map(Selection::Commands)
}

/// Fill in the values. No call is made for operations that have none.
fn complete(
    text: &str,
    picks: &[Pick],
    seam: Option<&str>,
    earlier: Option<&Earlier>,
    send: impl Fn(&Value) -> Result<natural::Decision, &'static str>,
    discover: impl FnOnce() -> Option<Vec<Value>>,
) -> Result<Vec<(Target, Intent)>, &'static str> {
    let has = |pick: &Pick, detail| details(pick.intent).contains(&detail);
    let devices = if picks.iter().any(|p| has(p, Device)) {
        discover().ok_or("home_unavailable")?
    } else {
        Vec::new()
    };
    let lines = lines(text);
    let mut words: Vec<&str> = Vec::new();
    for w in lines.iter().flatten() {
        if !words.contains(w) && words.len() < 80 {
            words.push(w);
        }
    }
    let timed = |p: &&Pick| has(p, Length) || matches!(p.intent, TimerCancel | TimerRemaining);
    let length = lines
        .iter()
        .find_map(|line| {
            let line: Vec<_> = line.iter().map(|w| w.to_lowercase()).collect();
            super::clock::spoken_duration(&line.iter().map(String::as_str).collect::<Vec<_>>())
        })
        // It is not clear whose it is.
        .filter(|_| picks.iter().filter(timed).count() == 1);
    // One of the halves may have been dropped as noise.
    let parts = seam
        .filter(|_| picks.len() == 2)
        .and_then(|w| halves(text, w))
        .map(|(a, b)| [a, b]);
    // "Нет, она называется X": the artist is in the earlier words.
    let earlier = earlier
        .filter(|_| matches!(picks, [p] if matches!(p.intent, NamedPlay | Enqueue | Search)));
    let mut asked = Vec::new();
    for (i, pick) in picks.iter().enumerate() {
        let part = parts.as_ref().map(|parts| parts[i].as_str());
        asked.extend(ask(i, pick, part, &words, &devices, length.is_some()));
    }
    if let Some(earlier) = earlier {
        asked.extend(references(
            &self::lines(&earlier.user),
            &self::lines(&earlier.reply),
        ));
    }
    let answers = if asked.is_empty() {
        Answers::default()
    } else {
        let body = json!({"input":natural::input(text),"questions":asked});
        Answers::read(&asked, send(&body)?.answers)?
    };
    let values = Values {
        answers,
        lines,
        length,
    };
    let mut out: Vec<(Target, Intent)> = Vec::new();
    for (i, pick) in picks.iter().enumerate() {
        // The user says the right title, or has said it and now adds only
        // whose song it is.
        let titled = || match (values.get("reference", WAS), earlier) {
            (Some("title"), _) => true,
            (Some("artist"), Some(earlier)) => values
                .name("title_", WAS, &self::lines(&earlier.user))
                .is_some(),
            _ => false,
        };
        match values.get("clues", i) {
            // "Расскажи про этот альбом" must not start anything.
            Some("talk") => return Err("music_talk"),
            // Only the thinker knows which song that is.
            Some("yes") if !titled() => return Err(UNCLEAR_MUSIC),
            _ => {}
        }
        let mut command = match earlier {
            Some(earlier) => {
                let music = referred(pick, i, &values, earlier)?;
                (Target::Playback(music), pick.intent)
            }
            None => build(pick, i, &values, &devices)?,
        };
        // One operation repeated by the model is still one operation.
        if out.contains(&command) {
            continue;
        }
        let later = out.iter().any(|(_, i)| *i == NamedPlay);
        match (&mut command, later) {
            ((Target::Playback(music::Request::Title(title)), intent), true)
                if *intent != Search =>
            {
                title.queue();
                *intent = Enqueue;
            }
            // Favorites have no name to put in the queue.
            ((_, NamedPlay), true) => return Err(UNCLEAR_MUSIC),
            ((Target::Playback(music::Request::Title(title)), _), _) => {
                title.next = values.get("position", i) == Some("next");
            }
            _ => {}
        }
        out.push(command);
    }
    Ok(out)
}
