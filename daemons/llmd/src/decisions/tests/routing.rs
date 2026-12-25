//! The way of a request through the worker: context, time limits, the log.
use super::*;
use std::task::Poll;

fn no_calls() -> DeviceCall {
    Arc::new(|_, method, _| panic!("unexpected {method}"))
}

fn heard(text: &str) -> Heard {
    Heard {
        text: text.into(),
        ..Default::default()
    }
}

/// A classifier that has these commands ready, whatever the words are.
fn router(device: DeviceCall, commands: fn() -> Vec<(Target, Intent)>) -> Router {
    Router {
        device,
        classify: Arc::new(move |_, _| Ok(Selection::Commands(commands()))),
    }
}

fn finish(pending: &Pending) -> Outcome {
    pending.result.recv_timeout(Duration::from_secs(2)).unwrap()
}

#[test]
fn private_text_never_reaches_the_model() {
    let router = Router {
        device: no_calls(),
        classify: Arc::new(|text, _| {
            assert_eq!(text, "Какая погода?");
            Err("other")
        }),
    };
    for private in [
        "Пароль secret",
        "agent_answer Погода",
        "https://example.test",
        "токен доступа",
        "PIN 123456",
        "timer_start",
        "...",
    ] {
        assert!(router.start("a", heard(private)).is_none(), "{private}");
        // Nor as the transcript of a harmless request.
        let spoken = Heard {
            spoken: Some(private.into()),
            ..heard("Какая погода?")
        };
        let outcome = finish(&router.start("a", spoken).unwrap());
        assert_eq!(outcome.err(), Some("other"));
    }
}

#[test]
fn the_model_sees_the_transcript_and_the_earlier_exchange() {
    let turn = |user, text: &str| crate::thinker::Turn {
        user,
        text: text.into(),
    };
    let mut history = std::collections::VecDeque::from([
        turn(true, "Открови выключи"),
        turn(false, "Выключаю."),
        turn(false, "Что именно выключить?"),
    ]);
    let asked = Earlier::last(&history).unwrap();
    assert!(asked.question());
    assert_eq!(asked.user, "Открови выключи");
    // The transcript of the new request can be there already.
    history.push_back(turn(true, "Музыку"));
    assert_eq!(Earlier::last(&history).as_ref(), Some(&asked));
    // Another reply closes the question.
    history.push_back(turn(false, "Останавливаю музыку."));
    assert!(!Earlier::last(&history).unwrap().question());

    let (tx, seen) = mpsc::channel();
    let router = Router {
        device: no_calls(),
        classify: Arc::new(move |text, ask| {
            let Ask::Open(open) = ask else { panic!() };
            tx.send((text.to_owned(), open.earlier.clone(), open.ringing))
                .unwrap();
            Err("other")
        }),
    };
    for (spoken, input) in [
        ("Музыку, ну", natural::paired("Музыку", "Музыку, ну")),
        // The same words again would only confuse it.
        ("Музыку.", "Музыку".to_owned()),
    ] {
        let request = Heard {
            spoken: Some(spoken.into()),
            earlier: Some(asked.clone()),
            ringing: Some("timer"),
            ..heard("Музыку")
        };
        finish(&router.start("a", request).unwrap()).err().unwrap();
        assert_eq!(
            seen.try_recv().unwrap(),
            (input, Some(asked.clone()), Some("timer"))
        );
    }
}

#[test]
fn a_follow_up_inherits_the_forecast_before_it() {
    use forecast::{Period, Request};
    let router = Router::scripted(no_calls(), |_| &[("source", "weather")]);
    let request = Heard {
        previous: Some(Request::new(Some("Париж".into()), Period::Tomorrow)),
        ..heard("Будет дождь?")
    };
    let command = finish(&router.start("a", request).unwrap()).ok().unwrap();
    let request = command.forecast().unwrap();
    assert_eq!(request.period, Period::Tomorrow);
    assert_eq!(request.city.as_deref(), Some("Париж"));
    assert!(command.key().is_none());
}

