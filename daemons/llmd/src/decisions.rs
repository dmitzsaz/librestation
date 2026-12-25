//! Fast voice requests. The model names what is asked for, from closed lists.
//! The station resolves the targets, checks them and carries the command out.
//! Anything else goes to the thinker. There is one path for every wording: no
//! grammar and no lists of phrases.
mod action;
mod alarm;
mod api;
mod clock;
mod device;
pub(super) mod forecast;
mod home;
mod lighting;
mod lights;
mod music;
mod natural;
mod open;
mod query;
mod schedule;
mod target;

use crate::thinker::DeviceCall;
use action::Action;
use api::{Client, Intent, Selection};
pub(super) use natural::Earlier;
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use target::Target;

/// Music was asked for, but the catalog has no clear match.
pub(super) const UNKNOWN_MUSIC: &str = "unknown_music";
/// Music was asked for, but it is not clear which.
pub(super) const UNCLEAR_MUSIC: &str = "unclear_music";
/// A change must see the state that the running command leaves.
pub(super) const BUSY: &str = "busy_action";

/// Local services answer sooner than this.
const DISCOVERY: Duration = Duration::from_millis(850);
/// For one call of the model.
const CLASSIFY: Duration = Duration::from_millis(3000);
/// 95 of 100 answers arrive sooner. Later than this, send a duplicate.
const HEDGE: Duration = Duration::from_millis(500);
const ATTEMPTS: usize = 3;
/// For the whole request.
const BUDGET: Duration = Duration::from_millis(4500);

type Outcome = Result<Command, &'static str>;
type Classify = dyn Fn(&str, &Ask) -> Result<Selection, &'static str> + Send + Sync;

/// A question to the model.
enum Ask {
    /// What does the request want?
    Open(open::Open),
    /// Which of these names does it mean? With what they are names of.
    Named(&'static str, Vec<String>),
}

/// One request, and what it may refer to.
#[derive(Default)]
pub(super) struct Heard {
    pub text: String,
    /// The final transcript of the same turn, if it is there in time.
    pub spoken: Option<String>,
    /// Another command is still running.
    pub busy: bool,
    /// The forecast of the previous turn.
    pub previous: Option<forecast::Request>,
    pub earlier: Option<Earlier>,
    /// "alarm clock" or "timer", if it is ringing now.
    pub ringing: Option<&'static str>,
}

/// Never send an agent envelope or credentials to the model.
fn open_input(text: &str) -> bool {
    crate::routing_log::safe_text(text)
        && !text.contains(['_', '{', '}', '[', ']'])
        && text.chars().any(char::is_alphabetic)
}

pub(super) struct Router {
    classify: Arc<Classify>,
    device: DeviceCall,
}

impl Router {
    pub(super) fn new(
        agent: ureq::Agent,
        path: &str,
        device: DeviceCall,
    ) -> Result<Self, &'static str> {
        let key =
            std::fs::read_to_string(path).map_err(|_| "cannot read Decisions API key file")?;
        let client = Client::new(agent, key)?;
        Ok(Self {
            device,
            classify: Arc::new(move |text, ask| client.classify(text, ask)),
        })
    }

    /// Open the connection and load the choice lists while the voice session
    /// connects. A real request does both. Its answer is discarded.
    pub(super) fn warm_up(&self) {
        let classify = self.classify.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let result = classify("Привет", &Ask::Open(open::Open::default()));
            log::info!(
                "decisions: preconnect_ms={} connected={}",
                start.elapsed().as_millis(),
                !matches!(result, Err("network_error" | "network_timeout"))
            );
        });
    }

    /// "Нет доступа к библиотеке": the thinker gave up on music that the
    /// catalog has. The words of a refusal differ, so ask the model.
    pub(super) fn refusal(&self) -> impl Fn(&str, &str) -> bool + Send + 'static {
        let classify = self.classify.clone();
        move |request, reply| {
            // The beginning is enough, and the model takes no long texts.
            let reply: Vec<_> = reply.split_whitespace().collect();
            let reply: String = reply.join(" ").chars().take(240).collect();
            if ![request, &reply]
                .into_iter()
                .all(crate::routing_log::safe_text)
            {
                return false;
            }
            let names = vec!["The reply refuses to play the wanted music".to_owned()];
            let about = format!("The user: {request}\nThe speaker: {reply}");
            let answer = classify(&about, &Ask::Named(music::REFUSAL, names));
            answer == Ok(Selection::Named(Some(0)))
        }
    }

    /// None if the model must not see this text.
    pub(super) fn start(&self, id: &str, heard: Heard) -> Option<Pending> {
        if !open_input(&heard.text) {
            return None;
        }
        let (tx, result) = mpsc::channel();
        let pending = Pending {
            id: id.into(),
            text: heard.text.clone(),
            start: Instant::now(),
            times: Arc::default(),
            result,
        };
        let work = Work {
            classify: self.classify.clone(),
            device: self.device.clone(),
            times: pending.times.clone(),
        };
        std::thread::spawn(move || {
            let _ = tx.send(work.decide(heard));
        });
        Some(pending)
    }
}

