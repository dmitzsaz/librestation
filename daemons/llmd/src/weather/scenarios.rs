//! Forecast and actual spoken text can differ. These are synthetic splits,
//! not recordings. Assert the sequence a listener sees, including the last word.
use super::{Scene, Scene::*, Weather};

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
        &[Tenths(-525)],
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
];

/// Deliver each fragment with a small network delay, estimate audio as 200 ms
/// per fragment and leave 160 ms in the player. Never feed an oracle transcript.
pub(super) fn stream(
    forecast: &str,
    spoken: &str,
    width: usize,
    delay: u64,
    mut tick: impl FnMut(&mut Weather, u64),
) {
    let mut w = Weather::default();
    w.forecast(forecast, true);
    let chars: Vec<_> = spoken.chars().collect();
    let mut parts = chars.chunks(width);
    let end = parts.len() as u64 * 200 + 400;
    for now in (0..end + 1100).step_by(20) {
        if now >= delay && (now - delay) % 200 == 0 {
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
    for width in [3, 5, 7] {
        for delay in [80, 320] {
            for spoken in [spoken, spoken.trim_end_matches('.')] {
                let mut seen = Vec::new();
                let mut last = None;
                stream(forecast, spoken, width, delay, |w, played| {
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

#[test]
fn freezing_and_snow_pellets() {
    let (plan, speech, scenes) = REPORTS[0];
    assert_report(plan, speech, scenes);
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
            &[],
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
        ("−52,5°", "Минус пятьдесят два с половиной градуса.", &[Tenths(-525)]),
        ("+4.5°C", "Плюс четыре с половиной градуса.", &[Tenths(45)]),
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
    assert_eq!(w.next_plan.as_deref(), Some(scenes));
    w.fragment(200, 400, "Минус");
    w.created();
    w.voice(500);
    assert_eq!(w.turn.picture(500), Some((Tenths(-525), 0)));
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
        } else if n % 10 == 0 {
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
