//! Forecast and actual spoken text can differ. These are synthetic splits,
//! not recordings. Assert the sequence a listener sees, including the last word.
use super::{Readings, Scene, Scene::*, Weather};

fn temperatures(values: Vec<i16>) -> Readings {
    Readings {
        temperatures: values,
        ..Readings::default()
    }
}

pub(super) const REPORTS: &[(&str, &str, &[Scene])] = &[
    (
        "Сейчас около нуля, снежная крупа. Ощущается как минус три.",
        "Сейчас около нуля, идёт снежная крупа. По ощущениям — минус три.",
        &[Temperature(0), Snow, Temperature(-3)],
    ),
    (
        "Сейчас около девяти градусов тепла, переменная облачность. Ощущается как семь градусов.",
        "Сейчас около девяти градусов тепла, переменная облачность. Ощущается примерно как семь.",
        &[Temperature(9), PartlyCloudy, Temperature(7)],
    ),
    (
        "Сейчас около семнадцати градусов, небольшой ливень. Днём потеплеет примерно до двадцати четырёх.",
        "Сейчас около семнадцати градусов, небольшой ливень. Днём потеплеет примерно до двадцати четырёх.",
        &[Temperature(17), Rain, Temperature(24)],
    ),
    (
        "На метеостанции морозило до минус пятидесяти двух с половиной градусов.",
        "По последним данным, на метеостанции было минус пятьдесят два с половиной градуса.",
        &[Temperature(-53)],
    ),
    (
        "Сейчас пасмурно, около девяти градусов, ощущается как восемь. Сегодня возможен дождь.",
        "Сейчас пасмурно, около девяти градусов, ощущается как восемь. Сегодня возможен дождь.",
        &[Cloud, Temperature(9), Temperature(8), Rain],
    ),
    (
        "Сейчас пасмурно, около четырёх градусов, ощущается как один. Сегодня осадки почти неизбежны.",
        "Сейчас пасмурно, около четырёх градусов, ощущается как один. Сегодня осадки почти наверняка будут, так что зонт пригодится.",
        &[Cloud, Temperature(4), Temperature(1), Precipitation],
    ),
    (
        "Около нуля, снежные зёрна. По ощущениям примерно минус три.",
        "Сейчас около нуля, идёт снежная крупа, по ощущениям примерно минус три.",
        &[Temperature(0), Snow, Temperature(-3)],
    ),
    (
        "Пасмурно, +0.5°. Влажность 98%. Вероятность осадков 0%. Ощущается как −2°.",
        "Пасмурно, плюс ноль с половиной градуса. Влажность воздуха девяносто восемь процентов. Вероятность осадков ноль процентов. Ощущается как минус два.",
        &[Cloud, Temperature(1), Humidity(98), Temperature(-2)],
    ),
    (
        "Сейчас в городе десять и четыре десятых градуса тепла.",
        "Сейчас в городе десять и четыре десятых градуса тепла.",
        &[Temperature(10)],
    ),
    (
        FROST,
        FROST,
        &[Sun, Temperature(-51), Humidity(63), Wind],
    ),
    (
        "Ясно, две и три десятых градуса тепла, ощущается как минус ноль целых четыре десятых градуса. Влажность воздуха — семьдесят шесть процентов.",
        "Ясно, две и три десятых градуса тепла, ощущается как минус ноль целых четыре десятых градуса. Влажность воздуха — семьдесят шесть процентов.",
        &[Sun, Temperature(2), Temperature(0), Humidity(76)],
    ),
];

/// Deliver each fragment with a small network delay, estimate audio as 200 ms
/// per fragment and leave 160 ms in the player. Never feed an oracle transcript.
pub(super) fn stream(
    mut w: Weather,
    spoken: &str,
    width: usize,
    delay: u64,
    mut tick: impl FnMut(&mut Weather, u64),
) {
    let chars: Vec<_> = spoken.chars().collect();
    let mut parts = chars.chunks(width);
    let end = parts.len() as u64 * 200 + 400;
    for now in (0..end + 1100).step_by(20) {
        if now >= delay && (now - delay).is_multiple_of(200) {
            if let Some(part) = parts.next() {
                let at = 200 + now - delay;
                w.fragment(at, at + 200, &part.iter().collect::<String>());
                if now == delay {
                    w.created();
                }
            }
        }
        if (200..end).contains(&now) {
            w.voice(now);
        }
        tick(&mut w, now.saturating_sub(160));
    }
}

fn assert_report(forecast: &str, spoken: &str, expected: &[Scene]) {
    assert_stream(
        || {
            let mut w = Weather::default();
            w.forecast(forecast, true);
            w
        },
        spoken,
        expected,
    );
}

