//! From the words and the answers of the model to complete commands.
use super::*;
use clock::Clock;
use forecast::{Current, Period, Window};
use lights::Room;
use open::Open;

const KITCHEN: Room = Room::Named(&["кухня", "kitchen"]);
const BEDROOM: Room = Room::Named(&["спальня", "bedroom"]);

type Commands = Vec<(Target, Intent)>;

fn commands_after(
    earlier: Option<(&str, &str)>,
    text: &str,
    script: &Script,
) -> Result<Commands, &'static str> {
    let open = Open {
        earlier: earlier.map(|(user, reply)| Earlier {
            user: user.into(),
            reply: reply.into(),
        }),
        ..Default::default()
    };
    let lamp = json!({"entity_id":"light.table","name":"Table","state":"on","brightness":128});
    match understand(text, &open, script, Some(vec![lamp]))? {
        Selection::Commands(commands) => Ok(commands),
        other => panic!("{other:?}"),
    }
}

fn commands(text: &str, script: &Script) -> Result<Commands, &'static str> {
    commands_after(None, text, script)
}

fn forecast(text: &str, period: Option<Period>, script: &Script) -> (forecast::Request, bool) {
    let open = Open {
        period,
        ..Default::default()
    };
    let script = [&[("source", "weather")], script].concat();
    match understand(text, &open, &script, None).unwrap() {
        Selection::Forecast {
            request,
            same_period,
        } => (request, same_period),
        other => panic!("{other:?}"),
    }
}

