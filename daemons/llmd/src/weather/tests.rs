use super::{text, Scene::*, Weather};

// One synthetic GPT-Live response. Positions in decoded 20 ms packets, with
// (receive position, transcript start, fragment) and voiced intervals in ms.
// This fixture needs no credentials, recordings or network connection.
const EVENTS: &[(u64, u64, &str)] = &[
    (1160, 200, "Сейчас"),
    (1500, 600, " плюс"),
    (1900, 1000, " вос"),
    (2640, 1400, "емь"),
    (2640, 1600, ". Об"),
    (2940, 2000, "ла"),
    (3100, 2200, "чно"),
    (3540, 2600, "."),
    (3780, 2800, " В"),
    (3880, 3000, "ечером"),
    (4340, 3400, " дожд"),
    (4480, 3600, "ь"),
    (4920, 4000, "."),
    (5300, 4400, " А завтра"),
    (5740, 4800, " ясно"),
    (6280, 5400, "."),
];
const VOICED: &[(u64, u64)] = &[
    (1260, 1440),
    (1480, 1860),
    (1940, 2240),
    (2260, 2840),
    (3200, 3580),
    (3620, 3720),
    (3760, 3940),
    (4100, 4300),
    (4340, 5100),
    (5160, 5180),
    (5620, 5940),
    (6020, 6500),
    (6520, 6700),
];

fn replay(mut tick: impl FnMut(&mut Weather, u64)) {
    let mut w = Weather::default();
    w.request("Какая погода?");
    w.forecast(
        "Сейчас +8 °C. Облачно. Вечером дождь. А завтра ясно.",
        false,
    );
    for now in (0..7800).step_by(20) {
        for &(received, start, part) in EVENTS {
            if now == received {
                w.fragment(start, start + 200, part);
                if received == EVENTS[0].0 {
                    w.created(); // the first fragment precedes turn.created
                }
            }
        }
        if VOICED.iter().any(|&(a, b)| a <= now && now < b) {
            w.voice(now);
        }
        tick(&mut w, now);
    }
}

#[test]
fn cues_follow_buffered_speech_and_clear_before_late_turn_done() {
    let mut changes = vec![];
    let mut previous = None;
    replay(|w, queued| {
        let played = queued.saturating_sub(180);
        let scene = w.turn.picture(played).map(|p| p.0);
        if scene != previous {
            changes.push((played, scene));
            previous = scene;
        }
    });
    assert_eq!(
        changes,
        [
            (1940, Some(Temperature(8))),
            (3200, Some(Cloud)),
            (4660, Some(Rain)),
            (6060, Some(Sun)),
            (7280, None)
        ]
    );
}

#[test]
fn only_spoken_forecasts_get_pictures() {
    for question in [
        "Включи песню Дождь",
        "Включи шум дождя",
        "Кто пел это?",
        "Всё ясно?",
    ] {
        let mut w = Weather::default();
        w.request(question);
        w.forecast("Ясно, включаю Дождь.", false);
        w.fragment(200, 400, "Ясно, включаю Дождь.");
        w.voice(1000);
        assert_eq!(w.turn.picture(1000), None);
    }
    let mut w = Weather::default();
    w.request("А завтра?");
    w.forecast("Завтра минус три градуса, снег.", false);
    w.voice(1000);
    assert_eq!(w.turn.picture(1000), None);
    w.fragment(100, 300, "Снег");
    // The first voiced packet already arrived. Use its position.
    assert_eq!(w.turn.picture(1000), Some((Snow, 0)));
    w.voice(1020);
    assert_eq!(w.turn.picture(1020), Some((Snow, 20)));
}

#[test]
fn preamble_stale_events_and_negated_conditions() {
    let mut w = Weather::default();
    w.request("Брать ли зонт?");
    w.created();
    w.fragment(20, 220, "Сейчас посмотрю");
    w.voice(1000);
    w.done();
    w.forecast("Облачно, без дождя. Снега не будет.", false);
    w.fragment(60, 260, "Об");
    w.created();
    w.fragment(60, 260, "Об"); // duplicate
    w.fragment(30, 230, "не"); // out of order
    w.fragment(260, 460, "лачно,");
    w.voice(7000);
    assert_eq!(w.turn.picture(7000), Some((Cloud, 0)));
    w.fragment(460, 660, " дождя");
    w.voice(7600);
    w.fragment(660, 860, " не будет.");
    w.voice(7800);
    assert_eq!(w.turn.picture(7800), Some((Cloud, 800)));
    w.done();
    w.fragment(0, 200, "Облачно");
    w.created();
    w.voice(9000);
    assert_eq!(w.turn.picture(9000), Some((Cloud, 0)));
    // A very late mark must not fire in an unrelated part of the sentence.
    w.fragment(200, 400, " облачно");
    w.voice(12000);
    assert_eq!(w.turn.picture(12000), Some((Cloud, 3000)));
    w.voice(13500);
    assert_eq!(w.turn.picture(13500), None);
}