fn assert_stream(start: impl Fn() -> Weather, spoken: &str, expected: &[Scene]) {
    for width in [3, 5, 7] {
        for delay in [80, 320] {
            for spoken in [spoken, spoken.trim_end_matches('.')] {
                let mut seen = Vec::new();
                let mut last = None;
                stream(start(), spoken, width, delay, |w, played| {
                    let picture = w.turn.picture(played).map(|p| p.0);
                    if let Some(scene) = picture.filter(|_| picture != last) {
                        seen.push(scene);
                    }
                    last = picture;
                });
                assert_eq!(seen, expected, "{spoken} width={width} delay={delay}");
                assert!(last.is_none());
            }
        }
    }
}

pub(super) fn rooms(answer: &str) -> Weather {
    let readings = crate::hass::test_readings(serde_json::json!({"entities":[
        {"entity_id":"sensor.one","area":"Kitchen","device_class":"temperature","state":"22.42","unit_of_measurement":"°C"},
        {"entity_id":"sensor.two","area":"Kitchen","device_class":"humidity","state":"45","unit_of_measurement":"%"},
        {"entity_id":"climate.three","area":"Bedroom","state":"heat","current_temperature":20.5,"temperature":24,
         "current_humidity":52.9,"humidity":60}
    ]}));
    let mut w = Weather::default();
    w.request("А на кухне?");
    w.home(answer, readings);
    w
}

pub(super) const ROOMS_PLAN: &str = "На кухне 22,4 °C. В спальне 20,5 °C.";
pub(super) const ROOMS_SPOKEN: &str =
    "На кухне двадцать две целых и четыре десятых градуса. В спальне двадцать с половиной.";

pub(super) const AIR_PLAN: &str = "На кухне 22,4 °C и влажность 45%. В спальне влажность 53%.";
pub(super) const AIR_SPOKEN: &str = "На кухне двадцать две целых четыре десятых градуса, влажность сорок пять процентов. В спальне пятьдесят три процента.";

#[test]
fn humidity_tracks_the_spoken_value_and_room() {
    assert_stream(
        || rooms(AIR_PLAN),
        AIR_SPOKEN,
        &[Tenths(224), Humidity(45), Humidity(53)],
    );
    assert_stream(
        || rooms(AIR_PLAN),
        "В спальне влажность 53%. На кухне 45% и 22,4 градуса.",
        &[Humidity(53), Humidity(45), Tenths(224)],
    );
    for spoken in [
        "Влажность воздуха сорок пять процентов.",
        "На кухне около сорока пяти процентов.",
        "Влажность сейчас 45.",
        "Сорок пять процентов.",
        "45 %.",
        "Влажность — 45 процентов, батарея 53 процента.",
    ] {
        assert_stream(|| rooms("На кухне влажность 45%."), spoken, &[Humidity(45)]);
    }
}

#[test]
fn a_humidity_question_can_have_a_short_answer() {
    assert_stream(
        || {
            let mut w = Weather::default();
            w.request("А какая влажность на кухне?");
            w.home(
                "Сорок пять процентов.",
                Readings {
                    humidity: vec![45],
                    ..Readings::default()
                },
            );
            w
        },
        "45%.",
        &[Humidity(45)],
    );
}

#[test]
fn humidity_is_distinct_from_temperature_and_other_percentages() {
    for speech in [
        "Заряд батареи 45%.",
        "Яркость сорок пять процентов.",
        "Влажность 46%.",
        "Целевая влажность 45%.",
        "Влажность 60%.",
        "Влажность неизвестна.",
    ] {
        assert_stream(|| rooms("Влажность сорок пять процентов."), speech, &[]);
    }
    assert_stream(|| rooms("Заряд 45%."), "Сорок пять процентов.", &[]);
    assert_stream(
        || rooms("В спальне влажность 60%."),
        "Влажность шестьдесят процентов.",
        &[],
    );
    for spoken in [
        "Влажность двадцать два процента. Температура двадцать два градуса.",
        "22% и 22°.",
    ] {
        assert_stream(
            || {
                let mut w = Weather::default();
                w.home(
                    "В комнате 22°, влажность 22%.",
                    Readings {
                        temperatures: vec![220],
                        humidity: vec![22],
                    },
                );
                w
            },
            spoken,
            &[Humidity(22), Temperature(22)],
        );
    }
}