/// How long the two halves of the work took, for the log.
#[derive(Default)]
struct Times {
    classification: OnceLock<Duration>,
    discovery: OnceLock<Duration>,
}

struct Work {
    classify: Arc<Classify>,
    device: DeviceCall,
    times: Arc<Times>,
}

impl Work {
    fn decide(self, heard: Heard) -> Outcome {
        let request = heard.text.trim();
        let bare = |s: &str| s.trim().trim_end_matches(['.', '?', '!']).to_owned();
        let spoken = heard.spoken.as_deref();
        let input = match spoken.filter(|s| open_input(s) && bare(s) != bare(request)) {
            Some(spoken) => natural::paired(request, spoken),
            None => request.to_owned(),
        };
        let ask = Ask::Open(open::Open {
            period: heard.previous.as_ref().map(|r| r.period),
            earlier: heard.earlier,
            ringing: heard.ringing,
        });
        let start = Instant::now();
        let until = start + BUDGET;
        let selected = (self.classify)(&input, &ask);
        let _ = self.times.classification.set(start.elapsed());
        let commands = match selected? {
            Selection::Commands(commands) => commands,
            Selection::Forecast {
                mut request,
                same_period,
            } => {
                if let Some(last) = &heard.previous {
                    request.inherit(last, same_period);
                }
                return Ok(Command {
                    intents: vec![Intent::Weather],
                    action: Action::Forecast(request),
                    key: None,
                    device: self.device,
                });
            }
            Selection::Named(_) => return Err("invalid_answer"),
        };
        let writes = commands.iter().any(|(_, intent)| !open::read(*intent));
        if writes && heard.busy {
            return Err(BUSY);
        }
        if let [(_, first), (then, second)] = &commands[..] {
            if depends(*first, then, *second) {
                return Err("needs_order");
            }
        }
        let start = Instant::now();
        let action = self.prepare(request, &commands, until);
        let _ = self.times.discovery.set(start.elapsed());
        Ok(Command {
            intents: commands.iter().map(|(_, intent)| *intent).collect(),
            action: action?,
            key: writes.then(|| format!("{commands:?}")),
            device: self.device,
        })
    }

    /// Nothing changes yet, so the lookups can overlap.
    fn prepare(
        &self,
        request: &str,
        commands: &[(Target, Intent)],
        until: Instant,
    ) -> Result<Action, &'static str> {
        let failed = Arc::new(OnceLock::new());
        let choose: music::Choose = {
            let (classify, failed) = (self.classify.clone(), failed.clone());
            let request = request.to_owned();
            Arc::new(move |what, heard, names| {
                if Instant::now() >= until {
                    return None;
                }
                let text = format!("{request}\nThe words in question: {heard}");
                match classify(&text, &Ask::Named(what, names.to_vec())) {
                    Ok(Selection::Named(picked)) => picked,
                    Ok(_) => None,
                    Err(reason) => {
                        let _ = failed.set(reason);
                        None
                    }
                }
            })
        };
        let prepare = |(target, intent): &(Target, Intent)| {
            let step = Action::prepare(target, *intent, &self.device, &choose)?;
            Some((*intent, step))
        };
        let steps = std::thread::scope(|scope| {
            let running: Vec<_> = commands
                .iter()
                .map(|command| scope.spawn(|| prepare(command)))
                .collect();
            let steps = running.into_iter().map(|step| step.join().ok()?);
            steps.collect::<Option<Vec<_>>>()
        });
        // Without the model it is not known that there is no such music.
        let network = || {
            let reason = failed.get().copied();
            reason.filter(|reason| reason.starts_with("network_"))
        };
        let Some(mut steps) = steps else {
            let music = |(target, _): &(Target, Intent)| matches!(target, Target::Playback(music::Request::Title(t)) if t.intent != Intent::Search);
            return Err(match network() {
                Some(reason) => reason,
                None if commands.iter().any(music) => UNKNOWN_MUSIC,
                None => "unavailable",
            });
        };
        // Ask first. Never carry out just a part of the request.
        let question = |(_, step): &(Intent, Action)| matches!(step, Action::Ask(..));
        if let Some(i) = steps.iter().position(question) {
            return match network() {
                Some(reason) => Err(reason),
                None => Ok(steps.swap_remove(i).1),
            };
        }
        match steps.len() {
            0 => Err("other"),
            1 => Ok(steps.remove(0).1),
            _ => Ok(Action::Sequence(steps)),
        }
    }
}