#[test]
fn final_fragment_can_trail_the_last_voiced_packet() {
    let mut w = Weather::default();
    w.forecast("Ощущается как семь градусов.", true);
    w.fragment(200, 400, "Ощущается примерно как");
    w.created();
    w.voice(1000);
    w.fragment(800, 1000, " се");
    w.voice(2000);
    assert_eq!(w.turn.picture(1900), None);
    w.fragment(1000, 1200, "мь");
    assert_eq!(w.turn.picture(1980), None);
    assert_eq!(w.turn.picture(2020), Some((Temperature(7), 20)));
    assert_eq!(w.turn.picture(2600), None);
}

#[test]
fn location_correction_and_second_lookup_during_playback() {
    let mut w = Weather::default();
    // The correction is a new user turn, without the original weather query.
    w.request("В другом городе");
    w.forecast(
        "Завтра облачно, без дождя. Днём около восемнадцати градусов, ночью около десяти.",
        false,
    );
    w.fragment(200, 400, "Завтра");
    w.created();
    w.voice(1000);
    w.fragment(600, 800, " обла");
    w.fragment(800, 1000, "чно, без дождя.");
    w.voice(1600);
    assert_eq!(w.turn.picture(1600), Some((Cloud, 0)));
    w.fragment(1200, 1400, " Днём около восем");
    // A second delegation returns in the middle of a word in the first answer.
    w.forecast("Вечером дождь.", false);
    w.voice(2100);
    assert_eq!(w.turn.picture(2100), Some((Cloud, 500)));
    w.fragment(1600, 1800, "надцати градусов,");
    w.voice(2600);
    assert_eq!(w.turn.picture(2600), Some((Temperature(18), 0)));
    w.fragment(2200, 2400, " ночью около деся");
    w.fragment(2600, 2800, "ти.");
    w.voice(3600);
    assert_eq!(w.turn.picture(3600), Some((Temperature(10), 0)));
    w.done();
    w.fragment(0, 200, "Дождь");
    w.created();
    w.voice(5000);
    assert_eq!(w.turn.picture(5000), Some((Rain, 0)));
}

#[test]
fn reads_forecasts_and_avoids_unrelated_numbers() {
    let scenes = |s: &str| {
        let mut words = text::Words::default();
        words.append(s, 0);
        words
            .scenes(None, false)
            .map(|(_, s)| s)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        scenes("В 12:30 +18°C, ощущается как −2°. Ноль градусов."),
        [Temperature(18), Temperature(-2), Temperature(0)]
    );
    assert_eq!(
        scenes("Плюс двадцать три градуса. Минус пять. Восемь градусов мороза."),
        [Temperature(23), Temperature(-5), Temperature(-8)]
    );
    assert_eq!(
        scenes("Юго-западный ветер 8 м/с, влажность 60%, 755 мм."),
        [Wind, Humidity(60)]
    );
    assert_eq!(
        scenes("От пяти градусов ночью до двадцати трёх днём. Ветер до десяти метров в секунду."),
        [Temperature(5), Temperature(23), Wind]
    );
    assert!(scenes("Днём около десяти часов, ночью до пяти процентов.").is_empty());
    assert_eq!(
        scenes("Переменная облачность, облачно с прояснениями."),
        [PartlyCloudy, PartlyCloudy]
    );
    assert_eq!(
        scenes("Туман, затем гроза со снегом. К вечеру солнечно."),
        [Fog, Thunder, Snow, Sun]
    );
    assert_eq!(
        scenes("(2026-12-24) ясно, 12…24 °C"),
        [Sun, Temperature(24)]
    );
    assert_eq!(scenes("В 14:00 -3 °C, 20%."), [Temperature(-3)]);
    assert!(scenes("14:00-16:00.").is_empty());
    assert!(scenes("Без сильного дождя, снега не будет, нет тумана.").is_empty());
    assert!(scenes("Без дождя и снега. Дождя и снега не ожидается.").is_empty());
    assert_eq!(scenes("Не жарко и возможны грозы."), [Thunder]);
}

#[test]
fn split_numbers_never_flash_a_partial_value() {
    let mut words = text::Words::default();
    words.append("Плюс двадцать", 100);
    assert!(words.scenes(None, false).next().is_none());
    words.append(" тр", 300);
    assert!(words.scenes(None, false).next().is_none());
    words.append("и, вечером +1", 500);
    words.append("2.", 700);
    assert_eq!(
        words.scenes(None, false).collect::<Vec<_>>(),
        [(100, Temperature(23)), (500, Temperature(12))]
    );
    let mut w = Weather::default();
    w.request("Какая погода?");
    w.forecast("Минус двадцать", false);
    w.fragment(40, 240, "Минус");
    w.voice(2000);
    assert_eq!(w.turn.picture(2000), Some((Temperature(-20), 0)));
}