#[test]
fn all_humidity_values_as_digits_and_spoken_percentages() {
    let units = [
        "ноль",
        "один",
        "два",
        "три",
        "четыре",
        "пять",
        "шесть",
        "семь",
        "восемь",
        "девять",
        "десять",
        "одиннадцать",
        "двенадцать",
        "тринадцать",
        "четырнадцать",
        "пятнадцать",
        "шестнадцать",
        "семнадцать",
        "восемнадцать",
        "девятнадцать",
    ];
    let tens = [
        "",
        "",
        "двадцать",
        "тридцать",
        "сорок",
        "пятьдесят",
        "шестьдесят",
        "семьдесят",
        "восемьдесят",
        "девяносто",
        "сто",
    ];
    for n in 0..=100usize {
        let word = match n {
            0..20 => units[n].to_owned(),
            _ if n.is_multiple_of(10) => tens[n / 10].to_owned(),
            _ => format!("{} {}", tens[n / 10], units[n % 10]),
        };
        let unit = match (n / 10, n % 10) {
            (1, _) => "процентов",
            (_, 1) => "процент",
            (_, 2..=4) => "процента",
            _ => "процентов",
        };
        let digits = format!("Влажность {n}%.");
        let spoken = format!("Влажность {word} {unit}.");
        let expected = Humidity(n as u8);
        assert_report(&digits, &spoken, &[expected]);
        assert_report(&spoken, &digits, &[expected]);
        // Put a second value in the same forecast that shares the first
        // digit or the tens word. Neither should be shown prematurely.
        let other = match n {
            0 | 100 => 10,
            1..=9 => n * 10,
            _ if n.is_multiple_of(10) => n + 1,
            _ => n / 10 * 10,
        };
        assert_report(
            &format!("{digits} Позже влажность {other}%."),
            &format!("{spoken} Позже влажность {other}%."),
            &[expected, Humidity(other as u8)],
        );
        assert_report(
            &format!("Влажность {other}%. Затем {digits}"),
            &format!("Влажность {other}%. Затем {spoken}"),
            &[Humidity(other as u8), expected],
        );
        for speech in [format!("В комнате {word} {unit}."), spoken, digits] {
            assert_stream(
                || {
                    let mut w = Weather::default();
                    w.home(
                        &format!("Влажность {n}%."),
                        Readings {
                            humidity: vec![n as u8],
                            ..Readings::default()
                        },
                    );
                    w
                },
                &speech,
                &[Humidity(n as u8)],
            );
        }
    }
}

#[test]
fn forecast_humidity_is_separate_from_other_percentages() {
    for (answer, speech, expected) in [
        (
            "Влажность 83%.",
            "Относительная влажность воздуха около восьмидесяти трёх процентов.",
            &[Humidity(83)][..],
        ),
        (
            "Влажность 72%.",
            "Семьдесят два процента влажности.",
            &[Humidity(72)],
        ),
        (
            "Влажность 72%.",
            "Сейчас семьдесят два процента.",
            &[Humidity(72)],
        ),
        (
            "Влажность 72%.",
            "Вероятность осадков семьдесят два процента.",
            &[],
        ),
        ("Влажность 80%.", "Облачность восемьдесят процентов.", &[]),
        ("Облачность 25%. Затем +22°. Влажность 68%.", "Сейчас облачность двадцать пять процентов. Влажность шестьдесят восемь процентов. Температура двадцать два градуса.", &[Cloud, Humidity(68), Temperature(22)]),
        ("Вероятность осадков 25%. Затем +22°. Влажность 25%.", "Сейчас вероятность осадков двадцать пять процентов. Влажность двадцать пять процентов. Температура двадцать два градуса.", &[Humidity(25), Temperature(22)]),
        ("Влажность 95%.", "Влажность неизвестна.", &[]),
        (
            "Сейчас +22°. Влажность 22%.",
            "Сейчас двадцать два градуса, влажность двадцать два процента.",
            &[Temperature(22), Humidity(22)],
        ),
        (
            "Влажность 80%. К вечеру 85%.",
            "Влажность восемьдесят процентов. К вечеру влажность восемьдесят пять процентов.",
            &[Humidity(80), Humidity(85)],
        ),
        (
            "Влажность 85%. Позже влажность 80%.",
            "Влажность восемьдесят пять процентов. Позже влажность восемьдесят процентов.",
            &[Humidity(85), Humidity(80)],
        ),
        (
            "Влажность 83%, шанс осадков 20%.",
            "Влажность 83%, шанс осадков 20%.",
            &[Humidity(83)],
        ),
        (
            "Сейчас пасмурно.",
            "Пасмурно, влажность 75%.",
            &[Cloud, Humidity(75)],
        ),
        (
            "Влажность 99.6%.",
            "Влажность сто процентов.",
            &[Humidity(100)],
        ),
        ("Влажность 101%.", "Влажность 101%.", &[]),
        (
            "Вероятность осадков 80%.",
            "Вероятность осадков восемьдесят процентов.",
            &[],
        ),
        ("Нет данных.", "Около восьмидесяти процентов.", &[]),
    ] {
        assert_report(answer, speech, expected);
    }
}