/// The music that one command asks for.
fn title(commands: Commands) -> music::Title {
    match commands.into_iter().next() {
        Some((Target::Playback(music::Request::Title(title)), _)) => title,
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_offered_operation_can_be_built() {
    let values: &Script = &[
        ("level_0", "30"),
        ("device_0", "0"),
        ("kind_0", "track"),
        ("first_0", "настольную"),
        ("last_0", "лампу"),
        ("minutes_0", "5"),
        ("hour_0", "7"),
        ("minute_0", "30"),
    ];
    let body = natural::Plan::new("x y", None).body;
    let mut count = 0;
    for (topic, question) in [
        ("home", "home_op"),
        ("sound", "sound_op"),
        ("schedule", "schedule_op"),
        ("dnd", "dnd_op"),
    ] {
        let questions = body["questions"].as_array().unwrap();
        let asked = questions.iter().find(|q| q["name"] == question).unwrap();
        for choice in asked["choices"].as_array().unwrap() {
            let label = choice["value"].as_str().unwrap();
            let script: Vec<_> = [("source", topic), (question, &*label.to_owned().leak())]
                .into_iter()
                .chain(values.iter().copied())
                .collect();
            let result = commands("потуши настольную лампу", &script);
            if matches!(label, "none" | "keep" | "unsupported") {
                assert_eq!(result, Err("other"));
                continue;
            }
            let commands = result.unwrap_or_else(|e| panic!("{label} {e}"));
            let [(_, intent)] = commands[..] else {
                panic!("{label}")
            };
            assert_eq!(serde_json::to_value(intent).unwrap(), label);
            count += 1;
        }
    }
    assert!(count > 50);
}

#[test]
fn an_operation_needs_a_clear_wish() {
    let run = |script: &Script| {
        let script = [script, &[("source", "home"), ("home_op", "lights_off")]].concat();
        commands("Потуши свет", &script)
    };
    assert_eq!(run(&[]), Ok(vec![(Target::Lights(Room::Here), LightsOff)]));
    let both = run(&[("room", "kitchen"), ("second_room", "bedroom")]).unwrap();
    assert_eq!(
        both,
        [
            (Target::Lights(KITCHEN), LightsOff),
            (Target::Lights(BEDROOM), LightsOff)
        ]
    );
    for change in [
        ("polarity", "forbid"),
        ("when", "later"),
        ("count", "more"),
        ("home_op", "keep"),
        ("home_op", "none"),
        ("source", "sound"),
        ("source", "other"),
    ] {
        assert_eq!(run(&[change]), Err("other"), "{change:?}");
    }
    assert_eq!(run(&[("room", "another")]), Err("unsupported_room"));
    // An alarm carries its own time.
    let alarm = [
        ("source", "schedule"),
        ("schedule_op", "alarm_set"),
        ("when", "later"),
        ("hour_0", "7"),
        ("day_0", "tomorrow"),
    ];
    assert_eq!(
        commands("Разбуди завтра в семь", &alarm).unwrap()[0].1,
        AlarmSet
    );
    // A question needs no permission.
    let volume = [
        ("source", "sound"),
        ("sound_op", "volume"),
        ("polarity", "forbid"),
    ];
    let fact = (Target::Answer(Room::Here, None), Volume);
    assert_eq!(commands("Какая громкость", &volume), Ok(vec![fact]));
}

#[test]
fn a_whole_answer_is_checked_before_it_is_used() {
    let plan = natural::Plan::new("А завтра?", Some(Period::Today));
    let good = answers(&plan.body, &[("source", "weather"), ("period", "tomorrow")]);
    let run = |v: &Value| {
        let answers = plan.read(serde_json::from_value(v.clone()).unwrap())?;
        plan.select(&answers, false)
    };
    assert!(run(&good).is_ok());
    for index in 0..good["answers"].as_array().unwrap().len() {
        for (field, bad) in [
            ("choice", "no_such_choice"),
            ("name", "bogus"),
            ("type", "other"),
        ] {
            let mut changed = good.clone();
            changed["answers"][index][field] = json!(bad);
            assert_eq!(run(&changed), Err("invalid_answer"));
        }
        let mut missing = good.clone();
        missing["answers"].as_array_mut().unwrap().remove(index);
        assert_eq!(run(&missing), Err("invalid_answer"));
    }
    // One question can be refused, and that says nothing about the others.
    let mut refused = good.clone();
    refused["answers"][3] = json!({"name":"city_first","type":"refusal"});
    assert!(run(&refused).is_ok());
}

#[test]
fn a_seam_can_be_a_day_or_a_part_of_a_name() {
    // "А в воскресенье" goes on with the forecast.
    let sunday = [("period", "sunday"), ("second_start", "воскресенье")];
    let (request, _) = forecast("А в воскресенье", None, &sunday);
    assert_eq!(request.period, Period::Sunday);

    // First looked at as two, then, when that does not work out, as one.
    let song = [
        ("source", "sound"),
        ("sound_op", "named_play"),
        ("named", "yes"),
        ("second_start", "и"),
        ("kind_0", "track"),
        ("first_0", "Хозяин"),
        ("last_0", "Шут"),
    ];
    let music = title(commands("Включи «Хозяин леса», Король и Шут", &song).unwrap());
    assert_eq!(music.query, "Хозяин леса Король и Шут");

    // The words of a title can look like something the speaker cannot do.
    let night = |named| {
        let script = [
            ("source", "sound"),
            ("sound_op", "unsupported"),
            ("named", named),
            ("kind_0", "track"),
            ("first_0", "спокойной"),
            ("last_0", "ночи"),
        ];
        commands("Включи спокойной ночи группу кино", &script)
    };
    assert_eq!(title(night("yes").unwrap()).query, "спокойной ночи");
    // Without its title "включи" is a request for any music.
    let janice = [
        ("source", "dnd"),
        ("named", "yes"),
        ("second_start", "Janice"),
        ("topic_1", "sound"),
        ("sound_op_1", "play"),
        ("topic_2", "none"),
        ("kind_0", "track"),
        ("first_0", "Janice"),
        ("last_0", "STFU"),
    ];
    let music = title(commands("Включи Janice STFU", &janice).unwrap());
    assert_eq!(music.query, "Janice STFU");
    // Its words can be counted as two requests as well.
    let script = [
        ("source", "sound"),
        ("sound_op", "unsupported"),
        ("named", "yes"),
        ("count", "two"),
        ("topic_1", "sound"),
        ("sound_op_1", "unsupported"),
        ("topic_2", "sound"),
        ("kind_0", "track"),
        ("first_0", "спокойной"),
        ("last_0", "кино"),
    ];
    let counted = commands("Включи спокойной ночи группу кино", &script).unwrap();
    assert_eq!(title(counted).query, "спокойной ночи группу кино");
    assert_eq!(night("no"), Err("other"));
}

#[test]
fn two_operations_are_split_and_a_question_is_never_dropped() {
    let run = |second: &Script| {
        let first = [
            ("source", "home"),
            ("home_op", "lights_off"),
            ("count", "two"),
            ("second_start", "и"),
            ("topic_1", "home"),
            ("home_op_1", "lights_off"),
        ];
        let commands = commands("Потуши свет и останови музыку", &[second, &first].concat())?;
        Ok(commands
            .into_iter()
            .map(|(_, intent)| intent)
            .collect::<Vec<_>>())
    };
    let stop = [("topic_2", "sound"), ("sound_op_2", "stop")];
    assert_eq!(run(&stop), Ok(vec![LightsOff, Stop]));
    // "Выключи свет, а музыку оставь".
    let spared = [&stop[..], &[("polarity_2", "keep")]].concat();
    assert_eq!(run(&spared), Ok(vec![LightsOff]));
    let later = [&stop[..], &[("when_2", "later")]].concat();
    assert_eq!(run(&later), Err("other"));
    let volume = [("topic_2", "sound"), ("sound_op_2", "volume")];
    assert_eq!(run(&volume), Ok(vec![LightsOff, Volume]));
    assert_eq!(
        run(&[("topic_2", "local_time")]),
        Ok(vec![LightsOff, LocalTime])
    );
    // Misheard words next to an operation are not a second one.
    assert_eq!(run(&[("topic_2", "none")]), Ok(vec![LightsOff]));
    // The same operation twice is still one.
    let same = [("topic_2", "home"), ("home_op_2", "lights_off")];
    assert_eq!(run(&same), Ok(vec![LightsOff]));
    assert_eq!(run(&[("topic_2", "other")]), Err("other"));
    // "Потуши свет и напомни купить хлеб" can be counted as one.
    let one = [("count", "one"), ("topic_2", "other")];
    assert_eq!(run(&one), Err("other"));
    assert_eq!(
        run(&[("topic_2", "home"), ("home_op_2", "keep")]),
        Err("other")
    );
}

#[test]
fn a_second_piece_of_music_is_queued() {
    let script = [
        ("source", "sound"),
        ("sound_op", "named_play"),
        ("count", "two"),
        ("second_start", "и"),
        ("topic_1", "sound"),
        ("sound_op_1", "named_play"),
        ("topic_2", "sound"),
        ("sound_op_2", "named_play"),
        ("kind_0", "artist"),
        ("first_0", "Металлику"),
        ("last_0", "Металлику"),
        ("kind_1", "artist"),
        ("first_1", "Земфиру"),
        ("last_1", "Земфиру"),
    ];
    let mut commands = commands("Включи Металлику и потом Земфиру", &script).unwrap();
    assert_eq!((commands[0].1, commands[1].1), (NamedPlay, Enqueue));
    let second = title(commands.split_off(1));
    assert!(second.after && second.query == "Земфиру");
}

#[test]
fn a_described_song_needs_the_thinker_and_talk_starts_nothing() {
    let play = |clues, reference| {
        let script = [
            ("source", "sound"),
            ("sound_op", "named_play"),
            ("clues_0", clues),
            ("reference_9", reference),
            ("kind_0", "track"),
            ("first_0", "Выходные"),
            ("last_0", "Выходные"),
        ];
        // The reply of the speaker has no words at all.
        let earlier = Some(("Включи песню Дрейка", "."));
        commands_after(earlier, "Выходные", &script)
    };
    assert_eq!(play("yes", "no"), Err(UNCLEAR_MUSIC));
    assert_eq!(play("talk", "no"), Err("music_talk"));
    // The right title was said at last.
    assert_eq!(title(play("yes", "title").unwrap()).query, "Выходные");
}

#[test]
fn a_reference_takes_the_names_from_the_earlier_exchange() {
    let run = |earlier, text, script: &Script| {
        let script = [script, &[("source", "sound"), ("sound_op", "named_play")]].concat();
        let title = title(commands_after(Some(earlier), text, &script).unwrap());
        (title.kind, title.query, title.of)
    };
    let toliver = Some("Дон Толивера".to_owned());
    let earlier = ("Включи песню Sorry от Дон Толивера", "Включаю Sorry.");
    let renamed = [
        ("reference_9", "title"),
        ("first_0", "Surreal"),
        ("last_0", "Surreal"),
        ("of_first_9", "Дон"),
        ("of_last_9", "Толивера"),
    ];
    assert_eq!(
        run(earlier, "Нет, она называется Surreal", &renamed),
        ("track", "Surreal".into(), toliver.clone())
    );
    // The title stays and only the artist is corrected.
    let artist = [
        ("reference_9", "artist"),
        ("of_first_0", "Бибера"),
        ("of_last_0", "Бибера"),
        ("title_first_9", "Sorry"),
        ("title_last_9", "Sorry"),
    ];
    assert_eq!(
        run(earlier, "Нет, у Бибера", &artist),
        ("track", "Sorry".into(), Some("Бибера".into()))
    );
    // A pronoun is never a title.
    let mentioned = [
        ("reference_9", "mentioned"),
        ("kind_0", "album"),
        ("first_0", "его"),
        ("last_0", "его"),
        ("reply_title_first_9", "Найтрус"),
        // The model takes in too much.
        ("reply_title_last_9", "Толивера"),
        ("reply_of_first_9", "Дона"),
        ("reply_of_last_9", "Толивера"),
    ];
    let earlier = (
        "Какой последний альбом у Don Toliver",
        "Последний альбом — «Найтрус» Дона Толивера.",
    );
    assert_eq!(
        run(earlier, "Включи его", &mentioned),
        ("album", "Найтрус".into(), Some("Дона Толивера".into()))
    );
}

#[test]
fn the_newest_music_needs_only_the_artist() {
    let run = |earlier, text, script: &Script| {
        let base = [
            ("source", "sound"),
            ("sound_op", "named_play"),
            ("newest_0", "yes"),
        ];
        commands_after(earlier, text, &[script, &base].concat()).map(title)
    };
    let short = |t: music::Title| (t.newest, t.kind, t.query, t.from);
    let drake = [("of_first_0", "Дрейка"), ("of_last_0", "Дрейка")];
    let song = run(None, "Включи последний трек Дрейка", &drake).unwrap();
    assert_eq!(short(song), (true, "track", "Дрейка".into(), None));
    let album = [&drake[..], &[("kind_0", "album")]].concat();
    let album = run(None, "Включи новый альбом Дрейка", &album).unwrap();
    assert_eq!(short(album), (true, "album", "Дрейка".into(), None));
    // The artist was named before, or plays now.
    let earlier = Some(("Включи Дрейка", "Включил старую песню."));
    let before = [("of_first_9", "Дрейка"), ("of_last_9", "Дрейка")];
    let song = run(earlier, "Мне нужен последний трек", &before).unwrap();
    assert_eq!(short(song), (true, "track", "Дрейка".into(), None));
    let song = run(None, "Включи его последний трек", &[("from_0", "artist")]).unwrap();
    assert_eq!(short(song), (true, "track", String::new(), Some("artist")));
    let nobody = run(None, "Включи последний трек", &[]);
    assert_eq!(nobody.err(), Some(UNCLEAR_MUSIC));
}

#[test]
fn a_title_is_the_answer_to_the_question_about_it() {
    let asked = Some(("Включи песню", "Как она называется?"));
    // Without the question these words stop the music.
    let script = [
        ("source", "sound"),
        ("sound_op", "stop"),
        ("title_answer", "yes"),
        ("kind_0", "unknown"),
    ];
    let music = title(commands_after(asked, "Burn This Shit Down", &script).unwrap());
    assert_eq!((music.kind, &*music.query), ("any", "Burn This Shit Down"));
    let plain = commands("Burn This Shit Down", &script[..2]).unwrap();
    assert_eq!(plain[0].1, Stop);
}

#[test]
fn a_name_must_have_been_said_in_this_order() {
    let play = |script: &Script| {
        let base = [
            ("source", "sound"),
            ("sound_op", "named_play"),
            ("kind_0", "track"),
        ];
        commands(
            "Поставь Another Brick in the Wall",
            &[script, &base].concat(),
        )
    };
    let wall = play(&[("first_0", "Another"), ("last_0", "Wall")]).unwrap();
    assert_eq!(title(wall).query, "Another Brick in the Wall");
    let backwards = play(&[("first_0", "Wall"), ("last_0", "Another")]);
    assert_eq!(backwards, Err(UNCLEAR_MUSIC));
    // "Duran Duran" has a word twice, but the choices are unique.
    let script = [
        ("source", "sound"),
        ("sound_op", "named_play"),
        ("kind_0", "artist"),
        ("first_0", "Duran"),
        ("last_0", "Duran"),
    ];
    let duran = commands("Поставь Duran Duran", &script).unwrap();
    assert_eq!(title(duran).query, "Duran Duran");
}

#[test]
fn a_relative_level_is_never_taken_for_an_exact_one() {
    let run = |topic, operation, script: &Script| {
        let base = match topic {
            "sound" => [("source", topic), ("sound_op", operation)],
            _ => [("source", topic), ("home_op", operation)],
        };
        let script = [script, &base, &[("level_0", "10")]].concat();
        commands("поярче", &script).unwrap().remove(0).0
    };
    let volume = |script: &Script| run("sound", "volume_set", script);
    let light = |script: &Script| match run("home", "adjust_lights", script) {
        Target::Lighting(lighting::Setting::Room(Room::Here, data)) => data,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        volume(&[("change_0", "up"), ("by_0", "10")]),
        Target::LevelBy(10)
    );
    assert_eq!(volume(&[("change_0", "down")]), Target::LevelBy(-10));
    assert_eq!(volume(&[("change_0", "exact")]), Target::Level(10));
    assert_eq!(light(&[("change_0", "up")]), json!({"brightness_step":25}));
    let down = light(&[("change_0", "down"), ("by_0", "40")]);
    assert_eq!(down, json!({"brightness_step":-40}));
    let blue = light(&[("change_0", "exact"), ("color_0", "blue")]);
    assert_eq!(blue, json!({"brightness_pct":10,"rgb_color":[0,0,255]}));
}

#[test]
fn nothing_is_done_when_only_a_part_is_understood() {
    let strip = [
        ("source", "home"),
        ("home_op", "adjust_strip"),
        ("level_0", "30"),
    ];
    assert!(commands("Подсветку на 30", &strip).is_ok());
    let warm = [&strip[..], &[("color_0", "other")]].concat();
    assert_eq!(
        commands("Подсветку бежевую на 30", &warm),
        Err("unsupported_setting")
    );
    // The strip has no steps and the lamps take a step or a color.
    for op in ["adjust_strip", "adjust_lights"] {
        let dimmer = [
            ("source", "home"),
            ("home_op", op),
            ("change_0", "down"),
            ("color_0", "blue"),
        ];
        let both = commands("Синим и потемнее", &dimmer);
        assert_eq!(both, Err("unsupported_setting"), "{op}");
    }
    let lamp = |script: &Script| {
        let base = [("source", "home"), ("home_op", "device_on")];
        commands("Включи лампу", &[script, &base].concat())
    };
    assert_eq!(lamp(&[]), Err("unknown_device"));
    let unclear = lamp(&[("device_0", "unclear")]).unwrap();
    assert_eq!(unclear, [(Target::Device(None), DeviceOn)]);
    let base = [("source", "home"), ("home_op", "device_on")];
    let offline = understand("Включи лампу", &Open::default(), &base, None);
    assert_eq!(offline, Err("home_unavailable"));
    let alarm = |script: &Script| {
        let base = [("source", "schedule"), ("schedule_op", "alarm_set")];
        commands("Разбуди в семь", &[script, &base].concat())
    };
    assert_eq!(alarm(&[("hour_0", "ambiguous")]), Err("unclear_time"));
    assert_eq!(alarm(&[]), Err("missing_time"));
    // One day of a repeating alarm is not the whole alarm.
    for op in ["alarm_disable", "alarm_move"] {
        let once = [
            ("source", "schedule"),
            ("schedule_op", op),
            ("hour_0", "7"),
            ("day_0", "tomorrow"),
        ];
        let result = commands("Завтра будильник не нужен", &once);
        assert_eq!(result, Err("unsupported_period"), "{op}");
    }
}

#[test]
fn durations_come_from_the_words() {
    for (text, seconds) in [
        ("Засеки полтора часа", Some(5400)),
        ("Засеки два с половиной часа", Some(9000)),
        ("Засеки час двадцать минут, ладно", Some(4800)),
        ("Засеки 10 минут 30 секунд", Some(630)),
        ("Засеки пять минут или десять минут", None),
        ("Засеки немного", None),
    ] {
        let script = [("source", "schedule"), ("schedule_op", "timer_start")];
        let expected = match seconds {
            Some(n) => Ok(vec![(Target::Clock(Clock::Start(n)), TimerStart)]),
            None => Err("missing_time"),
        };
        assert_eq!(commands(text, &script), expected, "{text}");
    }
    let script = [("source", "schedule"), ("schedule_op", "timer_cancel")];
    let cancel = commands("Убери таймер на пять минут", &script).unwrap();
    assert_eq!(
        cancel,
        [(Target::Clock(Clock::Cancel(Some(300))), TimerCancel)]
    );
}

#[test]
fn a_question_about_the_alarms_keeps_its_day() {
    let run = |day| {
        let script = [
            ("source", "schedule"),
            ("schedule_op", "alarms"),
            ("period", day),
        ];
        let mut commands = commands("Какие будильники в пятницу?", &script)?;
        match commands.remove(0).0 {
            Target::Answer(_, day) => Ok(day),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(run("friday"), Ok(Some(Period::Friday)));
    assert_eq!(run("unspecified"), Ok(None));
    assert_eq!(run("multiple"), Err("unsupported_period"));
}

#[test]
fn a_city_is_one_phrase_that_was_said() {
    let input = natural::paired(
        "Погода в Нижнем Новгороде и прогноз",
        "Что в Санкт-Петербурге завтра или в субботу?",
    );
    let check = |place, first, last| {
        let script = [
            ("place", place),
            ("city_first", first),
            ("city_last", last),
            ("period", "tomorrow"),
        ];
        forecast(&input, None, &script).0
    };
    let nizhny = check("named", "Нижнем", "Новгороде");
    assert_eq!(nizhny.city.as_deref(), Some("Нижнем Новгороде"));
    let petersburg = check("named", "Санкт-Петербурге", "Санкт-Петербурге");
    assert_eq!(petersburg.city.as_deref(), Some("Санкт-Петербурге"));
    // A contradiction must not end up at the place of the speaker or in the
    // previous city.
    let berlin = crate::Place {
        city: Some("Berlin".into()),
        ..Default::default()
    };
    for (place, first, last) in [
        ("named", "Нижнем", "Санкт-Петербурге"),
        ("named", "Новгороде", "Нижнем"),
        ("named", "Нижнем", "_none"),
        ("named", "_multiple", "_multiple"),
        ("region", "_multiple", "_multiple"),
        ("same", "Нижнем", "Новгороде"),
    ] {
        let mut request = check(place, first, last);
        request.inherit(&nizhny, false);
        request.local(&berlin);
        assert!(!request.located(), "{place} {first} {last}");
    }
    let mut here = check("local", "_none", "_none");
    here.inherit(&nizhny, false);
    here.local(&berlin);
    assert_eq!(here.city.as_deref(), Some("Berlin"));
}

#[test]
fn several_dates_are_never_reduced_to_one_day() {
    for window in ["weekend", "week", "dates", "daily", "morning"] {
        let script = [("period", "multiple"), ("window", window)];
        let (request, _) = forecast("Погода завтра и на выходных?", None, &script);
        assert_eq!(request.window, Some(Window::Outlook));
        assert_eq!(request.current, Some(Current::Include));
    }
    for (script, period, window) in [
        (&[("period", "today")][..], Period::Today, None),
        (
            &[("period", "tomorrow"), ("window", "evening")],
            Period::Tomorrow,
            Some(Window::Evening),
        ),
        (
            &[("window", "next_hours"), ("length", "3")],
            Period::Today,
            Some(Window::NextHours(3)),
        ),
        (
            &[("window", "weekend")],
            Period::Today,
            Some(Window::Weekend),
        ),
        (&[("period", "other")], Period::Today, Some(Window::Outlook)),
        // The evening of a day that is not in the list is no evening of today.
        (
            &[("period", "other"), ("window", "evening")],
            Period::Today,
            Some(Window::Outlook),
        ),
    ] {
        let (request, _) = forecast("Погода?", None, script);
        assert_eq!(
            (request.period, request.window),
            (period, window),
            "{script:?}"
        );
    }
}

#[test]
fn a_place_alone_asks_about_the_day_of_the_previous_forecast() {
    let place = [
        ("place", "named"),
        ("city_first", "Лондоне"),
        ("city_last", "Лондоне"),
    ];
    let (request, same) = forecast("А в Лондоне?", Some(Period::Tomorrow), &place);
    assert!(same && request.period == Period::Tomorrow);
    // Without a previous forecast it is about now.
    let (request, same) = forecast("А в Лондоне?", None, &place);
    assert!(!same && request.period == Period::Now);
    // The model learns about the topic, not about the previous city.
    let body = natural::Plan::new("А завтра?", Some(Period::Today)).body;
    let input = body["input"].as_str().unwrap();
    assert!(input.contains("weather forecast") && input.ends_with("А завтра?"));
}