#[test]
fn operations_are_prepared_together_and_wait_for_the_running_one() {
    let (tx, calls) = mpsc::channel();
    let device: DeviceCall = Arc::new(move |_, method, params| {
        tx.send(method.to_owned()).unwrap();
        Ok(match method {
            "volume.get" => json!({"level":30}),
            "ambient.set" => json!({"on":false,"output":"device"}),
            _ => params,
        })
    });
    let both = router(device.clone(), || {
        vec![(Target::Plain, StripOff), (Target::LevelBy(-10), VolumeSet)]
    });
    let busy = Heard {
        busy: true,
        ..heard("Гаси и потише")
    };
    assert_eq!(finish(&both.start("a", busy).unwrap()).err(), Some(BUSY));
    // One of them needs an answer first: nothing may run until then.
    let unclear = router(device, || {
        vec![(Target::Plain, StripOff), (Target::Device(None), DeviceOff)]
    });
    let ask = finish(&unclear.start("a", heard("Гаси и лампу")).unwrap());
    assert_eq!(ask.ok().unwrap().action.outcome(), "clarify_device");
    let pending = both.start("a", heard("Гаси и потише")).unwrap();
    let outcome = finish(&pending);
    assert_eq!(
        pending.summary(&outcome)["intents"],
        json!(["strip_off", "volume_set"])
    );
    let command = outcome.ok().unwrap();
    assert!(command.key().is_some());
    assert!(calls.try_iter().all(|method| method == "volume.get"));
    let crate::Answer::Speak(said) = command.run() else {
        panic!()
    };
    assert_eq!(said, "Подсветка выключена. Громкость 20%.");
    let written: Vec<_> = calls.try_iter().collect();
    assert_eq!(written, ["ambient.set", "volume.set"]);
}

#[test]
fn a_second_half_that_needs_the_first_one_goes_to_the_thinker() {
    let step = || lighting::Setting::Room(lights::Room::Here, json!({"brightness_step":25}));
    let plain = |second| (Target::Plain, second);
    for (first, then, waits) in [
        (Next, plain(Like), true),
        (LightsOn, (Target::Lighting(step()), AdjustLights), true),
        (VolumeSet, (Target::LevelBy(10), VolumeSet), true),
        (LightsOff, plain(Stop), false),
        (Play, (Target::LevelBy(10), VolumeSet), false),
        (Like, plain(Next), false),
    ] {
        assert_eq!(depends(first, &then.0, then.1), waits, "{first:?} {then:?}");
    }
    let router = router(no_calls(), || {
        vec![(Target::Plain, Next), (Target::Plain, Like)]
    });
    let outcome = finish(&router.start("a", heard("Дальше и лайк")).unwrap());
    assert_eq!(outcome.err(), Some("needs_order"));
}

#[test]
fn a_question_is_answered_even_while_a_command_runs() {
    let device: DeviceCall = Arc::new(|_, _, _| Ok(json!({"level":30,"muted":false})));
    let router = router(device, || {
        vec![(Target::Answer(lights::Room::Here, None), Volume)]
    });
    let busy = Heard {
        busy: true,
        ..heard("Какая громкость?")
    };
    let command = finish(&router.start("a", busy).unwrap()).ok().unwrap();
    assert!(command.is_fact() && command.key().is_none());
}

#[test]
fn a_late_or_failed_classification_changes_nothing() {
    let strip = router(no_calls(), || vec![(Target::Plain, StripOff)]);
    let pending = strip
        .start("private-id", heard("Погаси подсветку"))
        .unwrap();
    let Poll::Ready(late) = pending.poll(pending.start + BUDGET) else {
        panic!("still pending after the deadline")
    };
    let record = pending.summary(&late);
    assert_eq!(
        (&record["route"], &record["reason"]),
        (&json!("unavailable"), &json!("timeout"))
    );
    // The log has neither the words nor the id.
    let record = record.to_string();
    assert!(!record.contains("private-id") && !record.contains("Погаси"));
    // A command that comes after the deadline is only a proposal.
    assert!(finish(&pending).is_ok());

    for (reason, route) in [
        ("network_timeout", "unavailable"),
        ("network_error", "unavailable"),
        ("other", "thinker"),
    ] {
        let router = Router {
            device: no_calls(),
            classify: Arc::new(move |_, _| Err(reason)),
        };
        let pending = router.start("a", heard("Погаси подсветку")).unwrap();
        assert_eq!(pending.summary(&finish(&pending))["route"], route);
    }
}

#[test]
fn unknown_music_is_told_from_a_lost_connection() {
    let device: DeviceCall = Arc::new(|_, method, _| {
        Ok(match method {
            "media.status" => json!({"players":[],"active":null}),
            "music.providers" => json!({"default":"p","providers":[
                {"available":true,"name":"p","features":["play","search"]}]}),
            _ => json!({"tracks":{"items":[{"kind":"track","title":"Air","ref":"p:track:7"}]}}),
        })
    });
    for (picked, reason) in [
        (Ok(None), UNKNOWN_MUSIC),
        (Err("network_error"), "network_error"),
    ] {
        let router = Router {
            device: device.clone(),
            classify: Arc::new(move |_, ask| match ask {
                Ask::Named(..) => picked.map(Selection::Named),
                Ask::Open(_) => {
                    let title = music::Title::new(NamedPlay, "track", "Эйр".into(), None, None);
                    let request = music::Request::Title(title);
                    Ok(Selection::Commands(vec![(
                        Target::Playback(request),
                        NamedPlay,
                    )]))
                }
            }),
        };
        let outcome = finish(&router.start("a", heard("Включи Эйр")).unwrap());
        assert_eq!(outcome.err(), Some(reason));
    }
}
