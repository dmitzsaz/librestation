use super::super::alarm as alarms;
use super::*;
use crate::timer::Direct;
use clock::{Change, Clock};
use forecast::Period::*;

fn plan(clock: Clock, device: &DeviceCall) -> Action {
    prepare(Target::Clock(clock), AlarmSet, device).unwrap()
}

fn at(time: &str) -> jiff::civil::Time {
    time.parse().unwrap()
}

fn edit(from: Option<&str>, change: Change) -> Clock {
    Clock::Edit {
        from: from.map(at),
        change,
    }
}

fn alarm(id: u64, time: &str, enabled: bool) -> Value {
    json!({"id":id,"time":time,"enabled":enabled,"label":"weekday","weekdays":["mon","fri"],
        "next_local":format!("2026-04-05 {time}"),"next_at_ms":1000+id})
}

/// The station with these alarms and timers, and the changes it has got.
fn station(alarms: Value, timers: Value) -> (DeviceCall, mpsc::Receiver<(String, Value)>) {
    let (tx, rx) = mpsc::channel();
    let device: DeviceCall = Arc::new(move |service, method, p| {
        assert_eq!(service, "maind");
        if method == "alarm.list" {
            return Ok(json!({"alarms":alarms,"ringing":[],"local_now":"2026-04-04 06:00"}));
        }
        if method == "timer.list" {
            return Ok(json!({"timers":timers,"ringing":null}));
        }
        tx.send((method.to_owned(), p.clone())).unwrap();
        Ok(match method {
            "timer.cancel" => json!({"cancelled":[{"id":p["id"]}]}),
            "timer.start" => json!({"id":4,"duration_ms":p["seconds"].as_u64().unwrap()*1000}),
            "alarm.delete" => json!({"deleted":true}),
            "alarm.set" => {
                let known = alarms
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|a| a["id"] == p["id"]);
                let new = json!({"id":30,"enabled":true,"weekdays":[]});
                let mut row = known.cloned().unwrap_or(new);
                for (key, value) in p.as_object().unwrap() {
                    row[key] = value.clone();
                }
                row["next_local"] = json!(format!("2026-04-05 {}", row["time"].as_str().unwrap()));
                row
            }
            _ => panic!("unexpected {method}"),
        })
    });
    (device, rx)
}

#[test]
fn one_alarm_changes_and_keeps_its_days_and_label() {
    const WORKDAYS: &[&str] = &["mon", "tue", "wed", "thu", "fri"];
    let alarms = json!([alarm(7, "07:30", true), alarm(8, "09:30", false)]);
    let (device, writes) = station(alarms, json!([]));
    let set = |time, date| Clock::Set {
        time: at(time),
        date,
    };
    for (clock, params, said) in [
        (
            edit(None, Change::Enabled(false)),
            json!({"id":7,"enabled":false}),
            "07:30 выключен",
        ),
        (
            edit(Some("09:30"), Change::Enabled(true)),
            json!({"id":8,"enabled":true}),
            "включён",
        ),
        (
            edit(Some("07:30"), Change::At(at("08:15"))),
            json!({"id":7,"time":"08:15"}),
            "перенесён",
        ),
        (
            set("07:30", Some("tomorrow")),
            json!({"time":"07:30","date":"tomorrow"}),
            "поставлен",
        ),
        (set("07:00", None), json!({"time":"07:00"}), "поставлен"),
        (
            Clock::Repeat(at("08:00"), WORKDAYS),
            json!({"time":"08:00","weekdays":WORKDAYS}),
            "Повтор включён",
        ),
    ] {
        let action = plan(clock, &device);
        assert!(writes.try_recv().is_err());
        let reply = action.execute(&device).unwrap();
        assert!(reply.contains(said), "{reply}");
        let written: Vec<_> = writes.try_iter().collect();
        assert_eq!(written, [("alarm.set".to_owned(), params)]);
    }
    let deleted = plan(Clock::Delete(at("09:30")), &device).execute(&device);
    assert_eq!(deleted.as_deref(), Some("Будильник удалён."));
    let written: Vec<_> = writes.try_iter().collect();
    assert_eq!(written, [("alarm.delete".to_owned(), json!({"id":8}))]);
}