#[test]
fn short_outdoor_humidity_answer_without_a_weather_tool() {
    assert_stream(
        || {
            let mut w = Weather::default();
            w.request("А какая влажность на улице?");
            w.forecast("Около 84%.", false);
            w
        },
        "Восемьдесят четыре процента.",
        &[Humidity(84)],
    );
}

#[test]
fn humidity_extremes_and_shared_prefixes() {
    for (n, phrase) in [
        (0, "ноль процентов"),
        (1, "один процент"),
        (4, "четыре процента"),
        (21, "двадцать один процент"),
        (99, "девяносто девять процентов"),
        (100, "сто процентов"),
    ] {
        assert_stream(
            || {
                let mut w = Weather::default();
                w.home(
                    &format!("Влажность {n}%."),
                    Readings {
                        humidity: vec![n],
                        ..Readings::default()
                    },
                );
                w
            },
            &format!("Влажность воздуха {phrase}."),
            &[Humidity(n)],
        );
    }
    assert_stream(
        || {
            let mut w = Weather::default();
            w.home(
                "Влажность 45%, а в спальне 40%.",
                Readings {
                    humidity: vec![40, 45],
                    ..Readings::default()
                },
            );
            w
        },
        "Влажность сорок пять процентов. В спальне сорок процентов.",
        &[Humidity(45), Humidity(40)],
    );
}

#[test]
fn current_measurements_follow_the_spoken_room() {
    assert_stream(
        || rooms(ROOMS_PLAN),
        ROOMS_SPOKEN,
        &[Tenths(224), Tenths(205)],
    );
    for speech in [
        "На кухне двадцать два и четыре.",
        "На кухне двадцать две целых четыре десятых градуса.",
        "На кухне сейчас 22.4 градуса, влажность 45 процентов.",
        "На кухне плюс двадцать два запятая четыре.",
        "На кухне 22,4°.",
    ] {
        assert_stream(|| rooms("На кухне 22,4 градуса."), speech, &[Tenths(224)]);
    }
    assert_stream(
        || rooms("В спальне двадцать с половиной градусов."),
        "В спальне 20,5 градуса. Задано двадцать четыре градуса.",
        &[Tenths(205)],
    );
}

#[test]
fn no_household_icons_or_unverified_values() {
    for speech in [
        "На кухне двадцать два и восемь градуса.",
        "Цель — двадцать четыре градуса.",
        "Ясно. Влажность сорок пять процентов.",
        "В спальне 20,5 градуса.",
    ] {
        assert_stream(|| rooms("На кухне 22,4 градуса."), speech, &[]);
    }
    assert_stream(
        || {
            let mut w = Weather::default();
            w.request("Сколько градусов в помещении?");
            w.home("Датчик недоступен. Задано 24 градуса.", Readings::default());
            w
        },
        "Задано двадцать четыре градуса.",
        &[],
    );
}

#[test]
fn overlapping_measurements_do_not_flash_a_prefix() {
    for spoken in [
        "На кухне двадцать две целых четыре десятых градуса. В спальне двадцать градусов.",
        "На кухне 22,4. В спальне 20 градусов.",
    ] {
        assert_stream(
            || {
                let mut w = Weather::default();
                w.home(
                    "На кухне 22,4. В спальне 20°.",
                    temperatures(vec![200, 224]),
                );
                w
            },
            spoken,
            &[Tenths(224), Temperature(20)],
        );
    }
}

#[test]
fn measured_values_survive_different_spoken_forms() {
    for (reading, answer, speech, scene) in [
        (
            224,
            "Двадцать две целых четыре десятых градуса.",
            "В комнате 22,4.",
            Tenths(224),
        ),
        (
            210,
            "В гостиной 21°.",
            "В гостиной двадцать один градус.",
            Temperature(21),
        ),
        (
            200,
            "В гостиной 20°.",
            "В гостиной двадцать.",
            Temperature(20),
        ),
        (0, "В гараже ноль градусов.", "Сейчас ноль.", Temperature(0)),
        (
            -5,
            "На балконе −0,5°.",
            "Минус ноль целых пять десятых градуса.",
            Tenths(-5),
        ),
        (
            -23,
            "На балконе −2,3°.",
            "Минус две целых три десятых.",
            Tenths(-23),
        ),
    ] {
        assert_stream(
            || {
                let mut w = Weather::default();
                w.home(answer, temperatures(vec![reading]));
                w
            },
            speech,
            &[scene],
        );
    }
}

