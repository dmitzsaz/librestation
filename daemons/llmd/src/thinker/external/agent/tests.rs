use super::*;
use crate::assistant::{Input, State};
use crate::session::{Channel, LiveSession, LoopbackFactory, SessionEvent};
use crate::{Config, Daemon, Msg};
use ls_ipc::{Link, Server};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

fn fixture() -> (Client, Sender<Update>, Receiver<Command>) {
    let (commands, rx) = mpsc::channel();
    let (tx, updates) = mpsc::channel();
    let mut c = Client::new(commands, updates);
    tx.send(Update::Online(Weak::new())).unwrap();
    c.poll(Instant::now());
    (c, tx, rx)
}

fn send(tx: &Sender<Update>, event: Value) {
    tx.send(Update::Event(serde_json::from_value(event).unwrap()))
        .unwrap();
}

fn frame(rx: &Receiver<Command>) -> Value {
    let Command::Send(weak) = rx.try_recv().unwrap() else {
        panic!("expected request")
    };
    let frame = weak.upgrade().unwrap();
    assert!(frame.claim_remote());
    serde_json::from_str(&frame.json).unwrap()
}

fn tool_call(rid: &Value, id: &str, name: &str, args: Value) -> Update {
    Update::Call(
        serde_json::from_value(json!({
            "type":"tool_call","request_id":rid,"call_id":id,"name":name,"arguments":args
        }))
        .unwrap(),
    )
}