#[test]
fn a_missing_ambiguous_or_changed_alarm_is_left_alone() {
    let off = |from| edit(from, Change::Enabled(false));
    let later = |from| edit(from, Change::At(at("08:00")));
    let seven = Some("07:30");
    let (none, _writes) = station(json!([]), json!([]));
    for clock in [off(seven), later(None), Clock::Delete(at("07:30"))] {
        assert_eq!(plan(clock, &none).outcome(), "no_matching_alarm");
    }
    // The time does not tell twins apart: the thinker sees their names and days.
    let twins = json!([alarm(1, "07:30", true), alarm(2, "07:30", true)]);
    let (device, _writes) = station(twins, json!([]));
    assert_eq!(plan(later(None), &device).outcome(), "clarify_alarm");
    for clock in [off(seven), Clock::Delete(at("07:30"))] {
        assert!(prepare(Target::Clock(clock), AlarmSet, &device).is_none());
    }
    // Only one of these can still ring.
    let old = json!([alarm(1, "07:30", false), alarm(2, "07:30", true)]);
    let (device, writes) = station(old, json!([]));
    plan(Clock::Delete(at("07:30")), &device).execute(&device);
    assert_eq!(writes.try_recv().unwrap().1, json!({"id":2}));
    let (device, _writes) = station(json!([alarm(1, "07:30", true)]), json!([]));
    let on = edit(seven, Change::Enabled(true));
    assert_eq!(plan(on, &device).outcome(), "already_set");

    let mut once = alarm(4, "07:30", true);
    once["weekdays"] = json!([]);
    once["next_local"] = json!("2026-04-04 07:30");
    let (device, writes) = station(json!([once]), json!([]));
    let today = Clock::Set {
        time: at("05:00"),
        date: Some("today"),
    };
    assert_eq!(plan(today, &device).outcome(), "past_time");
    // It would ring on another day than the one it was set for.
    assert_eq!(
        plan(edit(None, Change::At(at("05:00"))), &device).outcome(),
        "past_time"
    );
    let moved = plan(edit(None, Change::At(at("08:00"))), &device);
    moved.execute(&device).unwrap();
    let params = json!({"id":4,"time":"08:00","date":"2026-04-04"});
    assert_eq!(writes.try_recv().unwrap(), ("alarm.set".to_owned(), params));

    // Another alarm has appeared meanwhile. That is no obstacle.
    let off = || plan(edit(None, Change::Enabled(false)), &device);
    let stale = [off(), off()];
    let (more, written) = station(json!([once, alarm(5, "08:30", true)]), json!([]));
    let (changed, untouched) = station(json!([alarm(4, "09:30", true)]), json!([]));
    let [first, second] = stale;
    assert!(first.execute(&more).unwrap().contains("выключен"));
    assert_eq!(written.try_iter().count(), 1);
    assert!(second.execute(&changed).unwrap().contains("изменилось"));
    assert_eq!(untouched.try_iter().count(), 0);
}

#[test]
fn turning_off_what_rings_does_not_touch_the_schedule() {
    let device: DeviceCall = Arc::new(|_, method, _| {
        Ok(match method {
            "alarm.list" => json!({"alarms":[alarm(1, "07:30", true), alarm(2, "09:00", true)],
                "ringing":[1],"local_now":"2026-04-04 07:30"}),
            _ => json!({"timers":[{"id":4,"duration_ms":300000}],"ringing":{"id":3}}),
        })
    });
    let dismissed = |clock| prepare(Target::Clock(clock), AlarmDisable, &device);
    for clock in [
        edit(None, Change::Enabled(false)),
        edit(Some("07:30"), Change::Enabled(false)),
    ] {
        assert!(matches!(
            dismissed(clock),
            Some(Action::Timer(Direct::AlarmDismiss))
        ));
    }
    for clock in [
        edit(Some("09:00"), Change::Enabled(false)),
        edit(None, Change::At(at("08:00"))),
        Clock::Delete(at("07:30")),
    ] {
        assert!(dismissed(clock).is_none());
    }
    let cancel = dismissed(Clock::Cancel(None));
    assert!(matches!(cancel, Some(Action::Timer(Direct::TimerDismiss))));
    // This one names another countdown.
    let named = dismissed(Clock::Cancel(Some(300)));
    assert!(matches!(named, Some(Action::CancelTimer(4))));
}

