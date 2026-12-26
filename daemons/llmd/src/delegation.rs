//! Route a voice delegation once. Keep the built-in thinker available while
//! an optional external backend connects, changes profile or goes offline.
use crate::decisions::{self, forecast, Earlier, Heard, Pending};
use crate::voice_request::Waiting;
use crate::{external, persona, thinker, timer, Answer, Channel, Daemon, Input, Msg, Turn};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Commands that wait for the running one.
const QUEUE: usize = 4;
/// A correction waits for the thinker, which may take a minute.
const QUEUED: Duration = Duration::from_secs(65);
/// Who asks for the same music again so soon has got something else.
const AGAIN: Duration = Duration::from_secs(180);

const DUPLICATE: &str =
    "Duplicate request in the same turn. Wait for or use the original result. Do not retry.";
/// The user has said something else since then.
pub(super) const OVERTAKEN: &str = "Superseded request. Say nothing about it. If another request is still running, wait for its result.";
const SUPERSEDED: &str = "Superseded weather lookup. Wait for the active result.";

/// The last forecast. The next turn may change its place or its day.
pub(super) struct Recent {
    request: forecast::Request,
    seq: usize,
    turn: usize,
    at: Instant,
}

impl Daemon {
    pub(super) fn thinker_status(&self) -> Value {
        let mut status = if let Some(backend) = &self.external {
            backend.status()
        } else {
            let backend = self.thinker.as_ref().map(|_| "codex");
            json!({"backend":backend, "active_backend":backend, "fallback":false})
        };
        status["decisions"] = json!(self.decisions.as_ref().map(|_| self.cfg.decisions.service));
        status
    }

    pub(super) fn reload_thinker(&mut self) -> Result<Value, String> {
        let local = self.thinker.as_ref().ok_or("thinker requires gpt-live")?;
        if self.session.is_some() {
            self.reload_after_session = true;
            return Ok(json!({"reload":"after_session"}));
        }
        self.reload_after_session = false;
        // Never keep a previously paired agent active on a failed profile change.
        self.external = None;
        let result = external::load(local.device.clone()).map(|backend| self.external = backend);
        self.api.emit("thinker.changed", Value::Null);
        result.map(|_| self.thinker_status())
    }

    pub(super) fn new_turn(&mut self) {
        if let Some(backend) = &mut self.external {
            backend.new_turn();
        }
    }

    pub(super) fn think(&mut self, id: Option<String>, text: String) {
        self.weather.request(&text);
        self.input(Input::DelegationStarted);
        let Some(id) = id else {
            return self.ask_thinker(None, text, "typed");
        };
        if let Some(command) = timer::Direct::parse(&text) {
            log::info!(
                "decisions: session={} seq={} route=direct reason=clock_protocol",
                self.gen,
                self.seq(&id)
            );
            self.new_turn();
            let device = self.thinker.as_ref().map(|t| t.device.clone());
            return self.run_command(id, move || {
                Answer::Speak(match device {
                    Some(device) => command.run(&device),
                    None => "Нет связи с устройством.".into(),
                })
            });
        }
        if self.decisions.is_none() {
            return self.ask_thinker(Some(id), text, "disabled");
        }
        let busy = self.assistant.delegations() != 1;
        if busy && self.reading.is_some() {
            self.new_turn();
            return self.defer(id, text);
        }
        let paired = !busy && self.routing.only_request();
        if paired && self.voice_request.waiting_for_final(self.user_turn_open) {
            // An operation may run as soon as the delegation alone is
            // classified. A forecast waits for the transcript.
            self.early = self.route(&id, &text, false, None);
            if self.early.is_some() {
                return self.voice_request.hold(id, text);
            }
        }
        let spoken = paired
            .then(|| self.voice_request.take(Instant::now()))
            .flatten();
        self.decide(id, text, busy, spoken);
    }

    fn route(&self, id: &str, text: &str, busy: bool, spoken: Option<String>) -> Option<Pending> {
        let recent = self.recent.as_ref().filter(|r| {
            self.routing.turn() <= r.turn + 1 && r.at.elapsed() < Duration::from_secs(45)
        });
        let heard = Heard {
            text: text.to_owned(),
            spoken,
            busy,
            previous: recent.map(|r| r.request.clone()),
            earlier: self.earlier(),
            ringing: if self.alarm_ringing {
                Some("alarm clock")
            } else {
                self.timer_ringing.map(|_| "timer")
            },
        };
        self.decisions.as_ref()?.start(id, heard)
    }