/// Both halves are prepared before the first one runs. The thinker works step
/// by step, so it gets a second half that needs what the first one leaves.
fn depends(first: Intent, then: &Target, second: Intent) -> bool {
    use Intent::*;
    match first {
        Play | NamedPlay | Next | Previous => match second {
            Like | Unlike | ShuffleOn | ShuffleOff | Repeat | RepeatOff | Restart | Forward
            | Back | Now | Queue => true,
            Enqueue => first == Play,
            _ => false,
        },
        LightsOn | LightsOff | AdjustLights => match then {
            Target::Lighting(lighting::Setting::Room(_, data)) => data["brightness_step"].is_i64(),
            _ => matches!(second, LightState | LitRooms),
        },
        VolumeSet | Louder | Quieter => second == Volume || matches!(then, Target::LevelBy(_)),
        _ => false,
    }
}

pub(super) struct Command {
    intents: Vec<Intent>,
    action: Action,
    /// The same for the same change, whatever the words were.
    key: Option<String>,
    device: DeviceCall,
}

impl Command {
    pub(super) fn forecast(&self) -> Option<&forecast::Request> {
        match &self.action {
            Action::Forecast(request) => Some(request),
            _ => None,
        }
    }

    pub(super) fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// The one song, album or artist that it starts.
    pub(super) fn music(&self) -> Option<String> {
        match &self.action {
            Action::Playback(plan) if self.intents == [Intent::NamedPlay] => Some(plan.music()),
            _ => None,
        }
    }

    /// It only tells a short fact.
    pub(super) fn is_fact(&self) -> bool {
        self.action.outcome() == "live_answer"
    }

    pub(super) fn run(self) -> crate::Answer {
        if let Action::Readings(text, readings) = self.action {
            return crate::Answer::Home(text, readings);
        }
        crate::Answer::Speak(self.action.execute(&self.device).unwrap_or_else(|| {
            log::warn!("decisions: action_unconfirmed");
            "Подтверждения нет. Повторять команду не буду.".into()
        }))
    }
}

/// A worker can only return a proposal. Dropping the receiver on a timeout or
/// a cancellation makes even a late one harmless.
pub(super) struct Pending {
    pub id: String,
    pub text: String,
    start: Instant,
    times: Arc<Times>,
    result: mpsc::Receiver<Outcome>,
}

impl Pending {
    pub(super) fn poll(&self, now: Instant) -> std::task::Poll<Outcome> {
        use std::task::Poll;
        if now.saturating_duration_since(self.start) >= BUDGET {
            return Poll::Ready(Err("timeout"));
        }
        match self.result.try_recv() {
            Ok(outcome) => Poll::Ready(outcome),
            Err(mpsc::TryRecvError::Disconnected) => Poll::Ready(Err("worker_failed")),
            Err(mpsc::TryRecvError::Empty) => Poll::Pending,
        }
    }

    pub(super) fn summary(&self, result: &Outcome) -> serde_json::Value {
        let (route, reason) = match result {
            Ok(command) => ("decisions", command.action.outcome()),
            Err(reason) if unavailable(reason).is_some() => ("unavailable", *reason),
            Err(reason) => ("thinker", *reason),
        };
        serde_json::json!({
            "route": route,
            "reason": reason,
            "intents": result.as_ref().map(|c| c.intents.as_slice()).unwrap_or_default(),
            "elapsed_ms": self.elapsed_ms(),
            "classification_ms": self.times.classification.get().map(Duration::as_millis),
            "discovery_ms": self.times.discovery.get().map(Duration::as_millis),
        })
    }

    pub(super) fn elapsed_ms(&self) -> u128 {
        self.start.elapsed().as_millis()
    }
}

