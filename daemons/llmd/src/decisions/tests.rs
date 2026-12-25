//! The model is replaced by a short script of its answers. The rest is real:
//! the questions, the checks of the answers and the targets made from them.
use super::*;
use api::Intent::*;
use serde_json::{json, Value};

mod home;
mod language;
mod playback;
mod routing;
mod schedule;

type Script = [(&'static str, &'static str)];

/// The answers to all questions of this request. Those that the script does
/// not mention get the answer of an ordinary request that has no such detail.
fn answers(body: &Value, script: &Script) -> Value {
    const ORDINARY: &[&str] = &[
        "_none",
        "none",
        "unspecified",
        "same",
        "daily",
        "0",
        "one",
        "now",
        "do",
        "here",
        "no",
        "auto",
        "end",
        "off",
        "any",
        "other",
    ];
    let questions = body["questions"].as_array().unwrap();
    let answers = questions.iter().map(|question| {
        let choices = question["choices"].as_array().unwrap();
        // The API rejects a single choice.
        assert!(choices.len() > 1, "{question}");
        let name = question["name"].as_str().unwrap();
        let scripted = script.iter().find(|(n, _)| *n == name).map(|(_, v)| v);
        let choice = scripted.or_else(|| {
            let mut ordinary = ORDINARY.iter();
            ordinary.find(|v| choices.iter().any(|c| c["value"] == **v))
        });
        json!({"name":name,"type":"choice","choice":choice.unwrap_or_else(|| panic!("{name}"))})
    });
    json!({"answers":answers.collect::<Vec<_>>()})
}

fn reply(body: &Value, script: &Script) -> Result<natural::Decision, &'static str> {
    Ok(serde_json::from_value(answers(body, script)).unwrap())
}

fn understand(
    text: &str,
    open: &open::Open,
    script: &Script,
    devices: Option<Vec<Value>>,
) -> Result<Selection, &'static str> {
    let mut plan = natural::Plan::new(text, open.period);
    if open.earlier.as_ref().is_some_and(Earlier::question) {
        plan.ask(open::title_question());
    }
    open::choose(&plan, text, open, |body| reply(body, script), || devices)
}

impl Router {
    /// `script` gives the answers of the model for a request.
    pub(crate) fn scripted(
        device: DeviceCall,
        script: impl Fn(&str) -> &'static Script + Send + Sync + 'static,
    ) -> Self {
        Self {
            device,
            classify: Arc::new(move |text, ask| match ask {
                Ask::Open(open) => understand(text, open, script(text), None),
                Ask::Named(..) => Ok(Selection::Named(None)),
            }),
        }
    }
}

/// None of the names in the catalog fits.
fn nobody() -> music::Choose {
    Arc::new(|_, _, _| None)
}

fn prepare(target: Target, intent: Intent, device: &DeviceCall) -> Option<Action> {
    Action::prepare(&target, intent, device, &nobody())
}

#[test]
fn the_speaker_reports_the_state_that_it_really_has() {
    let device: DeviceCall = Arc::new(|_, method, p| match method {
        "ambient.set" => {
            assert_eq!(p, json!({"on":true}));
            Ok(json!({"on":true,"dnd":true,"output":"device"}))
        }
        "volume.get" => Ok(json!({"level":35,"muted":true})),
        "volume.set" | "dnd.set" => Ok(p),
        "volume.step" => Ok(json!({"level":43 + p["steps"].as_i64().unwrap()})),
        _ => panic!("unexpected {method}"),
    });
    let fact = Target::Answer(lights::Room::Here, None);
    for (target, intent, expected) in [
        (Target::Plain, StripOn, "останется тёмной"),
        (Target::Plain, DndOn, "включён"),
        (Target::Plain, DndOff, "выключен"),
        (Target::Plain, Louder, "Громкость 44%."),
        (Target::Plain, Quieter, "Громкость 42%."),
        (fact, Volume, "Громкость 35%. Звук отключён."),
        (Target::Level(20), VolumeSet, "Громкость 20%."),
        (Target::LevelBy(10), VolumeSet, "Громкость 45%."),
        (Target::LevelBy(-50), VolumeSet, "Громкость 0%."),
        (Target::LevelBy(90), VolumeSet, "Громкость 100%."),
    ] {
        let said = prepare(target, intent, &device).unwrap().execute(&device);
        assert!(said.unwrap().contains(expected), "{intent:?}");
    }
}

#[test]
fn the_strip_and_the_ring_have_settings_of_their_own() {
    use lighting::Setting;
    let (tx, rx) = mpsc::channel();
    let device: DeviceCall = Arc::new(move |service, method, args| {
        tx.send((service.to_owned(), method.to_owned(), args.clone()))
            .unwrap();
        Ok(match method {
            "ring.music" => args,
            _ => {
                json!({"on":true,"effect":"static","brightness":0.32,"dnd":false,"output":"device"})
            }
        })
    });
    let blue = json!({"color":[0,0,255,0],"effect":"static","brightness":0.32});
    for (setting, service, method, args) in [
        (
            Setting::Strip(blue.clone()),
            "ambilightd",
            "ambient.set",
            blue,
        ),
        (
            Setting::Cycle,
            "ambilightd",
            "ambient.next_effect",
            Value::Null,
        ),
        (
            Setting::Ring("polar"),
            "maind",
            "ring.music",
            json!({"style":"polar"}),
        ),
        (
            Setting::Ring("off"),
            "maind",
            "ring.music",
            json!({"style":"off"}),
        ),
    ] {
        let action = prepare(Target::Lighting(setting), AdjustStrip, &device).unwrap();
        assert!(rx.try_recv().is_err());
        assert!(action.execute(&device).is_some());
        let expected = (service.to_owned(), method.to_owned(), args);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [expected]);
    }
}