    /// The previous exchange, or a request that has no reply yet: "в Лондоне"
    /// can be said before the forecast is there.
    fn earlier(&self) -> Option<Earlier> {
        let deciding = self.deciding.as_ref().map(|p| (&p.id, &p.text));
        let forecast = self.forecast.as_ref().map(|f| (&f.id, &f.text));
        let before = |id: &str| {
            let turn = self.routing.turn_of(id);
            turn.is_some_and(|turn| turn < self.routing.turn())
        };
        let running = deciding.into_iter().chain(forecast);
        match running.into_iter().find(|(id, _)| before(id)) {
            Some((_, text)) => Some(Earlier {
                user: text.clone(),
                reply: String::new(),
            }),
            None => Earlier::last(&self.history),
        }
    }

    pub(super) fn stop_waiting(&mut self, waiting: Waiting, spoken: Option<String>) {
        let early = self.early.take();
        // Without a transcript this very text is being classified already.
        match early.filter(|_| spoken.is_none()) {
            Some(p) => {
                self.new_turn();
                self.deciding = Some(p);
            }
            None => self.decide(waiting.id, waiting.text, false, spoken),
        }
    }

    /// While another command is running, only a question gets its answer.
    fn decide(&mut self, id: String, text: String, busy: bool, spoken: Option<String>) {
        let Some(pending) = self.route(&id, &text, busy, spoken) else {
            return self.ask_thinker(Some(id), text, "unsupported_form");
        };
        self.new_turn();
        if busy {
            self.reading = Some(pending);
        } else {
            self.deciding = Some(pending);
        }
    }

    /// Wait for the running command, then look at the state that it has left.
    fn defer(&mut self, id: String, text: String) {
        if self.deferred.len() >= QUEUE {
            self.record_failure(&id, "queue_full");
            return self.say(id, "Слишком много одновременных команд. Эту не выполняю.");
        }
        // Keep the order in which the commands were spoken.
        let seq = self.seq(&id);
        let later = |(other, ..): &(String, String, Instant)| self.seq(other) > seq;
        let at = self.deferred.iter().position(later);
        let at = at.unwrap_or(self.deferred.len());
        self.deferred.insert(at, (id, text, Instant::now()));
        log::info!(
            "routing: session={} seq={seq} queued={}",
            self.gen,
            self.deferred.len()
        );
    }

    fn poll_deferred(&mut self, now: Instant) {
        let Some((_, _, start)) = self.deferred.front() else {
            return;
        };
        let age = now.saturating_duration_since(*start);
        let expired = age >= QUEUED;
        if !expired && self.assistant.delegations() as usize != self.deferred.len() {
            return;
        }
        let Some((id, text, _)) = self.deferred.pop_front() else {
            return;
        };
        log::info!(
            "routing: session={} seq={} queue_ms={} expired={expired}",
            self.gen,
            self.seq(&id),
            age.as_millis()
        );
        if expired {
            self.record_failure(&id, "queue_cancelled");
            self.say(
                id,
                "Предыдущий запрос ещё выполняется. Новую команду не запускал.",
            );
        } else {
            self.decide(id, text, false, None);
        }
    }

    fn seq(&self, id: &str) -> usize {
        self.routing.seq(id).unwrap_or(self.handled_ids.len())
    }

    fn say(&mut self, id: String, text: &str) {
        self.on_thought(self.gen, Some(id), Ok(Answer::Speak(text.into())));
    }

    /// The voice repeated a request after a short fact, so skip Decisions and
    /// let the thinker answer in full.
    pub(super) fn think_deeper(&mut self, id: String, text: String) {
        self.weather.request(&text);
        self.input(Input::DelegationStarted);
        self.ask_thinker(Some(id), text, "wants_more");
    }

    fn ask_thinker(&mut self, id: Option<String>, text: String, reason: &str) {
        log::info!(
            "decisions: session={} seq={} route=thinker reason={reason}",
            self.gen,
            self.handled_ids.len()
        );
        if let Some(id) = &id {
            self.journal_route(id, &json!({"route":"thinker","reason":reason}));
        }
        self.dispatch_thinker(id, text);
    }

    fn dispatch_thinker(&mut self, id: Option<String>, text: String) {
        if let Some(id) = id.clone().filter(|_| self.agent_busy()) {
            return self.defer(id, text);
        }
        if let Some(backend) = &mut self.external {
            if let Some(reply) = backend.dispatch(self.gen, id, &text, self.cancelled.clone()) {
                self.external_reply(reply);
            }
        } else {
            self.think_local(id, text, "");
        }
    }