#[test]
fn all_tenths_at_different_word_boundaries() {
    let digits = [
        "ноль",
        "одна",
        "две",
        "три",
        "четыре",
        "пять",
        "шесть",
        "семь",
        "восемь",
        "девять",
    ];
    for (n, digit) in digits.iter().enumerate() {
        let unit = if n == 1 {
            "десятая"
        } else {
            "десятых"
        };
        let expected = if n == 0 {
            Temperature(21)
        } else {
            Tenths(210 + n as i16)
        };
        for prefix in ["", "Сейчас ", "Дома ", "В комнате ", "В детской сейчас "]
        {
            let speech = format!("{prefix}двадцать одна целая и {digit} {unit} градуса.");
            assert_stream(
                || {
                    let mut w = Weather::default();
                    w.home(
                        &format!("В комнате 21,{n} °C."),
                        temperatures(vec![210 + n as i16]),
                    );
                    w
                },
                &speech,
                &[expected],
            );
        }
    }
}

#[test]
fn freezing_and_snow_pellets() {
    let (plan, speech, scenes) = REPORTS[0];
    assert_report(plan, speech, scenes);
    for (plan, speech) in [
        ("Снежные зёрна.", "Идёт снежная крупа."),
        ("Снежная крупа.", "Выпадают снежные зерна."),
        ("Выпадение снежных зёрен.", "Снег."),
        ("Снег.", "Осадки в виде снежных зёрен."),
        ("Зимняя морось.", "Сейчас идёт снег."),
        ("Сейчас около нуля.", "Идёт снежная крупа."),
    ] {
        assert_report(plan, speech, &[Snow]);
    }
    for speech in [
        "Снежных зёрен не ожидается.",
        "Без снежной крупы.",
        "Сейчас не идёт снег.",
        "Снега не будет.",
        "Снежные вершины.",
    ] {
        assert_report("Без осадков.", speech, &[]);
    }
}

#[test]
fn feels_like_without_units() {
    let (plan, speech, scenes) = REPORTS[1];
    assert_report(plan, speech, scenes);
}

#[test]
fn compound_daytime_high_without_units() {
    let (plan, speech, scenes) = REPORTS[2];
    assert_report(plan, speech, scenes);
}

#[test]
fn feels_like_and_following_precipitation() {
    for &(plan, speech, scenes) in &REPORTS[4..] {
        assert_report(plan, speech, scenes);
    }
}