#[test]
fn a_timer_is_told_apart_by_its_full_length() {
    let five = json!({"id":42,"duration_ms":300_000,"remaining_ms":61_001});
    let (device, writes) = station(json!([]), json!([five]));
    plan(Clock::Start(80), &device).execute(&device).unwrap();
    let started = ("timer.start".to_owned(), json!({"seconds":80,"label":null}));
    assert_eq!(writes.try_recv().unwrap(), started);
    let left = plan(Clock::Remaining(None), &device)
        .execute(&device)
        .unwrap();
    assert!(left.contains("1 мин 2 с"), "{left}");

    let one = json!({"id":43,"duration_ms":60_000});
    let (device, writes) = station(json!([]), json!([five, one]));
    assert_eq!(
        plan(Clock::Cancel(None), &device).outcome(),
        "clarify_timer"
    );
    assert_eq!(
        plan(Clock::Cancel(Some(120)), &device).outcome(),
        "no_timer"
    );
    assert!(writes.try_recv().is_err());
    let done = plan(Clock::Cancel(Some(60)), &device).execute(&device);
    assert_eq!(done.as_deref(), Some("Таймер отменён."));
    let written: Vec<_> = writes.try_iter().collect();
    assert_eq!(written, [("timer.cancel".to_owned(), json!({"id":43}))]);
}

fn said(action: Option<Action>) -> String {
    match action {
        Some(Action::Reply(_, text)) => text,
        other => panic!("{:?}", other.map(|a| a.outcome())),
    }
}

#[test]
fn the_alarms_of_a_day_follow_repeats_and_the_clock_change() {
    let zone = jiff::tz::TimeZone::get("Europe/Berlin").unwrap();
    let first = "2026-03-28T01:30:00Z".parse::<jiff::Timestamp>().unwrap();
    let ms = first.as_millisecond();
    let snapshot = json!({"ringing":[], "local_now":"2026-03-28 01:45", "alarms":[
        {"time":"02:30","enabled":true,"next_local":"2026-03-28 02:30","next_at_ms":ms,"weekdays":["sat","sun"]},
        {"time":"01:50","enabled":false,"next_local":"2026-03-28 01:50","next_at_ms":1},
        {"time":"06:00","enabled":true,"next_local":"2026-03-28 06:00","next_at_ms":ms+12_600_000,"weekdays":[]},
        {"time":"07:10","enabled":true,"next_local":"2026-03-29 07:10","next_at_ms":ms+99_600_000,"weekdays":[]}
    ]});
    // There is no 02:30 in the night when the clocks go forward.
    for day in [Tomorrow, Sunday] {
        let text = said(alarms::on_day(&snapshot, day, Some(&zone)));
        assert!(
            text.contains("29.03") && text.contains("03:30, 07:10"),
            "{text}"
        );
        assert!(!text.contains("06:00"), "{text}");
    }
    let today = said(alarms::on_day(&snapshot, Today, None));
    assert!(
        today.contains("02:30, 06:00") && !today.contains("01:50"),
        "{today}"
    );
    let later = said(alarms::on_day(&snapshot, DayAfterTomorrow, None));
    assert!(later.contains("звонков нет"));
    // Without the right time zone the repeat is not known.
    assert!(alarms::on_day(&snapshot, Tomorrow, None).is_none());
    let utc = jiff::tz::TimeZone::UTC;
    assert!(alarms::on_day(&snapshot, Tomorrow, Some(&utc)).is_none());
}

#[test]
fn the_time_to_the_alarm_is_the_time_that_will_pass() {
    use alarms::next;
    let now = "2026-03-29T00:45:00Z".parse::<jiff::Timestamp>().unwrap();
    let ms = now.as_millisecond();
    let mut snapshot = json!({"ringing":[], "alarms":[
        {"enabled":false,"next_at_ms":ms+30_000},
        {"enabled":true,"next_local":"2026-03-29 03:15","next_at_ms":ms+1_799_999}
    ]});
    // By the clock on the wall it would be an hour and a half.
    assert!(said(next(&snapshot, Some(now))).contains("30 мин"));
    assert!(said(next(&snapshot, None)).contains("29.03 в 03:15"));
    snapshot["alarms"][1]["next_at_ms"] = json!(ms + 21_201);
    assert!(said(next(&snapshot, Some(now))).contains("22 с"));
    snapshot["alarms"] = json!([]);
    assert!(said(next(&snapshot, Some(now))).contains("Нет активных"));
    snapshot["ringing"] = json!([1]);
    assert!(next(&snapshot, Some(now)).is_none());
}