    fn agent_busy(&self) -> bool {
        self.external.as_ref().is_some_and(|b| b.busy())
    }

    fn run_command(&self, id: String, run: impl FnOnce() -> Answer + Send + 'static) {
        let (tx, gen, cancelled) = (self.tx.clone(), self.gen, self.cancelled.clone());
        std::thread::spawn(move || {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = Ok(run());
            if !cancelled.load(Ordering::Acquire) {
                let _ = tx.send(Msg::Thought {
                    gen,
                    id: Some(id),
                    result,
                });
            }
        });
    }

    /// The voice must not wait for this request any more.
    pub(super) fn settle_silently(&mut self, id: &str, note: &str) {
        self.routing.result(self.gen, id, false, Instant::now());
        if let Some(session) = self.session.as_mut() {
            session.append(note, Channel::Silent, Some(id));
        }
        self.input(Input::DelegationDone);
    }

    /// The same words again in one turn. It is not a new request.
    pub(super) fn repeated(&mut self, id: &str) {
        if let Some(session) = self.session.as_mut() {
            session.append(DUPLICATE, Channel::Silent, Some(id));
        }
    }

    fn get_forecast(&mut self, id: String, text: String, mut request: forecast::Request) {
        request.local(&self.place);
        let seq = self.seq(&id);
        // A correction can be understood before the request that it corrects.
        if self.recent.as_ref().is_some_and(|r| r.seq > seq) {
            return self.settle_silently(&id, SUPERSEDED);
        }
        if let Some(old) = &self.forecast {
            if old.request.same_lookup(&request) || !request.located() {
                return self.settle_silently(&id, SUPERSEDED);
            }
        }
        // Dropping the old lookup drops its late answer too.
        if let Some(old) = self.forecast.take() {
            self.settle_silently(&old.id, SUPERSEDED);
        }
        self.recent = Some(Recent {
            request: request.clone(),
            seq,
            turn: self.routing.turn_of(&id).unwrap_or(self.routing.turn()),
            at: Instant::now(),
        });
        if !request.located() {
            return self.say(id, "Для какого города узнать погоду?");
        }
        let catalog = self.mcp.snapshot();
        if !catalog.forecast_available() {
            self.record_failure(&id, "forecast_unavailable");
            return self.say(id, "Сервис прогноза погоды сейчас недоступен.");
        }
        self.forecast = Some(forecast::Lookup::start(id, text, request, catalog));
    }

    fn poll_forecast(&mut self) {
        let Some(active) = &self.forecast else { return };
        let report = match active.result.try_recv() {
            Ok(answer) => answer,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => forecast::Report::Unavailable,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
        };
        let id = active.id.clone();
        self.forecast = None;
        match report {
            forecast::Report::Forecast(text) => {
                self.on_thought(self.gen, Some(id), Ok(Answer::Forecast(text)));
            }
            forecast::Report::Clarify => self.say(id, "Уточните название города и страну."),
            forecast::Report::Unavailable => {
                self.record_failure(&id, "forecast_unavailable");
                self.say(id, "Не удалось получить свежий прогноз.");
            }
        }
    }

    pub(super) fn poll_decisions(&mut self, now: Instant) {
        if let Some((p, result)) = ready(&mut self.early, now) {
            if result.as_ref().is_ok_and(|c| c.forecast().is_none())
                && self.voice_request.release(&p.id)
            {
                self.new_turn();
                self.complete_decision(p, result);
            }
        }
        if let Some(waiting) = self.voice_request.ready(now) {
            let spoken = self.voice_request.take(now);
            log::info!(
                "routing: session={} seq={} transcript={} join_ms={}",
                self.gen,
                self.seq(&waiting.id),
                spoken.is_some(),
                now.saturating_duration_since(waiting.start).as_millis()
            );
            self.stop_waiting(waiting, spoken);
        }
        self.poll_forecast();
        self.poll_deferred(now);
        if let Some((p, result)) = ready(&mut self.reading, now) {
            self.complete_decision(p, result);
        }
        if let Some((p, result)) = ready(&mut self.deciding, now) {
            self.complete_decision(p, result);
        }
    }