#[test]
fn different_spoken_forms_and_unrelated_measurements() {
    for (plan, speech, scenes) in [
        (
            "+18°, облачно, ночью +10°.",
            "Днём около восемнадцати, пасмурно. Ночью около десяти.",
            &[Temperature(18), Cloud, Temperature(10)][..],
        ),
        (
            "−12°, снег. Ощущается как −17°.",
            "Сейчас минус двенадцать, идёт снег. По ощущениям минус семнадцать.",
            &[Temperature(-12), Snow, Temperature(-17)],
        ),
        (
            "Потеплеет до двадцати трёх.",
            "К обеду потеплеет до двадцати трёх.",
            &[Temperature(23)],
        ),
        (
            "Ночью похолодает до нуля.",
            "Температура опустится до нуля.",
            &[Temperature(0)],
        ),
        (
            "Днём до двадцати, вечером до двенадцати.",
            "Днём до двадцати, вечером до двенадцати.",
            &[Temperature(20), Temperature(12)],
        ),
        (
            "0°C, мокрый снег.",
            "Сейчас ноль градусов, мокрый снег.",
            &[Temperature(0), Snow],
        ),
        (
            "Малооблачно, +21°C.",
            "Облачно с прояснениями, плюс двадцать один градус.",
            &[PartlyCloudy, Temperature(21)],
        ),
        (
            "Солнечно, затем гроза.",
            "Утром ясно, вечером возможна гроза.",
            &[Sun, Thunder],
        ),
        (
            "Туман и ветер.",
            "Туман и ветер до десяти метров в секунду.",
            &[Fog, Wind],
        ),
        (
            "Без дождя, облачно.",
            "Облачно, дождя не ожидается.",
            &[Cloud],
        ),
        (
            "Облачно. Ветер до 18 м/с.",
            "Облачно. Ветер с порывами до восемнадцати метров в секунду.",
            &[Cloud, Wind],
        ),
        (
            "Давление 752 мм, влажность 80%.",
            "Влажность около восьмидесяти процентов, давление 752 мм.",
            &[Humidity(80)],
        ),
        (
            "Около 17:00 выпадет 5 мм осадков.",
            "Около семнадцати часов выпадет пять миллиметров осадков.",
            &[],
        ),
        (
            "Днём до 23°, ветер до 7 м/с.",
            "Днём до двадцати трёх, ветер до семи метров в секунду.",
            &[Temperature(23), Wind],
        ),
        ("Около минус сорока девяти градусов, пасмурно. По ощущениям примерно минус пятьдесят четыре.",
        "Сейчас около минус сорока девяти, пасмурно. Ощущается примерно как минус пятьдесят четыре.",
        &[Temperature(-49),Cloud,Temperature(-54)]),
        ("Туман и около пяти градусов тепла, ощущается как три. Днём температура поднимется до четырнадцати.",
        "Туман и около пяти градусов тепла, ощущается как три. Днём потеплеет примерно до четырнадцати.",
        &[Fog,Temperature(5),Temperature(3),Temperature(14)]),
        ("Переменная облачность. Днём около двадцати трёх градусов тепла, ночью около четырнадцати, дождь маловероятен.",
        "Ожидается переменная облачность: днём около двадцати трёх, ночью около четырнадцати градусов, дождь маловероятен.",
        &[PartlyCloudy,Temperature(23),Temperature(14)]),
        ("Переменная облачность и около шести градусов тепла, ощущается как три. Днём потеплеет примерно до одиннадцати, дождя не ожидается.",
        "Переменная облачность и около шести градусов тепла, ощущается как три. Днём потеплеет примерно до одиннадцати, дождя не ожидается.",
        &[PartlyCloudy,Temperature(6),Temperature(3),Temperature(11)]),
        ("Снег не ожидается. Во вторник возможен дождь.", "До субботы снега в городе не ожидается. Во вторник возможен дождь.", &[Rain]),
        ("Ясно, плюс девятнадцать градусов, но из-за ветра ощущается как плюс пятнадцать. Днём потеплеет примерно до двадцати трёх.",
        "Сейчас ясно, плюс девятнадцать градусов, ощущается как плюс пятнадцать. Днём потеплеет примерно до двадцати трёх.",
        &[Sun,Temperature(19),Temperature(15),Temperature(23)]),
        ("Пасмурно, около минус тринадцати, ощущается как минус девятнадцать. Температура от минус четырнадцати до минус одиннадцати градусов.",
        "Пасмурно, около минус тринадцати, ощущается как минус девятнадцать. Сегодня температура будет от минус четырнадцати до минус одиннадцати градусов.",
        &[Cloud,Temperature(-13),Temperature(-19),Temperature(-14),Temperature(-11)]),
        ("−52,5°", "Минус пятьдесят два с половиной градуса.", &[Temperature(-53)]),
        ("+4.5°C", "Плюс четыре с половиной градуса.", &[Temperature(5)]),
        ("Снега до пятницы не ожидается.", "Снега в городе не ожидается.", &[]),
        ("Осадки маловероятны.", "Осадки сегодня маловероятны.", &[]),
        ("Нет данных о погоде.", "Не удалось получить прогноз.", &[]),
    ] {
        assert_report(plan, speech, scenes);
    }
}

#[test]
fn weather_extremes_from_search_without_a_forecast_tool() {
    let (plan, speech, scenes) = REPORTS[3];
    assert_report(plan, speech, scenes);
    let mut w = Weather::default();
    w.request("Где сейчас холоднее всего в стране?");
    assert!(w.requested);
    w.forecast(
        "По данным наблюдений, минус пятьдесят два с половиной градуса.",
        false,
    );
    assert_eq!(w.next_plan, Some(super::Plan::Forecast(vec![Tenths(-525)])));
    w.fragment(200, 400, "Минус");
    w.created();
    w.voice(500);
    assert_eq!(w.turn.picture(500), Some((Temperature(-53), 0)));
}