fn result(c: &mut Client, rx: &Receiver<Command>) -> Value {
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(c.poll(Instant::now()).is_empty());
        if let Ok(command) = rx.try_recv() {
            let Command::ToolResult {
                catalog,
                frame,
                json,
                ..
            } = command
            else {
                panic!("expected tool_result")
            };
            assert!(catalog.ptr_eq(&c.catalog));
            assert!(frame.upgrade().unwrap().live());
            return serde_json::from_str(&json).unwrap();
        }
        assert!(Instant::now() < end, "tool result timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The ids of the calls that the station has refused to run.
fn refused(rx: &Receiver<Command>) -> Vec<String> {
    rx.try_iter()
        .map(|command| {
            let Command::Receipt(receipt) = command else {
                panic!("expected a refusal")
            };
            let v: Value = serde_json::from_str(&receipt.json).unwrap();
            assert!(v["error"].as_str().unwrap().contains("Nothing was done"));
            v["call_id"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn offer(tx: &Sender<Update>, device: crate::thinker::DeviceCall) -> Arc<station::Catalog> {
    let catalog = Arc::new(station::Catalog::new(device, true));
    tx.send(Update::Online(Arc::downgrade(&catalog))).unwrap();
    catalog
}

fn online(
    c: &mut Client,
    tx: &Sender<Update>,
    device: crate::thinker::DeviceCall,
) -> Arc<station::Catalog> {
    let catalog = offer(tx, device);
    c.poll(Instant::now());
    assert_eq!(c.status()["station_tools"], catalog.len());
    catalog
}

#[test]
fn legacy_routing_never_guesses_intent_from_words_or_typed_input() {
    for (id, text) in [
        (Some("d"), "Включи лампу и напомни через час"),
        (Some("d"), "Play the next song"),
        (None, "station volume_get"),
        (None, "agent_answer yes"),
    ] {
        let (mut client, _tx, rx) = fixture();
        assert!(client
            .dispatch(1, id.map(str::to_string), text, Default::default())
            .is_none());
        assert_eq!(frame(&rx)["text"], text);
    }
    let (mut client, _tx, rx) = fixture();
    let reply = client
        .dispatch(
            1,
            Some("d".into()),
            "station Baja el volumen",
            Default::default(),
        )
        .unwrap();
    assert!(matches!(reply.action, Action::Local {text, ..} if text == "Baja el volumen"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn outage_transfers_only_unsent_work_and_never_replays_a_clarification_locally() {
    for sent in [true, false] {
        let (mut client, tx, rx) = fixture();
        let _catalog = online(&mut client, &tx, Arc::new(|_, _, _| unreachable!()));
        let ask = |c: &mut Client, text: &str| {
            c.dispatch(1, Some("voice".into()), text, Default::default())
        };
        assert!(ask(&mut client, "Set an alarm").is_none());
        let Command::Send(queued) = rx.try_recv().unwrap() else {
            panic!()
        };
        let request = queued.upgrade().unwrap();
        if sent {
            assert!(request.claim_remote())
        }
        tx.send(Update::Offline("down".into())).unwrap();
        let replies = client.poll(Instant::now());
        assert_eq!(client.status()["active_backend"], "codex");
        if sent {
            assert!(replies.is_empty());
        } else {
            assert!(
                matches!(&replies[0].action, Action::Local {text,..} if text == "Set an alarm")
            );
            assert!(!request.claim_remote());
        }
        assert!(matches!(
            ask(&mut client, "agent_answer отменить").unwrap().action,
            Action::Done(Answer::Speak(_))
        ));
        assert!(
            matches!(ask(&mut client, "weather").unwrap().action, Action::Local {text,..} if text == "weather")
        );
        tx.send(Update::Online(Weak::new())).unwrap();
        client.poll(Instant::now());
        assert_eq!(client.status()["active_backend"], "agent");
        if sent {
            let retry = frame(&rx);
            assert_eq!(
                retry["request_id"],
                serde_json::from_str::<Value>(&request.json).unwrap()["request_id"]
            );
            assert!(retry.get("station_tools").is_none());
            send(
                &tx,
                json!({"type":"error","code":"busy","request_id":retry["request_id"]}),
            );
            assert!(matches!(
                client.poll(Instant::now())[0].action,
                Action::Done(Answer::Speak(_))
            ));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn station_tools_require_an_accepted_live_voice_request_on_this_socket() {
    let (mut c, tx, rx) = fixture();
    let (used, calls) = mpsc::channel();
    let catalog = online(
        &mut c,
        &tx,
        Arc::new(move |_, method, _| {
            used.send(method.to_owned()).unwrap();
            Ok(json!({"level":15}))
        }),
    );
    assert_eq!(c.voice(), TOOLS_VOICE);
    let now = Instant::now();
    for mode in [
        "typed",
        "duplicate",
        "cancel",
        "timeout",
        "disconnect",
        "completed",
        "ok",
    ] {
        let cancelled = Arc::new(AtomicBool::new(false));
        let id = (mode != "typed").then(|| "v".to_string());
        c.submit(1, id, "Station: Громкость", cancelled.clone())
            .unwrap();
        let request = frame(&rx);
        let rid = &request["request_id"];
        if mode == "typed" {
            assert!(request.get("station_tools").is_none());
            assert_eq!(request["text"], "Station: Громкость");
        } else {
            assert_eq!(request["station_tools"], true);
            assert_eq!(request["text"], "Громкость");
        }
        let [early, other, bad, last] =
            ["early", "other", "bad id", "call"].map(|id| format!("{id}-{mode}"));
        let call = || tool_call(rid, &last, "volume_get", json!({}));
        tx.send(tool_call(rid, &early, "volume_set", json!({"level":10})))
            .unwrap();
        send(
            &tx,
            json!({"type":if mode=="duplicate" {"duplicate"} else {"accepted"},"request_id":rid}),
        );
        tx.send(tool_call(
            &json!("foreign"),
            &other,
            "volume_set",
            json!({"level":20}),
        ))
        .unwrap();
        tx.send(tool_call(rid, &bad, "volume_get", json!({})))
            .unwrap();
        let done = || send(&tx, json!({"type":"answer","request_id":rid,"text":"ok"}));
        match mode {
            "cancel" => cancelled.store(true, Ordering::Release),
            "disconnect" => {
                tx.send(Update::Offline("lost".into())).unwrap();
                tx.send(Update::Online(Arc::downgrade(&catalog))).unwrap();
            }
            "completed" => done(),
            _ => {}
        }
        tx.send(call()).unwrap();
        c.poll(if mode == "timeout" {
            now + Duration::from_secs(65)
        } else {
            now
        });
        // A malformed call of a live request gets no answer.
        let expected = match mode {
            "ok" => vec![early, other],
            "disconnect" | "completed" => vec![early, other, last.clone()],
            _ => vec![early, other, bad, last.clone()],
        };
        assert_eq!(refused(&rx), expected, "{mode}");
        if mode == "ok" {
            assert_eq!(
                result(&mut c, &rx),
                json!({"type":"tool_result","request_id":rid,"call_id":last,"result":{"level":15}})
            );
            assert_eq!(calls.try_recv().unwrap(), "volume.get");
            tx.send(call()).unwrap();
            c.poll(now);
            assert!(c.pending.as_ref().unwrap().tools.as_ref().unwrap().idle());
        }
        if let Some(tools) = c.pending.as_ref().and_then(|p| p.tools.as_ref()) {
            assert!(tools.idle());
        }
        done();
        c.poll(now);
        assert!(rx.try_recv().is_err());
        assert!(calls.try_recv().is_err());
    }
    drop(catalog);
    assert_eq!(c.tool_count(), 0);
}

#[test]
fn no_second_action_during_ipc_or_after_an_uncertain_result() {
    let (mut c, tx, rx) = fixture();
    let (used, calls) = mpsc::channel();
    let gate = Arc::new(std::sync::Barrier::new(2));
    let release = gate.clone();
    let _catalog = online(
        &mut c,
        &tx,
        Arc::new(move |_, method, _| {
            used.send(method.to_owned()).unwrap();
            gate.wait();
            Err("private provider error".into())
        }),
    );
    c.submit(1, Some("d".into()), "Пауза", Default::default())
        .unwrap();
    let rid = &frame(&rx)["request_id"];
    send(&tx, json!({"type":"accepted","request_id":rid}));
    let pause = |id| tool_call(rid, id, "media", json!({"cmd":"pause"}));
    tx.send(pause("a")).unwrap();
    c.poll(Instant::now());
    assert_eq!(
        calls.recv_timeout(Duration::from_secs(2)).unwrap(),
        "media.command"
    );
    tx.send(pause("b")).unwrap();
    c.poll(Instant::now());
    release.wait();
    let failure = result(&mut c, &rx);
    assert_eq!(failure["call_id"], "a");
    assert!(failure.get("result").is_none());
    assert!(!failure["error"].as_str().unwrap().contains("private"));
    tx.send(pause("c")).unwrap();
    c.poll(Instant::now());
    assert!(c.pending.unwrap().tools.unwrap().idle());
    assert!(calls.try_recv().is_err());
}

#[test]
fn a_rejected_call_can_be_corrected_in_the_same_request() {
    let (mut c, tx, rx) = fixture();
    let (used, calls) = mpsc::channel();
    let _catalog = online(
        &mut c,
        &tx,
        Arc::new(move |_, _, args| {
            used.send(args.clone()).unwrap();
            Ok(args)
        }),
    );
    c.submit(1, Some("d".into()), "Громкость 50", Default::default())
        .unwrap();
    let rid = &frame(&rx)["request_id"];
    send(&tx, json!({"type":"accepted","request_id":rid}));
    let unlisted = json!({"entity_ids":["light.desk"],"action":"turn_on"});
    for (id, name, args, field) in [
        ("a", "volume_set", json!({"level":101}), "error"),
        ("b", "hass_control", unlisted, "error"),
        ("c", "volume_set", json!({"level":50}), "result"),
    ] {
        tx.send(tool_call(rid, id, name, args)).unwrap();
        assert!(result(&mut c, &rx).get(field).is_some(), "{id}");
    }
    assert_eq!(calls.try_iter().count(), 1);
}

fn daemon() -> (tempfile::TempDir, Daemon, Sender<Update>, Receiver<Command>) {
    // No station, network, audio device or real clock waits.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (tx, _rx) = mpsc::channel();
    let api = Server::bind(dir.path().join("voice"), tx.clone(), Msg::Api).unwrap();
    let link = Link::spawn(
        "test",
        dir.path().join("offline"),
        vec![],
        tx.clone(),
        Msg::Maind,
    );
    let mut d = Daemon::new(
        Config::default(),
        api,
        link.clone(),
        link,
        tx,
        Box::new(LoopbackFactory { mic_rate: 16_000 }),
        16_000,
    );
    let (client, updates, commands) = fixture();
    assert!(d.thinker_status()["active_backend"].is_null());
    d.external = Some(Box::new(client));
    assert_eq!(d.thinker_status()["active_backend"], "agent");
    d.dnd = false;
    (dir, d, updates, commands)
}

#[track_caller]
fn poll_while(d: &mut Daemon, busy: impl Fn(&Daemon) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while busy(d) {
        assert!(Instant::now() < deadline);
        d.poll_decisions(Instant::now());
        std::thread::yield_now();
    }
}

/// Waits for the decision about `request` and speaks its only result.
#[track_caller]
fn finish(d: &mut Daemon, rx: &Receiver<Msg>, request: &str) -> String {
    poll_while(d, |d| d.deciding.is_some());
    let Msg::Thought {
        gen,
        id,
        result: Ok(Answer::Speak(text)),
    } = rx.recv_timeout(Duration::from_secs(1)).unwrap()
    else {
        panic!("expected a spoken result")
    };
    assert_eq!(id.as_deref(), Some(request));
    d.on_thought(gen, id, Ok(Answer::Speak(text.clone())));
    text
}

fn batch(events: Vec<SessionEvent>) -> Option<Box<dyn LiveSession>> {
    struct Batch(Vec<SessionEvent>);
    impl LiveSession for Batch {
        fn poll(&mut self) -> Vec<SessionEvent> {
            std::mem::take(&mut self.0)
        }
        fn send_audio(&mut self, _: &[i16]) {}
        fn output_rate(&self) -> u32 {
            48_000
        }
        fn append(&mut self, _: &str, _: Channel, _: Option<&str>) {
            panic!("unexpected reply")
        }
        fn close(&mut self) {}
    }
    Some(Box::new(Batch(events)))
}

#[test]
fn new_input_preempts_a_stale_end_session() {
    for (input, same_batch) in [
        (SessionEvent::UserSpeaking, false),
        (SessionEvent::InputProgress, false),
        (SessionEvent::UserTurn("Ещё вопрос".into()), false),
        (SessionEvent::InputProgress, true),
    ] {
        let (_dir, mut d, updates, commands) = daemon();
        let _catalog = offer(&updates, Arc::new(|_, _, _| unreachable!()));
        let now = Instant::now();
        d.input(Input::Activate);
        d.tick(now);
        let request = SessionEvent::Delegation {
            id: "old".into(),
            text: "Завершить разговор".into(),
        };
        let mut events = vec![request];
        if same_batch {
            events.push(input.clone());
        }
        d.session = batch(events);
        d.tick(now);
        let rid = &frame(&commands)["request_id"];
        send(&updates, json!({"type":"accepted","request_id":rid}));
        updates
            .send(tool_call(rid, "stop", "end_session", json!({})))
            .unwrap();
        if !same_batch {
            d.session = batch(vec![input.clone()]);
        }
        d.tick(now);
        assert!(d.session.is_some(), "{input:?} was lost");
        assert!(!d.cancelled.load(Ordering::Acquire));
    }
}

#[test]
fn ringing_defers_an_announcement_without_acknowledging_it() {
    for connecting in [true, false] {
        let (_dir, mut d, updates, commands) = daemon();
        send(
            &updates,
            json!({"type":"reminder","event_id":1,"text":"Тест"}),
        );
        let now = Instant::now();
        d.tick(now);
        assert_eq!(d.assistant.state, State::Connecting);
        if connecting {
            d.sync_clock_alarm(&json!({"ringing":[7]}));
        } else {
            d.tick(now);
            d.input(Input::AnswerAudio);
            d.timer_ringing = Some(7);
        }
        d.tick(now);
        assert!(d.session.is_none() && d.announcement.is_none());
        assert!(commands.try_recv().is_err());
        let later = now + Duration::from_secs(90);
        d.tick(later);
        assert!(d.announcement.is_none());
        d.set_alarm_ringing(false);
        d.timer_ringing = None;
        d.tick(later);
        assert!(d.announcement.is_some());
        d.input(Input::Cancel);
        assert!(matches!(commands.try_recv(), Ok(Command::Handled(1))));
    }
}

#[test]
fn interrupting_one_notice_preserves_retries_for_the_next() {
    let (_dir, mut d, updates, commands) = daemon();
    for id in [1, 2] {
        send(
            &updates,
            json!({"type":"reminder","event_id":id,"text":"Тест"}),
        );
    }
    let now = Instant::now();
    d.tick(now);
    d.tick(now); // Ready
    d.input(Input::AnswerAudio);
    assert_eq!(d.assistant.state, State::Speaking);
    d.input(Input::Activate);
    assert!(matches!(commands.try_recv(), Ok(Command::Handled(1))));
    assert!(d.announcement.is_none());
    assert_eq!(d.assistant.state, State::Connecting);

    d.tick(now);
    d.session = batch(vec![
        SessionEvent::UserTurn("end_session".into()),
        SessionEvent::AssistantTurn("end_session".into()),
    ]);
    d.tick(now);
    assert!(d.session.is_some());
    d.session = batch(vec![
        SessionEvent::Delegation {
            id: "d".into(),
            text: "Передать запрос".into(),
        },
        SessionEvent::Audio(vec![500; 480]),
        SessionEvent::EndSession,
    ]);
    d.tick(now);
    assert!(d.session.is_none() && d.player.is_none());
    assert!(d.cancelled.load(Ordering::Acquire));
    assert_eq!(d.assistant.state, State::Idle);
    assert!(d.handled_ids.is_empty());
    assert!(commands.try_recv().is_err());

    // A real failure must leave the *next* notice available for delivery.
    d.tick(now + Duration::from_secs(16));
    assert!(d.announcement.is_some());
    d.input(Input::Closed(true));
    assert!(commands.try_recv().is_err());
    d.tick(now + Duration::from_secs(30));
    assert!(d.announcement.is_none());
    d.tick(now + Duration::from_secs(90));
    assert!(d.announcement.is_some());
    d.input(Input::Cancel);
    assert!(matches!(commands.try_recv(), Ok(Command::Handled(2))));
    d.tick(now + Duration::from_secs(180));
    assert!(d.announcement.is_none());
    assert!(d.external.as_mut().unwrap().take_notice().is_none());
    assert!(commands.try_recv().is_err());
}

#[test]
fn station_stop_is_silent_and_bound_to_the_current_request() {
    let (_dir, mut d, updates, commands) = daemon();
    let now = Instant::now();
    let _catalog = offer(&updates, Arc::new(|_, _, _| unreachable!()));
    d.input(Input::Activate);
    d.tick(now);
    d.delegation("live".into(), "Текст запроса".into());
    let rid = &frame(&commands)["request_id"];
    send(&updates, json!({"type":"accepted","request_id":rid}));
    let end = || tool_call(rid, "stop", "end_session", json!({}));
    send(
        &updates,
        json!({"type":"progress","request_id":rid,"event_id":4,"text":"progress"}),
    );
    updates.send(end()).unwrap();
    updates.send(end()).unwrap();
    d.session = batch(vec![
        SessionEvent::Audio(vec![500; 480]),
        SessionEvent::Delegation {
            id: "late".into(),
            text: "late".into(),
        },
    ]);
    d.tick(now);
    assert_eq!(d.assistant.state, State::Idle);
    assert!(d.session.is_none() && d.player.is_none());
    assert!(d.cancelled.load(Ordering::Acquire));
    assert_eq!(d.assistant.delegations(), 0);
    assert!(matches!(commands.try_recv(), Ok(Command::Handled(4))));
    assert!(matches!(commands.try_recv(), Ok(Command::Receipt(_))));
    assert!(commands.try_recv().is_err());

    d.input(Input::Activate);
    send(
        &updates,
        json!({"type":"answer","request_id":rid,"event_id":3,"text":"end_session"}),
    );
    updates.send(end()).unwrap();
    d.tick(now);
    assert!(matches!(commands.try_recv(), Ok(Command::Handled(3))));
    assert_eq!(d.assistant.state, State::Listening);
    assert!(d.external.as_mut().unwrap().take_notice().is_none());
    assert!(commands.try_recv().is_err());
}

#[test]
fn session_control_requires_the_first_call_of_the_current_voice_request() {
    for case in [
        "interrupted",
        "telegram",
        "clarification",
        "second",
        "bad_args",
        "plain_answer",
    ] {
        let (mut client, updates, commands) = fixture();
        let _catalog = online(
            &mut client,
            &updates,
            Arc::new(|_, method, _| {
                assert_eq!(method, "volume.get");
                Ok(json!({"level":12}))
            }),
        );
        let text = if case == "telegram" {
            "agent_telegram test"
        } else {
            "test"
        };
        client
            .submit(5, Some("d".into()), text, Default::default())
            .unwrap();
        let rid = &frame(&commands)["request_id"];
        send(&updates, json!({"type":"accepted","request_id":rid}));
        match case {
            "interrupted" => client.new_turn(),
            "clarification" => {
                send(
                    &updates,
                    json!({"type":"clarification","request_id":rid,"clarification_id":"q","text":"?"}),
                );
                assert_eq!(client.poll(Instant::now()).len(), 1);
                client
                    .submit(
                        6,
                        Some("answer".into()),
                        "agent_answer yes",
                        Default::default(),
                    )
                    .unwrap();
                assert_eq!(frame(&commands)["type"], "answer");
            }
            "second" => {
                updates
                    .send(tool_call(rid, "a", "volume_get", json!({})))
                    .unwrap();
                assert_eq!(result(&mut client, &commands)["result"]["level"], 12);
            }
            "plain_answer" => {
                send(
                    &updates,
                    json!({"type":"answer","request_id":rid,"text":"end_session"}),
                );
                let reply = client.poll(Instant::now()).pop().unwrap();
                assert!(
                    matches!(reply.action, Action::Done(Answer::Speak(text)) if text == "end_session")
                );
                continue;
            }
            _ => {}
        }
        let args = if case == "bad_args" {
            json!({"target":"another"})
        } else {
            json!({})
        };
        updates
            .send(tool_call(rid, "b", "end_session", args))
            .unwrap();
        assert!(
            result(&mut client, &commands)["error"].is_string(),
            "{case}"
        );
    }
}
#[test]
fn clarification_round_trip_across_sessions_and_telegram_race() {
    let (mut c, tx, rx) = fixture();
    let now = Instant::now();
    c.submit(
        3,
        Some("d1".into()),
        "agent_telegram Напомни полить цветы",
        Default::default(),
    )
    .unwrap();
    let first = frame(&rx);
    let rid = &first["request_id"];
    assert_eq!(
        first,
        json!({"type":"request","request_id":rid,"text":"Напомни полить цветы","delivery":"telegram"})
    );
    assert!(rid.as_str().unwrap().len() <= 80);
    send(&tx, json!({"type":"accepted","request_id":rid}));
    send(
        &tx,
        json!({"type":"progress","request_id":rid,"event_id":1,"text":"Проверяю"}),
    );
    let progress = c.poll(now).pop().unwrap();
    assert!(matches!(progress.action, Action::Progress(_)));
    assert!(matches!(rx.try_recv(), Ok(Command::Handled(1))));
    let question = json!({"type":"clarification","request_id":rid,"clarification_id":"q1","text":"Когда?","options":[{"id":"hour","text":"Через час"}]});
    send(&tx, question.clone());
    let q = c.poll(now).pop().unwrap();
    assert_eq!(q.gen, 3);
    assert_eq!(q.id.as_deref(), Some("d1"));
    assert!(matches!(q.action, Action::Done(Answer::Speak(t)) if t.contains("Через час")));
    assert!(c.question_context().unwrap().contains("Когда?"));
    c.submit(
        4,
        Some("d2".into()),
        "agent_answer через час",
        Default::default(),
    )
    .unwrap();
    let reply = frame(&rx);
    assert_eq!(
        reply,
        json!({"type":"answer","clarification_id":"q1","option_id":"hour"})
    );
    tx.send(Update::Offline("down".into())).unwrap();
    tx.send(Update::Online(Weak::new())).unwrap();
    c.poll(now);
    assert!(rx.try_recv().is_err());
    assert!(c.question_context().is_none());
    send(&tx, question);
    assert!(c.poll(now).is_empty());
    assert_eq!(frame(&rx), reply);
    send(
        &tx,
        json!({"type":"clarification_closed","clarification_id":"q1"}),
    );
    send(
        &tx,
        json!({"type":"answer","request_id":rid,"event_id":2,"text":"Готово"}),
    );
    let answer = c.poll(now).pop().unwrap();
    assert_eq!(answer.gen, 4);
    assert_eq!(answer.id.as_deref(), Some("d2"));
    assert!(matches!(answer.action, Action::Done(Answer::Speak(t)) if t == "Готово"));
    assert!(matches!(rx.try_recv(), Ok(Command::Handled(2))));
    assert!(c
        .submit(
            4,
            Some("d3".into()),
            "agent_answer завтра",
            Default::default()
        )
        .is_err());
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_question_replayed_during_its_announcement_is_not_queued_again() {
    let (mut c, tx, _rx) = fixture();
    let question =
        json!({"type":"clarification","request_id":"r","clarification_id":"q","text":"Когда?"});
    send(&tx, question.clone());
    c.poll(Instant::now());
    assert!(c.take_notice().is_some());
    tx.send(Update::Offline("down".into())).unwrap();
    tx.send(Update::Online(Weak::new())).unwrap();
    send(&tx, question);
    c.poll(Instant::now());
    c.finish_notice(true);
    assert!(c.take_notice().is_none());
}

const STOP: &[(&str, &str)] = &[("source", "sound"), ("sound_op", "stop")];

#[test]
fn decisions_own_the_only_write_for_either_backend_even_if_confirmation_is_lost() {
    for paired in [true, false] {
        let (_dir, mut d, _updates, commands) = daemon();
        if !paired {
            d.external = None;
        }
        let (tx, rx) = mpsc::channel();
        d.tx = tx;
        let (write, writes) = mpsc::channel();
        d.decisions = Some(crate::decisions::Router::scripted(
            Arc::new(move |svc, method, params| {
                assert_eq!(svc, "mediad");
                match method {
                    "media.status" => Ok(
                        json!({"active":"p","players":[{"id":"p","state":"playing","caps":["stop"]}]}),
                    ),
                    "media.command" => {
                        write.send(params).unwrap();
                        Err("timeout".into())
                    }
                    _ => panic!("unexpected {method}"),
                }
            }),
            |_| STOP,
        ));
        d.input(Input::Activate);
        d.tick(Instant::now());
        for _ in 0..2 {
            d.delegation("same".into(), "Выключи музыку".into());
        }
        assert_eq!(d.assistant.delegations(), 1);
        assert!(finish(&mut d, &rx, "same").contains("Подтверждения нет"));
        assert_eq!(d.assistant.delegations(), 0);
        d.delegation("same".into(), "Выключи музыку".into());
        assert!(d.deciding.is_none() && d.assistant.delegations() == 0);
        assert_eq!(writes.try_recv().unwrap()["cmd"], "stop");
        assert!(
            writes.try_recv().is_err() && commands.try_recv().is_err() && rx.try_recv().is_err()
        );
    }
}

#[test]
fn late_decisions_are_discarded_on_timeout_or_cancellation() {
    for mode in ["timeout", "cancel", "declined"] {
        let (_dir, mut d, _updates, commands) = daemon();
        let (tx, rx) = mpsc::channel();
        d.tx = tx;
        let (release, wait) = mpsc::channel();
        let wait = std::sync::Mutex::new(wait);
        let (finished, done) = mpsc::channel();
        let (write, writes) = mpsc::channel();
        d.decisions = Some(crate::decisions::Router::scripted(
            Arc::new(move |_, method, _| {
                if method != "media.status" {
                    write.send(method.to_owned()).unwrap();
                    return Err("unexpected write".into());
                }
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
                finished.send(()).unwrap();
                Ok(json!({"active":"p","players":[{"id":"p","state":"playing","caps":["stop"]}]}))
            }),
            move |_| if mode == "declined" { &[] } else { STOP },
        ));
        d.input(Input::Activate);
        d.tick(Instant::now());
        let (tx, said) = mpsc::channel();
        d.session = Some(Box::new(Sink(tx)));
        let request = "Выключи музыку";
        d.delegation("one".into(), request.into());
        assert!(d.deciding.is_some() && commands.try_recv().is_err());
        if mode == "cancel" {
            d.input(Input::Cancel);
            assert!(d.deciding.is_none());
            d.input(Input::Activate);
        } else if mode == "timeout" {
            d.poll_decisions(Instant::now() + Duration::from_secs(6));
            assert!(d.deciding.is_none());
            // Said at once, before the lookup has finished.
            let (text, _, id) = said.try_recv().unwrap();
            assert_eq!(id, "one");
            assert!(text.contains("не выполнен"));
            assert_eq!(d.assistant.delegations(), 0);
        }
        if mode != "declined" {
            release.send(()).unwrap();
            done.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        poll_while(&mut d, |d| d.deciding.is_some());
        if mode == "declined" {
            assert_eq!(frame(&commands)["text"], request);
        }
        d.poll_decisions(Instant::now());
        assert!(rx.try_recv().is_err());
        assert!(commands.try_recv().is_err() && writes.try_recv().is_err());
    }
}

#[test]
fn a_question_repeated_after_a_short_fact_reaches_the_thinker_once() {
    for told in [false, true] {
        let (_dir, mut d, _updates, commands) = daemon();
        d.decisions = Some(crate::decisions::Router::scripted(
            Arc::new(|_, _, _| panic!("unexpected device call")),
            |_| &[],
        ));
        d.input(Input::Activate);
        d.tick(Instant::now());
        d.routing.speech();
        let request = "Расскажи про этот трек";
        let now = Instant::now();
        assert!(d.routing.begin(d.gen, 1, "one", request, now));
        if told {
            d.routing.told("one");
        }
        d.delegation("two".into(), request.into());
        if told {
            assert_eq!(frame(&commands)["text"], request);
            assert_eq!(d.assistant.delegations(), 1);
        }
        d.delegation("three".into(), request.into());
        assert!(commands.try_recv().is_err());
    }
}

#[test]
fn an_answer_to_the_question_about_a_timer_runs_once() {
    for cancel in [false, true] {
        let (_dir, mut d, _updates, commands) = daemon();
        let (tx, rx) = mpsc::channel();
        d.tx = tx;
        let (write, writes) = mpsc::channel();
        d.decisions = Some(crate::decisions::Router::scripted(
            Arc::new(move |svc, method, p| {
                assert_eq!(svc, "maind");
                match method {
                    "timer.list" => Ok(
                        json!({"timers":[{"id":11,"duration_ms":300000},{"id":22,"duration_ms":600000}],"ringing":null}),
                    ),
                    "timer.cancel" => {
                        write.send(p).unwrap();
                        Ok(json!({"cancelled":[{"id":11}]}))
                    }
                    _ => panic!("unexpected {method}"),
                }
            }),
            |_| &[("source", "schedule"), ("schedule_op", "timer_cancel")],
        ));
        d.input(Input::Activate);
        d.tick(Instant::now());
        d.delegation("a".into(), "Выключи таймер".into());
        assert!(finish(&mut d, &rx, "a").contains("Какой"));
        assert!(writes.try_recv().is_err());
        if cancel {
            d.input(Input::Cancel);
            continue;
        }
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
        d.session_event(SessionEvent::UserTurn("test".into()), Instant::now(), false);
        for _ in 0..2 {
            d.delegation("b".into(), "На пять минут".into());
        }
        assert!(finish(&mut d, &rx, "b").contains("отменён"));
        assert_eq!(writes.try_recv().unwrap(), json!({"id":11}));
        assert!(writes.try_recv().is_err() && commands.try_recv().is_err());
    }
}

#[test]
fn an_answer_about_the_city_keeps_the_day_and_the_next_question_keeps_the_city() {
    let (_dir, mut d, _updates, commands) = daemon();
    d.decisions = Some(crate::decisions::Router::scripted(
        Arc::new(|_, _, _| panic!("a read cannot write")),
        |text| match text {
            "Какая погода завтра?" => {
                &[("source", "weather"), ("period", "tomorrow")]
            }
            "В Лиссабоне" => &[
                ("source", "weather"),
                ("place", "named"),
                ("city_first", "Лиссабоне"),
                ("city_last", "Лиссабоне"),
            ],
            _ => &[("source", "rain_protection")],
        },
    ));
    let (lookup, requests) = mpsc::channel();
    d.mcp.mock_weather(move |tool, args| {
        lookup.send((tool.to_owned(), args)).unwrap();
        match tool {
            "openmeteo_search_locations" => json!({"results":[
                {"name":"Лиссабон","latitude":38.72,"longitude":-9.14}]}),
            _ => json!({
                "daily":[{},{"temperature_2m_min":8,"temperature_2m_max":13,"weather_code":1,"precipitation_probability_max":8}],
                "daily_units":{"temperature_2m_min":"°C","temperature_2m_max":"°C","precipitation_probability_max":"%"}}),
        }
    });
    d.input(Input::Activate);
    d.tick(Instant::now());
    let (tx, replies) = mpsc::channel();
    d.session = Some(Box::new(Sink(tx)));
    let mut ask = |id: &str, text: &str| {
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
        d.session_event(SessionEvent::UserTurn(text.into()), Instant::now(), false);
        d.delegation(id.into(), text.into());
        poll_while(&mut d, |d| d.assistant.delegations() != 0);
        let (text, channel, answered) = replies.try_recv().unwrap();
        assert_eq!((channel, answered.as_str()), (Channel::Speak, id));
        assert!(replies.try_recv().is_err());
        text
    };
    assert!(ask("a", "Какая погода завтра?").contains("города"));
    assert!(requests.try_recv().is_err());
    for (id, text) in [("b", "В Лиссабоне"), ("c", "А зонт брать?")] {
        let answer = ask(id, text);
        assert!(
            answer.contains("Завтра") && answer.contains("Лиссабон"),
            "{answer}"
        );
        let (tools, args): (Vec<_>, Vec<_>) = requests.try_iter().unzip();
        assert_eq!(
            tools,
            ["openmeteo_search_locations", "openmeteo_get_forecast"]
        );
        assert_eq!(args[1]["latitude"], 38.72);
    }
    assert!(commands.try_recv().is_err());
    d.input(Input::Cancel);
    assert!(d.forecast.is_none() && d.recent.is_none());
}

#[test]
fn overlapping_station_actions_wait_for_each_other_and_never_resubmit() {
    for cancel in [false, true] {
        let (_dir, mut d, _updates, external) = daemon();
        let (tx, rx) = mpsc::channel();
        d.tx = tx;
        let (write, writes) = mpsc::channel();
        d.decisions = Some(crate::decisions::Router::scripted(
            Arc::new(move |svc, method, args| {
                assert_eq!((svc, method), ("ambilightd", "ambient.set"));
                write.send(args["on"].clone()).unwrap();
                Ok(json!({"on":args["on"],"output":"device"}))
            }),
            |text| match text.contains("Включи") {
                true => &[("source", "home"), ("home_op", "strip_on")],
                false => &[("source", "home"), ("home_op", "strip_off")],
            },
        ));
        d.input(Input::Activate);
        d.tick(Instant::now());
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
        d.delegation("a".into(), "Включи подсветку".into());
        d.session_event(SessionEvent::UserTurn("test".into()), Instant::now(), false);
        d.poll_decisions(Instant::now());
        d.delegation("same-turn".into(), "Включи подсветку.".into());
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
        d.delegation("b".into(), "Выключи подсветку".into());
        assert_eq!(d.assistant.delegations(), 2);
        assert!(external.try_recv().is_err() && writes.try_recv().is_err());
        if cancel {
            d.input(Input::Cancel);
            assert!(d.deciding.is_none() && d.deferred.is_empty());
            d.poll_decisions(Instant::now());
            assert!(writes.try_recv().is_err());
            continue;
        }
        let limit = Instant::now() + Duration::from_secs(2);
        for (request, on) in [("a", true), ("b", false)] {
            loop {
                assert!(Instant::now() < limit);
                d.poll_decisions(Instant::now());
                if let Ok(Msg::Thought { gen, id, result }) = rx.try_recv() {
                    assert_eq!(id.as_deref(), Some(request));
                    assert_eq!(writes.try_recv().unwrap(), json!(on));
                    assert!(writes.try_recv().is_err());
                    d.on_thought(gen, id, result);
                    break;
                }
                std::thread::yield_now();
            }
        }
        assert_eq!(d.assistant.delegations(), 0);
        assert!(external.try_recv().is_err());
    }
}

#[test]
fn a_forecast_waits_for_the_words_of_the_user_but_new_speech_does_not_drop_it() {
    const DELEGATION: &str = "Погода в Риме сегодня";
    const SPOKEN: &str = "Какая погода в Риме послезавтра?";
    for (late, interrupt) in [(true, false), (false, false), (true, true)] {
        let (_dir, mut d, _updates, commands) = daemon();
        d.decisions = Some(crate::decisions::Router::scripted(
            Arc::new(|_, _, _| panic!("a read cannot write")),
            |text| match text.contains(SPOKEN) {
                true => &[
                    ("source", "weather"),
                    ("period", "day_after_tomorrow"),
                    ("place", "named"),
                    ("city_first", "Риме"),
                    ("city_last", "Риме"),
                ],
                false => &[("source", "weather"), ("period", "today")],
            },
        ));
        let (lookup, requests) = mpsc::channel();
        d.mcp.mock_weather(move |tool, args| {
            lookup.send(args).unwrap();
            match tool {
                "openmeteo_search_locations" => json!({"results":[
                    {"name":"Рим","latitude":41.89,"longitude":12.48}]}),
                _ => json!({
                    "daily":[{},{},{"temperature_2m_min":6,"temperature_2m_max":17,"weather_code":1,"precipitation_probability_max":8}],
                    "daily_units":{"temperature_2m_min":"°C","temperature_2m_max":"°C","precipitation_probability_max":"%"}}),
            }
        });
        d.input(Input::Activate);
        d.tick(Instant::now());
        let (tx, rx) = mpsc::channel();
        d.session = Some(Box::new(Sink(tx)));
        let event = |d: &mut Daemon, e| d.session_event(e, Instant::now(), false);
        let done = || SessionEvent::UserTurn(SPOKEN.into());
        event(&mut d, SessionEvent::UserSpeaking);
        event(&mut d, SessionEvent::InputProgress);
        if !late {
            event(&mut d, done());
        }
        for _ in 0..2 {
            let (id, text) = ("one".into(), DELEGATION.into());
            event(&mut d, SessionEvent::Delegation { id, text });
        }
        if late {
            std::thread::sleep(Duration::from_millis(30));
            d.poll_decisions(Instant::now());
            assert!(d.deciding.is_none() && d.forecast.is_none());
            if interrupt {
                event(&mut d, SessionEvent::UserSpeaking);
                poll_while(&mut d, |d| d.assistant.delegations() != 0);
                let (_, channel, id) = rx.try_recv().unwrap();
                assert_eq!((channel, id.as_str()), (Channel::Speak, "one"));
                assert!(rx.try_recv().is_err());
                continue;
            }
            event(&mut d, done());
        }
        poll_while(&mut d, |d| d.assistant.delegations() != 0);
        let (text, channel, id) = rx.try_recv().unwrap();
        assert_eq!((channel, id.as_str()), (Channel::Speak, "one"));
        assert!(
            text.contains("Послезавтра") && text.contains("17"),
            "{text}"
        );
        assert_eq!(requests.try_iter().count(), 2);
        assert!(commands.try_recv().is_err() && rx.try_recv().is_err());
    }
}

struct Sink(Sender<(String, Channel, String)>);
impl LiveSession for Sink {
    fn poll(&mut self) -> Vec<SessionEvent> {
        vec![]
    }
    fn send_audio(&mut self, _: &[i16]) {}
    fn output_rate(&self) -> u32 {
        16_000
    }
    fn append(&mut self, text: &str, ch: Channel, id: Option<&str>) {
        self.0.send((text.into(), ch, id.unwrap().into())).unwrap();
    }
    fn close(&mut self) {}
}

#[test]
fn an_agent_failure_moves_only_untouched_requests_to_the_built_in_thinker() {
    for (text, call, local) in [
        ("Потуши свет", false, true),
        ("station Потуши свет", false, true),
        ("Громкость", true, false),
        ("agent_telegram пришли сводку", false, false),
    ] {
        let (mut c, tx, rx) = fixture();
        let _catalog = online(&mut c, &tx, Arc::new(|_, _, _| Ok(json!({"level":15}))));
        assert!(c
            .dispatch(1, Some("d".into()), text, Default::default())
            .is_none());
        let rid = frame(&rx)["request_id"].clone();
        send(&tx, json!({"type":"accepted","request_id":rid}));
        if call {
            tx.send(tool_call(&rid, "a", "volume_get", json!({})))
                .unwrap();
            result(&mut c, &rx);
        }
        send(
            &tx,
            json!({"type":"error","code":"request_failed","request_id":rid}),
        );
        let replies = c.poll(Instant::now());
        assert_eq!(replies.len(), 1, "{text}");
        assert_eq!(replies[0].id.as_deref(), Some("d"));
        match &replies[0].action {
            Action::Local { text: moved, .. } => assert!(local && moved == "Потуши свет", "{text}"),
            Action::Done(Answer::Speak(_)) => assert!(!local, "{text}"),
            _ => panic!("{text}"),
        }
        assert!(c.pending.is_none());
    }
}

#[test]
fn a_failing_agent_still_gets_every_request() {
    let (mut c, tx, rx) = fixture();
    let _catalog = online(&mut c, &tx, Arc::new(|_, _, _| Ok(json!({}))));
    for _ in 0..5 {
        assert!(c
            .dispatch(1, Some("d".into()), "Новости", Default::default())
            .is_none());
        let rid = frame(&rx)["request_id"].clone();
        send(
            &tx,
            json!({"type":"error","code":"","text":"","request_id":rid}),
        );
        let reply = c.poll(Instant::now()).remove(0);
        assert!(matches!(reply.action, Action::Local { .. }));
        assert_eq!(c.status()["active_backend"], "agent");
    }
}

#[test]
fn an_operation_runs_from_the_delegation_without_waiting_for_the_transcript() {
    for interrupt in [false, true] {
        operation_without_a_transcript(interrupt);
    }
}

fn operation_without_a_transcript(interrupt: bool) {
    let (_dir, mut d, _updates, commands) = daemon();
    let (tx, rx) = mpsc::channel();
    d.tx = tx;
    let (write, writes) = mpsc::channel();
    d.decisions = Some(crate::decisions::Router::scripted(
        Arc::new(move |_, method, args| {
            write.send((method.to_owned(), args)).unwrap();
            Ok(json!({"output":"device","on":false}))
        }),
        |_| &[("source", "home"), ("home_op", "strip_off")],
    ));
    d.input(Input::Activate);
    d.tick(Instant::now());
    let (tx, _said) = mpsc::channel();
    d.session = Some(Box::new(Sink(tx)));
    d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
    d.session_event(SessionEvent::InputProgress, Instant::now(), false);
    d.delegation("one".into(), "Гаси эту иллюминацию".into());
    assert!(d.early.is_some());
    if interrupt {
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
    }
    let deadline = Instant::now() + Duration::from_millis(900);
    while d.early.is_some() || d.deciding.is_some() {
        d.poll_decisions(Instant::now());
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    finish(&mut d, &rx, "one");
    let off = ("ambient.set".to_owned(), json!({"on":false}));
    assert_eq!(writes.try_recv().unwrap(), off);
    // The held request is gone, so a late transcript cannot run it again.
    let transcript = SessionEvent::UserTurn("Гаси эту иллюминацию".into());
    d.session_event(transcript, Instant::now(), false);
    d.poll_decisions(deadline + Duration::from_secs(5));
    assert!(d.deciding.is_none() && d.assistant.delegations() == 0);
    assert!(writes.try_recv().is_err() && commands.try_recv().is_err());
    d.input(Input::Cancel);
}

#[test]
fn a_goodbye_waits_for_the_command_and_gives_way_to_new_words() {
    let (_dir, mut d, _updates, _commands) = daemon();
    d.decisions = Some(crate::decisions::Router::scripted(
        Arc::new(|_, _, _| panic!("unexpected device call")),
        |_| &[],
    ));
    d.input(Input::Activate);
    d.tick(Instant::now());
    let (tx, _rx) = mpsc::channel();
    d.session = Some(Box::new(Sink(tx)));
    let now = Instant::now();
    d.input(Input::Ready);
    d.session_event(SessionEvent::UserSpeaking, now, false);
    d.input(Input::DelegationStarted);
    d.routing.begin(d.gen, 1, "light", "Выключи свет", now);
    d.delegation("bye".into(), "conversation finished".into());
    d.update_playback(now);
    assert!(d.session.is_some(), "the command was cancelled");
    d.settle_silently("light", "");
    // An unheard goodbye does not matter once the user goes on.
    d.session_event(SessionEvent::UserSpeaking, now, false);
    d.update_playback(now);
    assert!(d.session.is_some(), "the user was cut off");
    d.delegation("bye again".into(), "conversation finished".into());
    d.update_playback(now);
    assert!(d.session.is_none());
}

#[test]
fn a_late_end_of_the_conversation_does_not_cancel_newer_words() {
    for newer in [false, true] {
        let (_dir, mut d, _updates, _commands) = daemon();
        d.input(Input::Activate);
        d.tick(Instant::now());
        let (tx, rx) = mpsc::channel();
        d.session = Some(Box::new(Sink(tx)));
        let now = Instant::now();
        d.session_event(SessionEvent::UserSpeaking, now, false);
        d.routing.begin(d.gen, 1, "stop", "Ну всё, хватит", now);
        d.input(Input::DelegationStarted);
        if newer {
            d.session_event(SessionEvent::UserSpeaking, now, false);
        }
        d.on_thought(d.gen, Some("stop".into()), Ok(Answer::EndSession));
        assert_eq!(d.session.is_some(), newer);
        assert_eq!(rx.try_recv().is_ok_and(|m| m.1 == Channel::Silent), newer);
    }
}

#[test]
fn the_dialogue_is_always_on_record() {
    let (dir, mut d, _updates, _commands) = daemon();
    let path = dir.path().join("dialogue.jsonl");
    d.journal = crate::routing_log::Journal::new(Some(path.clone()));
    d.decisions = Some(crate::decisions::Router::scripted(
        Arc::new(|_, _, _| panic!("No writes")),
        |_| &[("when", "later")],
    ));
    d.input(Input::Activate);
    d.tick(Instant::now());
    let (tx, _rx) = mpsc::channel();
    d.session = Some(Box::new(Sink(tx)));
    d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
    d.delegation("one".into(), "Включи свет и музыку через час".into());
    d.session_event(
        SessionEvent::UserTurn("Вруби, пожалуйста, свет и музыку через час".into()),
        Instant::now(),
        false,
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let rows = loop {
        d.poll_decisions(Instant::now());
        let rows: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        if rows.iter().any(|r| r["event"] == "route") {
            break rows;
        }
        assert!(Instant::now() < deadline, "{rows:?}");
        std::thread::yield_now();
    };
    let find = |event: &str| rows.iter().find(|r| r["event"] == event).unwrap();
    assert_eq!(find("delegation")["text"], "Включи свет и музыку через час");
    assert_eq!(find("delegation")["seq"], 1);
    assert_eq!(
        find("user")["text"],
        "Вруби, пожалуйста, свет и музыку через час"
    );
    assert_eq!(find("route")["reason"], "other");
    assert_eq!(find("route")["route"], "thinker");
    d.input(Input::Cancel);
}

/// The speaker asks which artist is meant, and the user types the name.
#[test]
fn an_answer_in_telegram_lets_the_same_request_use_the_station() {
    let (mut c, tx, rx) = fixture();
    let (used, calls) = mpsc::channel();
    let _catalog = online(
        &mut c,
        &tx,
        Arc::new(move |_, method, args| {
            used.send((method.to_owned(), args)).unwrap();
            Ok(json!({"now":{"display":"Song"}}))
        }),
    );
    c.submit(
        1,
        Some("d".into()),
        "Включи последний трек",
        Default::default(),
    )
    .unwrap();
    let rid = &frame(&rx)["request_id"];
    let play = |id| tool_call(rid, id, "music_play", json!({"query":"Artist"}));
    let ask = |id| {
        send(
            &tx,
            json!({"type":"clarification","request_id":rid,"clarification_id":id,"text":"Кто?"}),
        );
    };
    let close = |id| {
        send(
            &tx,
            json!({"type":"clarification_closed","clarification_id":id}),
        );
    };
    send(&tx, json!({"type":"accepted","request_id":rid}));
    ask("q1");
    assert_eq!(c.poll(Instant::now()).len(), 1);
    // Nobody has answered yet.
    tx.send(play("early")).unwrap();
    c.poll(Instant::now());
    assert_eq!(refused(&rx), ["early"]);
    // The first answer was not enough.
    close("q1");
    ask("q2");
    assert!(c.poll(Instant::now()).is_empty());
    assert!(c.take_notice().is_some());
    c.finish_notice(true);
    close("q2");
    tx.send(play("a")).unwrap();
    assert_eq!(result(&mut c, &rx)["result"]["now"]["display"], "Song");
    assert_eq!(calls.try_recv().unwrap().0, "music.play");
    send(
        &tx,
        json!({"type":"answer","request_id":rid,"event_id":7,"text":"Включил"}),
    );
    tx.send(play("late")).unwrap();
    assert!(c.poll(Instant::now()).is_empty());
    assert_eq!(c.take_notice().as_deref(), Some("Включил"));
    assert_eq!(refused(&rx), ["late"]);
    assert!(calls.try_recv().is_err());
}

#[test]
fn a_closed_question_gives_no_access_after_a_minute_or_on_another_socket() {
    for lost in [false, true] {
        let (mut c, tx, rx) = fixture();
        let catalog = online(&mut c, &tx, Arc::new(|_, _, _| unreachable!()));
        c.submit(1, Some("d".into()), "Включи трек", Default::default())
            .unwrap();
        let rid = &frame(&rx)["request_id"];
        send(&tx, json!({"type":"accepted","request_id":rid}));
        send(
            &tx,
            json!({"type":"clarification","request_id":rid,"clarification_id":"q","text":"Какой?"}),
        );
        send(
            &tx,
            json!({"type":"clarification_closed","clarification_id":"q"}),
        );
        let mut now = Instant::now();
        c.poll(now);
        if lost {
            tx.send(Update::Offline("lost".into())).unwrap();
            tx.send(Update::Online(Arc::downgrade(&catalog))).unwrap();
        } else {
            now += Duration::from_secs(65);
        }
        tx.send(tool_call(rid, "a", "music_play", json!({"query":"Artist"})))
            .unwrap();
        c.poll(now);
        assert_eq!(refused(&rx), ["a"]);
    }
}

#[test]
fn a_correction_waits_for_the_agent_and_comes_with_the_conversation() {
    let (_dir, mut d, updates, commands) = daemon();
    d.decisions = Some(crate::decisions::Router::scripted(
        Arc::new(|_, _, _| panic!("unexpected device call")),
        |_| &[],
    ));
    d.input(Input::Activate);
    d.tick(Instant::now());
    let (tx, said) = mpsc::channel();
    d.session = Some(Box::new(Sink(tx)));
    let say = |d: &mut Daemon, id: &str, text: &str| {
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
        d.session_event(SessionEvent::UserTurn(text.into()), Instant::now(), false);
        d.delegation(id.into(), text.into());
    };
    // The station itself has answered these.
    d.remember(true, "Включи последний трек Макида".into());
    d.remember(false, "Включаю Vibratory Levels.".into());
    say(&mut d, "one", "Мне нужен другой");
    poll_while(&mut d, |d| d.deciding.is_some());
    let first = frame(&commands);
    let text = first["text"].as_str().unwrap();
    assert!(text.starts_with("Мне нужен другой\n"), "{text}");
    assert!(text.contains("Пользователь: Включи последний трек Макида\nКолонка: Включаю Vibratory"));
    assert_eq!(text.matches("Мне нужен другой").count(), 1);

    say(&mut d, "two", "Последняя песня вышла вчера");
    poll_while(&mut d, |d| d.reading.is_some());
    d.poll_decisions(Instant::now() + Duration::from_secs(30));
    assert_eq!((d.deferred.len(), d.assistant.delegations()), (1, 2));
    assert!(commands.try_recv().is_err() && said.try_recv().is_err());

    let rid = &first["request_id"];
    send(&updates, json!({"type":"accepted","request_id":rid}));
    send(
        &updates,
        json!({"type":"answer","request_id":rid,"text":"Включил sexyswag."}),
    );
    d.poll_thinker(Instant::now());
    assert_eq!(said.try_recv().unwrap().0, "Включил sexyswag.");
    poll_while(&mut d, |d| !d.deferred.is_empty() || d.deciding.is_some());
    let second = frame(&commands);
    let text = second["text"].as_str().unwrap();
    assert!(text.starts_with("Последняя песня вышла вчера"), "{text}");
    // The agent has this already.
    assert!(!text.contains("Vibratory"), "{text}");
}

#[test]
fn the_same_music_asked_for_again_is_not_the_right_one() {
    let (_dir, mut d, _updates, commands) = daemon();
    let (tx, rx) = mpsc::channel();
    d.tx = tx;
    let (play, played) = mpsc::channel();
    d.decisions = Some(crate::decisions::Router::scripted(
        Arc::new(move |_, method, params| {
            Ok(match method {
                "media.status" => json!({"players":[],"active":null}),
                "music.providers" => json!({"default":"tidal","providers":[
                    {"available":true,"features":["play","search"],"name":"tidal","player":"tidal"}]}),
                "music.play" => {
                    play.send(params["ref"].clone()).unwrap();
                    json!({"now":{"display":"Money"}})
                }
                _ => json!({"tracks":{"items":[
                    {"kind":"track","title":"Money","display":"Money","ref":"tidal:track:5"}]}}),
            })
        }),
        |_| {
            &[
                ("source", "sound"),
                ("sound_op", "named_play"),
                ("kind_0", "track"),
                ("first_0", "Money"),
                ("last_0", "Money"),
            ]
        },
    ));
    d.input(Input::Activate);
    d.tick(Instant::now());
    let say = |d: &mut Daemon, id: &str, text: &str| {
        d.session_event(SessionEvent::UserSpeaking, Instant::now(), false);
        d.session_event(SessionEvent::UserTurn(text.into()), Instant::now(), false);
        d.delegation(id.into(), text.into());
    };
    say(&mut d, "one", "Включи Money");
    assert_eq!(finish(&mut d, &rx, "one"), "Включаю Money.");
    assert_eq!(played.try_recv().unwrap(), "tidal:track:5");

    let again = "Я просил Money";
    say(&mut d, "two", again);
    poll_while(&mut d, |d| d.deciding.is_some());
    assert!(played.try_recv().is_err());
    assert!(frame(&commands)["text"]
        .as_str()
        .unwrap()
        .starts_with(again));
}