    fn complete_decision(&mut self, p: Pending, result: Outcome) {
        if matches!(result, Err(decisions::BUSY)) {
            return self.defer(p.id, p.text);
        }
        let summary = p.summary(&result);
        self.journal_route(&p.id, &summary);
        log::info!(
            "decisions: session={} seq={} {summary}",
            self.gen,
            self.seq(&p.id)
        );
        let command = match result {
            Ok(command) => command,
            Err(reason) => {
                if let Some(text) = decisions::unavailable(reason) {
                    return self.say(p.id, text);
                }
                if matches!(reason, decisions::UNKNOWN_MUSIC | decisions::UNCLEAR_MUSIC) {
                    self.find_music.insert(p.id.clone());
                }
                return self.dispatch_thinker(Some(p.id), p.text);
            }
        };
        if let Some(request) = command.forecast().cloned() {
            return self.get_forecast(p.id, p.text, request);
        }
        // The voice can ask for the same thing twice in different words.
        if command.key().is_some_and(|key| !self.routing.first(key)) {
            return self.settle_silently(&p.id, DUPLICATE);
        }
        if let Some(music) = command.music() {
            let same = |(last, at): &(String, Instant)| *last == music && at.elapsed() < AGAIN;
            if self.started.as_ref().is_some_and(same) {
                self.find_music.insert(p.id.clone());
                return self.ask_thinker(Some(p.id), p.text, "same_music_again");
            }
            self.started = Some((music, Instant::now()));
        }
        if command.is_fact() {
            self.routing.told(&p.id);
        }
        self.run_command(p.id, move || command.run());
    }

    pub(super) fn poll_thinker(&mut self, now: Instant) {
        if self.reload_after_session && self.session.is_none() {
            if let Err(e) = self.reload_thinker() {
                log::warn!("thinker reload: {e}");
            }
        }
        if let Some(backend) = &mut self.external {
            let connected = backend.connected();
            let replies = backend.poll(now);
            if connected != backend.connected() {
                self.api.emit("thinker.changed", Value::Null);
            }
            for reply in replies {
                self.external_reply(reply);
            }
        }
    }

    fn external_reply(&mut self, reply: external::Reply) {
        let Some(session) = self.session.as_mut().filter(|_| self.gen == reply.gen) else {
            return;
        };
        match reply.action {
            external::Action::Local { text, context } => self.think_local(reply.id, text, context),
            external::Action::Progress(text) => session.append(&text, Channel::Speak, None),
            external::Action::Done(answer) => self.on_thought(reply.gen, reply.id, Ok(answer)),
        }
    }

    fn think_local(&mut self, id: Option<String>, text: String, extra: &str) {
        let (tx, gen) = (self.tx.clone(), self.gen);
        let Some(t) = self.thinker.clone() else {
            let _ = tx.send(Msg::Thought {
                gen,
                id,
                result: Ok(Answer::Speak(
                    "No thinking backend is connected. Say that you cannot do this right now."
                        .into(),
                )),
            });
            return;
        };
        let recent: Vec<Turn> = self.history.iter().cloned().collect();
        let context = format!("{}{}{extra}", persona(&self.cfg), self.place_text());
        let mcp = self.mcp.snapshot();
        let cancelled = self.cancelled.clone();
        let look_up = id.as_ref().is_some_and(|id| self.find_music.remove(id));
        // Typed text never reaches Decisions.
        let router = self.decisions.as_ref().filter(|_| id.is_some());
        let refusal = router.map(decisions::Router::refusal);
        std::thread::spawn(move || {
            let started = Instant::now();
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = t.answer(thinker::Request {
                text: &text,
                recent: &recent,
                context: &context,
                mcp: &mcp,
                look_up,
                refused: &|reply| {
                    !cancelled.load(Ordering::Acquire)
                        && refusal
                            .as_ref()
                            .is_some_and(|refused| refused(&text, reply))
                },
                cancelled: &cancelled,
            });
            if !cancelled.load(Ordering::Acquire) {
                log::info!(
                    "thinker: {:.1}s success={}",
                    started.elapsed().as_secs_f32(),
                    result.is_ok()
                );
                let _ = tx.send(Msg::Thought { gen, id, result });
            }
        });
    }
}

type Outcome = Result<decisions::Command, &'static str>;

/// Takes the request out once it is decided, so that it can run only once.
fn ready(slot: &mut Option<Pending>, now: Instant) -> Option<(Pending, Outcome)> {
    let std::task::Poll::Ready(result) = slot.as_ref()?.poll(now) else {
        return None;
    };
    Some((slot.take()?, result))
}