// Opt-in end-to-end display test against an idle ls-maind, including its
// actual compositor. No microphone, speaker or live session is opened.
#[test]
#[ignore = "shows a silent forecast on the ls-maind screen in LS_RUN_DIR"]
fn replay_on_maind() {
    use ls_ipc::{services, socket_path, Client};
    use serde_json::Value;
    use std::time::{Duration, Instant};
    let client = Client::connect(socket_path(services::MAIND), |_| {}, || {}).unwrap();
    let read = |method| {
        client
            .call(method, Value::Null, Duration::from_secs(1))
            .unwrap()
    };
    let check = |expected| {
        let v = read("display.get");
        if let Some((scene, phase)) = expected {
            assert_eq!(v["owner"]["app"], "llmd.weather");
            assert_eq!(v["ascii"], super::screen::frame(scene, phase).to_ascii());
            println!("display.get confirmed {scene:?} frame {phase}");
        } else {
            assert_eq!(v["owner"]["kind"], "clock");
            println!("display.get confirmed clock");
        }
    };
    assert_eq!(read("dnd.get")["on"], false);
    check(None);
    let start = Instant::now();
    replay(|w, now| {
        std::thread::sleep(Duration::from_millis(now).saturating_sub(start.elapsed()));
        w.render(now);
        match now {
            2240 => check(Some((Temperature(8), 0))),
            3500 => check(Some((Cloud, 0))),
            3740 => check(Some((Cloud, 1))),
            5040 => check(Some((Rain, 1))),
            5280 => check(Some((Rain, 3))),
            6360 => check(Some((Sun, 0))),
            7480 => check(None),
            _ => {}
        }
    });
    let mut w = Weather::default();
    w.request("В другом городе");
    w.forecast(
        "Облачно, без дождя. Днём около восемнадцати градусов, ночью около десяти.",
        true,
    );
    w.fragment(200, 400, "Облачно, без дождя.");
    w.created();
    w.voice(100);
    w.render(100);
    std::thread::sleep(Duration::from_millis(150));
    check(Some((Cloud, 0)));
    w.fragment(600, 800, " Днём около восем");
    w.forecast("Позже дождь.", true);
    w.fragment(800, 1000, "надцати градусов,");
    w.voice(700);
    w.render(700);
    let mut intermediate = std::collections::HashSet::new();
    let before = super::screen::frame(Cloud, 0).to_ascii();
    let after = super::screen::frame(Temperature(18), 0).to_ascii();
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(20));
        let v = read("display.get");
        let pixels = v["ascii"].as_str().unwrap();
        if pixels != before && pixels != after && pixels.contains('#') {
            intermediate.insert(pixels.to_owned());
        }
    }
    assert!(intermediate.len() >= 3);
    println!(
        "display.get confirmed {} intermediate frames",
        intermediate.len()
    );
    check(Some((Temperature(18), 0)));
    w.fragment(1200, 1400, " ночью около десяти.");
    w.voice(1300);
    w.render(1300);
    std::thread::sleep(Duration::from_millis(300));
    check(Some((Temperature(10), 0)));
    drop(w); // interrupted before the next audio packet
    std::thread::sleep(Duration::from_millis(150));
    check(None);
    // Replay the shared scenarios through the real display connection.
    // Advance the virtual audio clock between changes, then allow maind to
    // compose the first frame of each new scene before checking its pixels.
    use super::scenarios::{
        model_comparison, model_frost, model_report, rooms, stream, AIR_PLAN, AIR_SPOKEN,
        COMPARISON, COMPARISON_SCENES, DIRECTED_REPORT, FROST, REPORTS, ROOMS_PLAN, ROOMS_SPOKEN,
    };
    let forecasts = REPORTS.iter().map(|&(plan, spoken, expected)| {
        let mut w = Weather::default();
        w.forecast(plan, true);
        (w, spoken, expected)
    });
    let indoor = (
        rooms(ROOMS_PLAN),
        ROOMS_SPOKEN,
        &[Tenths(224), Tenths(205)][..],
    );
    let combined = (
        rooms(AIR_PLAN),
        AIR_SPOKEN,
        &[Tenths(224), Humidity(45), Humidity(53)][..],
    );
    let directed = (
        model_report(),
        DIRECTED_REPORT,
        &[Cloud, Temperature(10), Wind, Humidity(92)][..],
    );
    let frost = (
        model_frost(),
        FROST,
        &[Sun, Temperature(-51), Humidity(63), Wind][..],
    );
    let comparison = (model_comparison(), COMPARISON, COMPARISON_SCENES);
    for (w, spoken, expected) in forecasts.chain([indoor, combined, directed, frost, comparison]) {
        let mut seen = Vec::new();
        let mut previous = None;
        let mut snow_animated = false;
        stream(w, spoken, 4, 320, |w, played| {
            std::thread::sleep(Duration::from_millis(5));
            w.render(played);
            let current = w.turn.visible.map(|(_, scene)| scene);
            if current != previous {
                if let Some(scene) = current {
                    seen.push(scene);
                }
                std::thread::sleep(Duration::from_millis(350));
                check(current.map(|scene| (scene, 0)));
                previous = current;
            }
            if let Some((at, Snow)) = w.turn.visible {
                if played == at + 320 {
                    std::thread::sleep(Duration::from_millis(100));
                    check(Some((Snow, 1)));
                    snow_animated = true;
                }
            }
        });
        assert_eq!(seen, expected);
        assert_eq!(snow_animated, expected.contains(&Snow));
    }
}