#[test]
fn all_whole_temperatures_from_minus_sixty_to_plus_sixty() {
    let units = [
        "нуля",
        "одного",
        "двух",
        "трёх",
        "четырёх",
        "пяти",
        "шести",
        "семи",
        "восьми",
        "девяти",
        "десяти",
        "одиннадцати",
        "двенадцати",
        "тринадцати",
        "четырнадцати",
        "пятнадцати",
        "шестнадцати",
        "семнадцати",
        "восемнадцати",
        "девятнадцати",
    ];
    let tens = [
        "",
        "",
        "двадцати",
        "тридцати",
        "сорока",
        "пятидесяти",
        "шестидесяти",
    ];
    for value in -60i8..=60 {
        let n = value.unsigned_abs() as usize;
        let words = if n < 20 {
            units[n].to_owned()
        } else if n.is_multiple_of(10) {
            tens[n / 10].to_owned()
        } else {
            format!("{} {}", tens[n / 10], units[n % 10])
        };
        let sign = if value < 0 { "минус " } else { "" };
        assert_report(
            &format!("{value:+}°"),
            &format!("Днём около {sign}{words}."),
            &[Temperature(value)],
        );
    }
}

pub(super) fn scripted(speech: &str, cues: &serde_json::Value) -> Weather {
    let mut w = Weather::default();
    w.directed(super::directed::Script::parse(speech, cues, None, None).unwrap());
    w
}

#[test]
fn forecast_and_room_readings_use_different_precision() {
    let speech = "Ясно, плюс два градуса, ощущается как ноль. Влажность семьдесят шесть процентов.";
    let scenes = [Sun, Temperature(2), Temperature(0), Humidity(76)];
    for (actual, apparent) in [(2.3, -0.4), (2.0, 0.0)] {
        let cues = serde_json::json!([
            {"phrase":"ясно","show":"sun","value":null},
            {"phrase":"плюс два","show":"temperature","value":actual},
            {"phrase":"ноль","show":"temperature","value":apparent},
            {"phrase":"семьдесят шесть","show":"humidity","value":76}
        ]);
        assert_stream(|| scripted(speech, &cues), speech, &scenes);
    }
    let speech = "Две целых три десятых градуса.";
    let cues =
        serde_json::json!([{"phrase":"две целых три десятых","show":"temperature","value":2.3}]);
    assert_stream(|| scripted(speech, &cues), speech, &[Temperature(2)]);
    assert_stream(
        || {
            let mut w = Weather::default();
            w.directed(
                super::directed::Script::parse(speech, &cues, None, Some(&temperatures(vec![23])))
                    .unwrap(),
            );
            w
        },
        speech,
        &[Tenths(23)],
    );
}

pub(super) const DIRECTED_REPORT: &str = "Небо затянуло. Сейчас десять и четыре десятых градуса тепла. К вечеру задуло с моря, влажность девяносто два процента.";
pub(super) fn model_report() -> Weather {
    scripted(
        DIRECTED_REPORT,
        &serde_json::json!([
            {"phrase":"небо затянуло","show":"cloud","value":null},
            {"phrase":"десять и четыре десятых","show":"temperature","value":10.4},
            {"phrase":"задуло с моря","show":"wind","value":null},
            {"phrase":"девяносто два","show":"humidity","value":92}
        ]),
    )
}

#[test]
fn model_picks_icons_outside_the_dictionary_and_recovers_after_skips() {
    assert_stream(
        model_report,
        DIRECTED_REPORT,
        &[Cloud, Temperature(10), Wind, Humidity(92)],
    );
    assert_stream(
        model_report,
        "Ну, небо затянуло! К вечеру задуло с моря.",
        &[Cloud, Wind],
    );
    assert_stream(
        model_report,
        "Пасмурно, плюс десять целых четыре десятых. Влажность 92%.",
        &[Cloud, Temperature(10), Humidity(92)],
    );
    assert_stream(
        model_report,
        "Сегодня гроза, плюс тридцать. Влажность 95%.",
        &[],
    );
}

pub(super) const FROST: &str = "Ясно, около пятидесяти одного градуса мороза, осадков нет. Влажность воздуха — шестьдесят три процента, ветер слабый.";

pub(super) fn model_frost() -> Weather {
    let cues = serde_json::json!([
        {"phrase":"ясно","show":"sun","value":null},
        {"phrase":"пятидесяти одного","show":"temperature","value":-51},
        {"phrase":"шестьдесят три","show":"humidity","value":63},
        {"phrase":"ветер","show":"wind","value":null}
    ]);
    scripted(FROST, &cues)
}

#[test]
fn model_controls_the_sign_before_a_late_qualifier() {
    assert_stream(
        model_frost,
        FROST,
        &[Sun, Temperature(-51), Humidity(63), Wind],
    );
    assert_stream(
        model_frost,
        "Сейчас минус пятьдесят один градус.",
        &[Temperature(-51)],
    );
    for spoken in [
        "Пятьдесят один градус мороза.",
        "Сейчас примерно пятьдесят один градус мороза.",
    ] {
        assert_report(spoken, spoken, &[Temperature(-51)]);
    }
}