/// What to say if the service is out of reach. The thinker uses the same
/// network, so do not start a second request there.
pub(super) fn unavailable(reason: &str) -> Option<&'static str> {
    match reason {
        "timeout" => Some("Не удалось вовремя обработать запрос. Запрос не выполнен."),
        "network_timeout" | "network_error" => {
            Some("Не удалось связаться с сервисом команд. Запрос не выполнен.")
        }
        _ => None,
    }
}

/// Only these calls are allowed in a check.
const READS: &[(&str, &str)] = &[
    ("mediad", "media.status"),
    ("mediad", "music.providers"),
    ("mediad", "music.queue"),
    ("mediad", "music.list"),
    ("mediad", "music.get"),
    ("mediad", "music.search"),
    ("maind", "alarm.list"),
    ("maind", "timer.list"),
    ("maind", "volume.get"),
    ("maind", "ring.music.get"),
    ("maind", "dnd.get"),
    ("maind", "geo.get"),
    ("ambilightd", "ambient.get"),
];

/// A phrase to check, with what comes before it.
#[derive(serde::Deserialize)]
struct Phrase {
    delegation: String,
    transcript: Option<String>,
    /// The previous phrase and the reply to it.
    asked: Option<(String, String)>,
    /// A reply of the thinker: does it refuse to play music?
    answered: Option<String>,
}

/// A silent measurement of the phrases on stdin, one per line. Never creates a
/// live session, submits to a thinker or executes a command. Does not print
/// the request or the inventory.
pub(super) fn check(cfg: &crate::Config, agent: ureq::Agent) -> Result<(), String> {
    use std::io::BufRead;
    let device: DeviceCall = Arc::new(|service, method, params| {
        if !READS.contains(&(service, method)) {
            return Err("probe".into());
        }
        let client = ls_ipc::Client::connect(ls_ipc::socket_path(service), |_| {}, || {})
            .map_err(|e| e.to_string())?;
        // The live service also waits longer for the music catalog.
        let timeout = match method {
            "music.search" | "music.list" | "music.get" => BUDGET,
            _ => DISCOVERY,
        };
        let result = client.call(method, params, timeout);
        result.map_err(|e| e.to_string())
    });
    let path = cfg
        .decisions_key_file
        .as_deref()
        .ok_or("missing decisions_key_file")?;
    let geo = device("maind", "geo.get", serde_json::Value::Null).unwrap_or_default();
    let place = crate::Place::from_geo(&geo);
    crate::station::set_home_zone(&geo);
    let router = Router::new(agent, path, device)?;
    for line in std::io::stdin().lock().lines() {
        // Tabs separate the turns of one conversation.
        let mut previous = None;
        for raw in line.map_err(|e| e.to_string())?.split('\t') {
            let phrase = if raw.trim_start().starts_with('{') {
                serde_json::from_str(raw).map_err(|e| e.to_string())?
            } else {
                Phrase {
                    delegation: raw.to_owned(),
                    transcript: None,
                    asked: None,
                    answered: None,
                }
            };
            if let Some(reply) = phrase.answered {
                let refused = router.refusal()(&phrase.delegation, &reply);
                println!("{}", serde_json::json!({ "refused": refused }));
                continue;
            }
            let earlier = phrase
                .asked
                .filter(|(user, reply)| [user, reply].iter().all(|s| open_input(s)));
            let heard = Heard {
                text: phrase.delegation,
                spoken: phrase.transcript,
                previous: previous.take(),
                earlier: earlier.map(|(user, reply)| Earlier { user, reply }),
                ..Default::default()
            };
            let Some(pending) = router.start("check", heard) else {
                println!(r#"{{"route":"thinker","reason":"unsupported_form"}}"#);
                continue;
            };
            let result = loop {
                if let std::task::Poll::Ready(result) = pending.poll(Instant::now()) {
                    break result;
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            let mut summary = pending.summary(&result);
            if let Some(request) = result.as_ref().ok().and_then(Command::forecast) {
                let mut request = request.clone();
                request.local(&place);
                summary["located"] = serde_json::json!(request.located());
                summary["period"] = serde_json::json!(request.period);
                summary["window"] = serde_json::json!(request.window);
                summary["current"] = serde_json::json!(request.current);
                summary["rain_protection"] = serde_json::json!(request.rain_protection);
                previous = Some(request);
            }
            println!("{summary}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