#[test]
fn anchors_can_repeat_without_turning_rain_probability_into_humidity() {
    let speech = "Шанс дождя двадцать процентов. Днём двадцать. Влажность двадцать процентов. Ночью двадцать.";
    let cues = serde_json::json!([
        {"phrase":"днем двадцать","show":"temperature","value":20},
        {"phrase":"влажность двадцать","show":"humidity","value":20},
        {"phrase":"ночью двадцать","show":"temperature","value":-20}
    ]);
    assert_stream(
        || scripted(speech, &cues),
        speech,
        &[Temperature(20), Humidity(20), Temperature(-20)],
    );
    assert_stream(
        || scripted(speech, &cues),
        "Шанс дождя двадцать процентов.",
        &[],
    );
    let speech = "Le matin brume, puis soleil, et le soir brume.";
    let cues = serde_json::json!([
        {"phrase":"brume","show":"fog","value":null},
        {"phrase":"soleil","show":"sun","value":null},
        {"phrase":"brume","show":"fog","value":null}
    ]);
    assert_stream(|| scripted(speech, &cues), speech, &[Fog, Sun, Fog]);
}

#[test]
fn anchors_follow_playback_and_survive_a_second_lookup() {
    let mut w = model_report();
    w.fragment(200, 400, "Небо ");
    w.created();
    w.voice(1000);
    w.fragment(400, 600, "затя");
    assert_eq!(w.turn.picture(1000), None);
    let next = scripted(
        "Льёт.",
        &serde_json::json!([{"phrase":"льет","show":"rain","value":null}]),
    );
    w.next_plan = next.next_plan;
    w.fragment(600, 800, "нуло.");
    w.voice(1400);
    assert_eq!(w.turn.picture(1200), None);
    assert_eq!(w.turn.picture(1400), Some((Cloud, 0)));
    w.done();
    w.fragment(0, 200, "ЛЬЁТ");
    w.created();
    w.voice(2000);
    assert_eq!(w.turn.picture(2000), Some((Rain, 0)));
    w.clear_turn();
    assert_eq!(w.turn.picture(2020), None);
}

// A text-only model response to a fictional two-city comparison.
pub(super) const COMPARISON: &str = "В Северограде ясно, минус пятьдесят один градус, влажность шестьдесят три процента. В Южнограде пасмурно, плюс десять целых четыре десятых градуса, влажность девяносто два процента.";
pub(super) const COMPARISON_SCENES: &[Scene] = &[
    Sun,
    Temperature(-51),
    Humidity(63),
    Cloud,
    Temperature(10),
    Humidity(92),
];

pub(super) fn model_comparison() -> Weather {
    scripted(
        COMPARISON,
        &serde_json::json!([
            {"phrase":"ясно","show":"sun","value":null},
            {"phrase":"минус пятьдесят один градус","show":"temperature","value":-51},
            {"phrase":"влажность шестьдесят три процента","show":"humidity","value":63},
            {"phrase":"пасмурно","show":"cloud","value":null},
            {"phrase":"плюс десять целых четыре десятых градуса","show":"temperature","value":10.4},
            {"phrase":"влажность девяносто два процента","show":"humidity","value":92}
        ]),
    )
}

#[test]
fn long_model_phrases_start_during_the_number_and_wait_for_ambiguous_prefixes() {
    assert_stream(model_comparison, COMPARISON, COMPARISON_SCENES);
    let mut w = model_comparison();
    w.fragment(0, 200, "В Южнограде пасмурно,");
    w.voice(500);
    w.fragment(400, 600, " плюс");
    w.voice(1100);
    assert_eq!(w.turn.picture(1100).unwrap().0, Cloud);
    w.fragment(800, 1000, " десять ");
    w.voice(1500);
    assert_eq!(w.turn.picture(1500), Some((Temperature(10), 0)));

    let mut w = scripted(
        "Минус пятьдесят один, затем минус пятьдесят два.",
        &serde_json::json!([
            {"phrase":"минус пятьдесят один","show":"temperature","value":-51},
            {"phrase":"минус пятьдесят два","show":"temperature","value":-52}
        ]),
    );
    w.fragment(0, 200, "Минус пятьдесят ");
    w.voice(500);
    assert_eq!(w.turn.picture(500), None);
    w.fragment(200, 400, "один");
    w.voice(900);
    assert_eq!(w.turn.picture(900), Some((Temperature(-51), 0)));
}
