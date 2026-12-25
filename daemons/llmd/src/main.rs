//! `llmd` — the assistant. Independent of the platform: it may crash or restart at any time;
//! maind keeps the device working and mediad releases its focus when it disconnects.
//!
//! A conversation is one GPT-Live session (WebRTC, `gptlive.rs`): opened by the wake word,
//! the action button (`assistant.activate` from maind) or `lsctl llmd assistant.activate`, kept while the user and
//! the assistant talk — the server detects turns — and closed after a pause. The voice
//! delegates requests to the built-in Codex thinker or an optional paired backend.
//! The live voice speaks the result.
//!
//! Inputs: clean voice from maind (`voice.sock`) or, for development, an ALSA microphone
//! (`voice_source: "alsa:default"`); `assistant.*` / `mic.muted` events from maind. Outputs:
//! ring state to maind, focus (ducking) to mediad, answer audio to the speakers.
//!
//! The command line is parsed in `startup.rs`, the API (`llmd.sock`) is in `api.rs`.

mod api;
mod assistant;
mod audio;
mod auth;
mod config;
mod decisions;
mod delegation;
mod g711;
mod gptlive;
mod hass;
mod mcp;
mod net;
mod prompts;
mod reply;
mod routing_log;
mod search;
mod session;
mod startup;
mod station;
mod thinker;
mod timer;
mod tools;
mod voice_request;
mod wake;
mod weather;
mod xsearch;

use assistant::{Assistant, Cmd, Input, State, Timeout};
use config::{Config, WakeCfg};
use ls_hal::playback::{rms, Player, Sink};
use ls_hal::HwMode;
use ls_ipc::{Link, LinkEvent, Server, ServerMsg};
use prompts::{developer_brief, persona};
use serde_json::{json, Value};
use session::{Channel, LiveSession, SessionEvent, SessionFactory};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thinker::{external, Answer, Thinker, Turn};

enum Msg {
    Api(ServerMsg),
    Maind(LinkEvent),
    Mediad(LinkEvent),
    Voice,
    Snapshot(station::Snapshot),
    VoiceUp(bool),
    /// A delegation (`id`) or a typed request (`None`) answered, for session `gen`.
    Thought {
        gen: u64,
        id: Option<String>,
        result: Result<Answer, String>,
    },
    /// The wake word was heard.
    Wake {
        word: String,
        probability: Option<f32>,
        /// Capture time of the last audio the detector had. Unknown for the
        /// words detected by the firmware.
        heard: Option<Instant>,
    },
}

#[derive(Default, Clone)]
struct Place {
    coords: Option<(f64, f64)>,
    city: Option<String>,
    country: Option<String>,
    /// POSIX TZ rule from maind (e.g. `MSK-3`).
    tz: Option<String>,
}

enum Announcement {
    Local(&'static str),
    External(String),
}

impl Announcement {
    fn text(&self) -> &str {
        match self {
            Self::Local(text) => text,
            Self::External(text) => text,
        }
    }
}

struct Daemon {
    cfg: Config,
    config_path: Option<PathBuf>,
    api: Server,
    maind: Link,
    sync: station::Refresh,
    mediad: Link,
    tx: Sender<Msg>,
    assistant: Assistant,
    factory: Box<dyn SessionFactory>,
    thinker: Option<Arc<Thinker>>,
    decisions: Option<decisions::Router>,
    deciding: Option<decisions::Pending>,
    reading: Option<decisions::Pending>,
    deferred: VecDeque<(String, String, Instant)>,
    /// The music that Decisions started last.
    started: Option<(String, Instant)>,
    routing: routing_log::Trace,
    voice_request: voice_request::Turn,
    /// Classifies the delegation alone while its transcript is still arriving.
    early: Option<decisions::Pending>,
    journal: routing_log::Journal,
    user_turn_open: bool,
    recent: Option<delegation::Recent>,
    forecast: Option<decisions::forecast::Lookup>,
    mcp: mcp::Registry,
    external: Option<Box<dyn external::Backend>>,
    reload_after_session: bool,
    announcement: Option<Announcement>,
    last_error: Option<&'static str>,
    session_model: Option<String>,
    cancelled: Arc<AtomicBool>,
    next_announcement: Instant,
    dnd: bool,
    /// The start-of-conversation sound (mono samples, rate) and the player still playing it.
    earcon: Vec<(Vec<i16>, u32)>,
    earcon_player: Option<Player>,
    timer_ringing: Option<u64>,
    alarm_ringing: bool,
    session: Option<Box<dyn LiveSession>>,
    /// Incremented per session: late delegation answers of an old one are dropped.
    gen: u64,
    player: Option<Player>,
    weather: weather::Weather,
    /// mediad focus token and the mediad connection generation it belongs to.
    focus_token: Option<(u64, u64)>,
    preroll: VecDeque<i16>,
    /// Capture time of the end of `preroll`.
    preroll_at: Option<Instant>,
    reply: reply::Reply,
    wake: wake::Monitor,
    speech_input: audio::SpeechInput,
    history: VecDeque<Turn>,
    /// Requests for which the thinker must look for music, not answer at once.
    find_music: std::collections::HashSet<String>,
    place: Place,
    call_started: Option<Instant>,
    /// The voice reported the conversation finished: close once it stops talking.
    finish_pending: bool,
    /// Playback timeline: when everything queued so far will have been played, and when the
    /// last non-silent part of it ends. GPT-Live streams audio continuously (silence between
    /// answers), so "talking" is judged by level, and by when it is heard, not when it arrives.
    play_end: Option<Instant>,
    loud_until: Option<Instant>,
    /// The user cut the current answer short: drop its remaining audio until a new answer.
    suppress_answer: bool,
    /// Microphone sample rate (48 kHz from ALSA, 16 kHz from maind's voice socket).
    mic_rate: u32,
    /// A replayed delegation must not create another timer or repeat another write.
    handled_ids: std::collections::HashSet<String>,
}

/// Received audio louder than this (RMS) counts as the assistant talking.
const VOICE_OUT_RMS: f32 = 150.0;
/// Output latency after a chunk's computed end (ALSA/PipeWire buffering) before it is surely
/// heard; the answer counts as played this long after its last loud sample.
const PLAYBACK_SLACK: Duration = Duration::from_millis(150);

/// Use maind's clock without mutating the process environment on a live update.
fn local_time(rule: Option<&str>) -> String {
    let zone = rule
        .and_then(|tz| jiff::tz::TimeZone::posix(tz).ok())
        .unwrap_or_else(jiff::tz::TimeZone::system);
    jiff::Timestamp::now()
        .to_zoned(zone)
        .strftime("%A, %-d %B %Y, %H:%M")
        .to_string()
}

impl Daemon {
    fn new(
        cfg: Config,
        api: Server,
        maind: Link,
        mediad: Link,
        tx: Sender<Msg>,
        factory: Box<dyn SessionFactory>,
        mic_rate: u32,
    ) -> Self {
        let mut reply_config = cfg.reply.clone();
        reply_config.enabled &= mic_rate == 16_000;
        let journal = routing_log::Journal::new(cfg.dialogue_log.clone().map(Into::into));
        Self {
            config_path: None,
            reply: reply::Reply::new(reply_config),
            wake: wake::Monitor::default(),
            speech_input: audio::SpeechInput::default(),
            cfg,
            api,
            maind,
            sync: station::Refresh::default(),
            mediad,
            tx,
            assistant: Assistant::default(),
            factory,
            thinker: None,
            decisions: None,
            deciding: None,
            reading: None,
            deferred: VecDeque::new(),
            started: None,
            routing: Default::default(),
            voice_request: Default::default(),
            early: None,
            journal,
            user_turn_open: false,
            recent: None,
            forecast: None,
            external: None,
            reload_after_session: false,
            mcp: mcp::Registry::default(),
            announcement: None,
            last_error: None,
            session_model: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            next_announcement: Instant::now(),
            dnd: true,
            earcon: Vec::new(),
            earcon_player: None,
            timer_ringing: None,
            alarm_ringing: false,
            session: None,
            gen: 0,
            player: None,
            weather: weather::Weather::default(),
            focus_token: None,
            preroll: VecDeque::new(),
            preroll_at: None,
            history: VecDeque::new(),
            find_music: Default::default(),
            place: Place::default(),
            call_started: None,
            finish_pending: false,
            play_end: None,
            loud_until: None,
            suppress_answer: false,
            mic_rate,
            handled_ids: Default::default(),
        }
    }

    fn place_text(&self) -> String {
        let mut s = String::new();
        if let Some(c) = &self.place.city {
            s += &format!("The speaker is in {c}");
            if let Some(k) = &self.place.country {
                s += &format!(", {k}");
            }
            s += ". ";
        }
        s += &format!("Local time now: {}.", local_time(self.place.tz.as_deref()));
        if self.alarm_ringing {
            s += "\n";
            s += timer::RINGING;
        }
        s
    }

    fn sink(&self) -> Sink {
        if let Some(name) = self.cfg.playback.strip_prefix("alsa:") {
            if self.cfg.mode == HwMode::Device && self.cfg.outputs.audio {
                return Sink::Alsa(name.to_string());
            }
            log::warn!("audio output not allowed; answers are discarded");
            return Sink::Null;
        }
        match self.cfg.playback.strip_prefix("files:") {
            Some(dir) => Sink::Files(PathBuf::from(dir)),
            None => Sink::Null,
        }
    }

    /// The name must not reach the voice model. It is not a word of any
    /// language, so the transcript replaces it with a random phrase, which
    /// then counts as a part of the request.
    fn drop_wake_word(&mut self, heard: Instant) {
        let since = self
            .preroll_at
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(heard));
        let since = (since.as_secs_f64() * self.mic_rate as f64) as usize;
        let start = audio::after_wake_word(self.preroll.make_contiguous(), self.mic_rate, since);
        self.preroll.drain(..start);
        log::info!(
            "wake: kept_ms={} since_ms={}",
            self.preroll.len() * 1000 / self.mic_rate as usize,
            since * 1000 / self.mic_rate as usize
        );
    }

    fn clear_audio(&mut self) {
        self.preroll.clear();
        self.speech_input = audio::SpeechInput::default();
        self.reply.clear();
    }

    fn volume(&mut self, v: &Value) {
        let level = if v["muted"] == true {
            Some(0)
        } else {
            v["level"].as_u64().map(|n| n.min(100) as u8)
        };
        self.reply.volume(level);
    }

    fn input(&mut self, i: Input) {
        if i == Input::Activate {
            self.recent = None;
            self.new_turn();
        }
        if i == Input::MicMuted(true) {
            self.clear_audio();
        }
        if self.announcement.is_some()
            && self.assistant.state != State::Idle
            && i == Input::Activate
        {
            // Button/wake word starts a normal conversation, with its own session.
            self.input(Input::Cancel);
        }
        if matches!(i, Input::Activate | Input::UserSpeaking) && self.announcement.is_none() {
            // The user has more to say after the goodbye.
            self.finish_pending = false;
        }
        let before = self.assistant.state;
        let cmds = self.assistant.input(i.clone());
        #[cfg(feature = "wake-samples")]
        self.wake
            .samples
            .busy
            .store(self.assistant.state != State::Idle, Ordering::Release);
        if i == Input::UserSpeaking {
            self.weather = weather::Weather::default();
        } else if before == State::Speaking && self.assistant.state != State::Speaking {
            // The short preamble can finish after the forecast was queued.
            self.weather.clear_turn();
        }
        if self.assistant.state != before {
            log::info!("{before:?} -> {:?} ({i:?})", self.assistant.state);
            if before == State::Speaking && self.announcement.is_none() {
                self.reply.finish();
            }
            if self.announcement.is_none()
                && (self.assistant.state == State::Connecting
                    || (self.assistant.state == State::Listening && before != State::Connecting))
            {
                self.reply.listen();
            }
            if self.assistant.state == State::Idle && self.announcement.is_some() {
                // User takeover consumes this notice. A disconnect or DND can retry it.
                self.finish_announcement(i == Input::Cancel);
            }
            self.api
                .emit("assistant.state", json!({ "state": self.assistant.state }));
        }
        for c in cmds {
            self.exec(c);
        }
    }

    fn exec(&mut self, c: Cmd) {
        match c {
            Cmd::Ring(state) => {
                if let Err(e) = self.maind.notify(
                    "ring.set_state",
                    json!({ "state": state, "conversation":self.announcement.is_none() }),
                ) {
                    log::debug!("ring: {e}");
                }
            }
            Cmd::AcquireFocus => {
                if self.focus_token.is_none() {
                    let Some(g) = self.mediad.generation() else {
                        return log::debug!("focus: mediad not connected");
                    };
                    match self.mediad.call_on(
                        g,
                        "focus.acquire",
                        json!({ "app": "llmd", "mode": self.cfg.focus_mode }),
                    ) {
                        Ok(v) => self.focus_token = v["token"].as_u64().map(|t| (g, t)),
                        Err(e) => {
                            log::warn!("focus: {e}");
                            // mediad may still grant it without us knowing the token: drop the
                            // connection, mediad then releases everything it held for us.
                            if e.code == ls_ipc::codes::TIMEOUT {
                                self.mediad.reset(g);
                            }
                        }
                    }
                }
            }
            Cmd::ReleaseFocus => {
                // Through the connection that acquired it; if that one is gone, mediad already
                // dropped the focus with it.
                if let Some((g, t)) = self.focus_token.take() {
                    if let Err(e) = self
                        .mediad
                        .call_on(g, "focus.release", json!({ "token": t }))
                    {
                        log::warn!("focus release: {e}");
                        if e.code == ls_ipc::codes::TIMEOUT {
                            self.mediad.reset(g); // the token is lost to us: let mediad drop it
                        }
                    }
                }
            }
            Cmd::OpenSession => {
                if self.announcement.is_none() {
                    self.play_earcon();
                }
                self.open_session();
            }
            Cmd::CloseSession => {
                self.cancelled.store(true, Ordering::Release);
                self.recent = None;
                self.routing = Default::default();
                self.voice_request = Default::default();
                self.user_turn_open = false;
                self.forecast = None;
                self.deferred.clear();
                self.reading = None;
                self.early = None;
                if self.deciding.take().is_some() {
                    log::info!(
                        "decisions: session={} seq={} route=cancelled",
                        self.gen,
                        self.handled_ids.len()
                    );
                }
                if let Some(mut s) = self.session.take() {
                    s.close();
                }
                self.call_started = None;
                if self.external.is_some() {
                    self.history.clear();
                }
                self.finish_pending = false;
            }
            Cmd::StopPlayback => {
                self.weather = weather::Weather::default();
                if let Some(mut p) = self.player.take() {
                    if p.pending_speech_ms() > 0 {
                        log::info!(
                            "playback: stopped with {} ms of speech pending",
                            p.pending_speech_ms()
                        );
                    }
                    p.stop();
                }
                self.play_end = None;
                self.loud_until = None;
                // Whatever the server still sends of this answer is dropped (a new answer,
                // announced by `turn.created`, plays again).
                if self.assistant.state != State::Idle {
                    self.suppress_answer = true;
                }
            }
        }
    }

    /// "I'm listening": played at once, before the session connects.
    fn play_earcon(&mut self) {
        if self.earcon.is_empty() {
            return;
        }
        let pick = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0) as usize)
            % self.earcon.len();
        let (pcm, rate) = self.earcon[pick].clone();
        self.play_cue(pcm, rate);
    }

    fn play_cue(&mut self, pcm: Vec<i16>, rate: u32) {
        match Player::start(&self.sink(), rate) {
            Ok(mut p) => {
                self.played(&pcm, rate, true);
                p.enqueue(pcm);
                self.earcon_player = Some(p); // dropping it would cut the sound
            }
            Err(e) => log::warn!("earcon: {e}"),
        }
    }

    fn turn_failed(&mut self, code: &'static str) {
        let notify = self.announcement.is_none()
            && !self.announcements_blocked()
            && !self.earcon.is_empty()
            && self.reply.level() != Some(0);
        self.last_error = Some(code);
        self.api.emit("assistant.error", json!({"code":code}));
        self.input(Input::Closed(true));
        if notify {
            // A falling pair distinguishes a failed turn from the rising wake cue.
            self.play_cue(two_notes(880., 554.37), 48_000);
        }
    }

    fn set_alarm_ringing(&mut self, ringing: bool) {
        // Keep detecting weak voiced speech in the gaps. A ringing alarm
        // should only suppress automatic whisper hints and attenuation.
        self.reply.config.whisper = self.cfg.reply.whisper && !ringing;
        if self.alarm_ringing != ringing && self.announcement.is_none() {
            if let Some(s) = &mut self.session {
                let context = if ringing {
                    timer::RINGING
                } else {
                    "The clock alarm sound has stopped. This alone does not confirm dismissal and requires no response."
                };
                s.append(context, Channel::Silent, None);
            }
        }
        self.alarm_ringing = ringing;
    }

    fn sync_clock_alarm(&mut self, snapshot: &Value) {
        self.set_alarm_ringing(
            snapshot["ringing"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
        );
    }

    fn open_session(&mut self) {
        self.session_model = None;
        let brief = if self.announcement.is_some() {
            "This is a one-way notification. Speak only the supplied announcement once. Never delegate, ask questions or take actions.".into()
        } else {
            let mut brief = developer_brief(&format!(
                "{}{}\n{}",
                persona(&self.cfg),
                self.place_text(),
                self.mcp.brief()
            ));
            if let Some(backend) = &self.external {
                brief.push_str(backend.voice());
            }
            if let Some(router) = &self.decisions {
                if self.thinker.is_some() {
                    router.warm_up();
                }
                brief.push_str(prompts::FAST_VOICE);
            }
            brief
        };
        match self.factory.open(&brief) {
            Ok(mut s) => {
                self.gen += 1;
                self.cancelled = Arc::new(AtomicBool::new(false));
                if self.announcement.is_none() {
                    self.last_error = None;
                    let pre: Vec<i16> = self.preroll.iter().copied().collect();
                    s.send_audio(&pre);
                }
                self.session = Some(s);
                self.handled_ids.clear();
                self.find_music.clear();
                self.history.clear();
                self.call_started = Some(Instant::now());
                self.suppress_answer = false;
                self.finish_pending = false;
            }
            Err(e) => {
                log::error!("session: {e}");
                self.input(Input::Closed(true));
            }
        }
    }

    fn whisper_hint(&mut self) {
        if let Some(s) = &mut self.session {
            s.append("The user appears to be whispering. Whisper the reply to this request softly, including any tool result. Resume a normal voice for normally voiced speech.", Channel::Silent, None);
        }
    }

    fn on_voice(&mut self, block: ls_ipc::voice::Block) {
        if block.muted {
            self.clear_audio();
            return;
        }
        if self.session.is_some()
            && self.announcement.is_none()
            && matches!(self.assistant.state, State::Connecting | State::Listening)
        {
            let playback = block.playback || self.voice_out_recent(Instant::now());
            if self
                .reply
                .feed(&block.omni, playback, self.assistant.user_speaking())
            {
                self.whisper_hint();
            }
        }
        let mut pcm = self.speech_input.select(block);
        audio::apply_gain(&mut pcm, self.cfg.mic_gain_db);
        let max = (self.cfg.preroll_ms as usize) * self.mic_rate as usize / 1000;
        self.preroll.extend(&pcm);
        while self.preroll.len() > max {
            self.preroll.pop_front();
        }
        // (The wake word gets the microphone straight from the capture thread.)
        let now = Instant::now();
        let gate = self.announcement.is_some()
            || self.cfg.half_duplex
                && self.loud_until.is_some_and(|t| {
                    now < t + PLAYBACK_SLACK + Duration::from_millis(self.cfg.echo_tail_ms as u64)
                });
        let quiet = !gate
            && !self.voice_out_recent(now)
            && self.assistant.quiet_mic(now, &pcm, self.mic_rate);
        if self.user_turn_open && !gate && !quiet && rms(&pcm) >= 104.0 {
            self.routing.voice(now);
        }
        if gate || quiet {
            pcm.fill(0);
        }
        if let Some(s) = self.session.as_mut() {
            s.send_audio(&pcm);
        }
    }

    /// Puts `pcm` on the playback timeline (`loud`: it is speech, not silence).
    fn played(&mut self, pcm: &[i16], rate: u32, loud: bool) {
        let now = Instant::now();
        let start = self.play_end.filter(|t| *t > now).unwrap_or(now);
        let end = start + Duration::from_secs_f64(pcm.len() as f64 / rate.max(1) as f64);
        self.play_end = Some(end);
        if loud {
            self.loud_until = Some(end);
        }
    }

    /// The assistant is still audible (its speech is queued or just played).
    fn voice_out_recent(&self, now: Instant) -> bool {
        self.loud_until.is_some_and(|t| {
            // Device playback can lag our wall-clock estimate. Keep the
            // last syllable, but don't wait indefinitely on a stalled sink.
            now < t + PLAYBACK_SLACK
                || (now < t + Duration::from_secs(3)
                    && self
                        .player
                        .as_ref()
                        .is_some_and(|p| p.played_ms() != 0 && p.pending_speech_ms() != 0))
        })
    }

    fn remember(&mut self, user: bool, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(backend) = &mut self.external {
            backend.hear(user, &text, Instant::now());
        }
        self.history.push_back(Turn { user, text });
        // One conversation, cleared when it ends. A song quoted at its start
        // is still being looked for many short phrases later.
        while self.history.len() > 80 {
            self.history.pop_front();
        }
    }

    fn delegation(&mut self, id: String, text: String) {
        if !self.handled_ids.insert(id.clone()) {
            return;
        }
        if self.assistant.readback_only() {
            log::warn!("voice: ignored a delegation during result readback");
            return;
        }
        if text.trim().eq_ignore_ascii_case("conversation finished") {
            self.finish_pending = true;
            return;
        }
        if self.decisions.is_some()
            && !self
                .routing
                .begin(self.gen, self.handled_ids.len(), &id, &text, Instant::now())
        {
            if self.routing.wants_more(&text) {
                self.journal_text("delegation", Some(&id), &text);
                return self.think_deeper(id, text);
            }
            self.repeated(&id);
            return;
        }
        self.journal_text("delegation", Some(&id), &text);
        self.think(Some(id), text);
    }

    fn on_thought(&mut self, gen: u64, id: Option<String>, result: Result<Answer, String>) {
        if gen != self.gen || self.session.is_none() {
            return;
        }
        if let Some(id) = &id {
            if result.is_err() {
                self.record_failure(id, "lookup_failed");
            }
        }
        if let (Ok(Answer::EndSession), Some(id)) = (&result, &id) {
            let asked = self.routing.turn_of(id);
            if asked.is_some_and(|turn| turn < self.routing.turn()) {
                return self.settle_silently(id, delegation::OVERTAKEN);
            }
        }
        let text = match result {
            Ok(Answer::EndSession) => return self.input(Input::Finished),
            Ok(Answer::Directed(text, script)) => {
                self.weather.directed(script);
                text
            }
            Ok(Answer::Home(text, readings)) => {
                self.weather.home(&text, readings);
                text
            }
            Ok(Answer::Forecast(text)) => {
                self.weather.forecast(&text, true);
                text
            }
            Ok(Answer::Speak(text)) => {
                self.weather.forecast(&text, false);
                text
            }
            Err(_) => {
                "Tell the user that looking this up failed, so you cannot answer right now.".into()
            }
        };
        if let Some(id) = &id {
            self.journal_text("result", Some(id), &text);
            self.routing.result(gen, id, true, Instant::now());
        }
        if let Some(s) = self.session.as_mut() {
            s.append(&text, Channel::Speak, id.as_deref());
        }
        self.input(Input::DelegationDone);
    }

    fn finish_announcement(&mut self, handled: bool) {
        if let Some(Announcement::External(_)) = self.announcement.take() {
            if let Some(backend) = &mut self.external {
                backend.finish_notice(handled);
            }
            if !handled {
                self.next_announcement = Instant::now() + Duration::from_secs(60);
            }
        }
    }

    fn announcements_blocked(&self) -> bool {
        self.dnd || self.alarm_ringing || self.timer_ringing.is_some()
    }

    fn announce(&mut self, now: Instant) {
        if !self.assistant.can_announce(self.announcements_blocked())
            || now < self.next_announcement
            // Nobody would hear it.
            || self.reply.level() == Some(0)
        {
            return;
        }
        let notice = self.external.as_mut().and_then(|b| b.take_notice());
        let announcement = if let Some(text) = notice {
            Announcement::External(text)
        } else if let Some(outcome) = self.mcp.take_notice() {
            self.api
                .emit("assistant.mcp_completion", json!({"outcome":outcome}));
            Announcement::Local(match outcome {
                ls_mcp::Outcome::Completed => "Задача в T3 Code выполнена.",
                ls_mcp::Outcome::Failed => "Задача в T3 Code завершилась с ошибкой.",
                ls_mcp::Outcome::Interrupted => "Выполнение задачи в T3 Code прервано.",
                ls_mcp::Outcome::Cancelled => "Задача в T3 Code отменена.",
            })
        } else {
            return;
        };
        self.next_announcement = now + Duration::from_secs(15);
        self.journal_text("notice", None, announcement.text());
        self.announcement = Some(announcement);
        self.input(Input::Activate);
    }

    fn tick(&mut self, now: Instant) {
        // Stop before polling Ready or playing queued audio. Unlike a user
        // cancellation, an interruption by a chime or DND leaves the notice pending.
        if self.announcement.is_some() && self.announcements_blocked() {
            self.input(Input::Closed(false));
        }
        let events = self.session.as_mut().map(|s| s.poll()).unwrap_or_default();
        // Voice controls take precedence over queued tools and audio.
        if self.announcement.is_none() && events.contains(&SessionEvent::EndSession) {
            return self.input(Input::Finished);
        }
        // A filter event can share a batch with a delegation, audio or a socket
        // close. Discard the whole batch and stop further tools for that turn.
        if events.contains(&SessionEvent::ContentFiltered) {
            log::warn!("GPT-Live stopped generation (content_filter)");
            self.last_error = Some("content_filter");
            self.api
                .emit("assistant.error", json!({"code":"content_filter"}));
            let notify = self.announcement.is_none();
            self.finish_announcement(true);
            self.input(Input::Closed(true));
            if notify && self.assistant.can_announce(self.announcements_blocked()) {
                // One status message in a clean, microphone-free session. No
                // transcript, buffered speech or previous reply is resubmitted.
                self.announcement = Some(Announcement::Local(
                    "Голосовой сервис остановил ответ из-за фильтра содержимого.",
                ));
                self.input(Input::Activate);
            }
            return;
        }
        // A transcript can precede turn.created, or arrive without it. Revoke
        // the previous request's right to end the call before polling tools.
        let last_input = events.iter().rposition(|e| {
            matches!(
                e,
                SessionEvent::UserSpeaking
                    | SessionEvent::InputProgress
                    | SessionEvent::UserTurn(_)
            )
        });
        if last_input.is_some() {
            self.new_turn();
        }
        let active = self.session.is_some();
        self.poll_thinker(now);
        if active && self.session.is_none() {
            return;
        }
        self.announce(now);
        for (index, event) in events.into_iter().enumerate() {
            self.session_event(event, now, last_input.is_some_and(|last| index < last));
            if self.session.is_none() {
                return;
            }
        }
        // Observe close/cancel events in this batch before committing a decision.
        self.poll_decisions(now);
        self.update_playback(now);
    }

    fn session_event(&mut self, e: SessionEvent, now: Instant, newer_input: bool) {
        // Some turns arrive without a preceding user turn.created.
        let turn_created = self.user_turn_open;
        if matches!(e, SessionEvent::UserSpeaking | SessionEvent::UserTurn(_)) {
            self.user_turn_open = matches!(e, SessionEvent::UserSpeaking);
        }
        match e {
            SessionEvent::ContentFiltered => unreachable!(),
            SessionEvent::Model(model) => {
                log::info!("gpt-live: server reports {model}");
                self.session_model = Some(model);
            }
            SessionEvent::EndSession => {} // One-way notices cannot end a conversation.
            SessionEvent::Ready => {
                log::info!("conversation started");
                self.input(Input::Ready);
                if self.announcement.is_some() {
                    self.input(Input::UserTurn);
                    if let (Some(session), Some(notice)) = (&mut self.session, &self.announcement) {
                        session.append(notice.text(), Channel::Speak, None);
                    }
                } else if let (Some(session), Some(question)) = (
                    &mut self.session,
                    self.external.as_ref().and_then(|b| b.question_context()),
                ) {
                    session.append(&question, Channel::Silent, None);
                }
            }
            SessionEvent::UserSpeaking => {
                self.begin_voice_request();
                self.routing.speech();
                self.input(Input::UserSpeaking);
            }
            SessionEvent::InputProgress => {
                if self.announcement.is_none() {
                    self.voice_request.progress();
                    self.assistant.input_progress(now);
                }
            }
            SessionEvent::UserTurn(t) => {
                self.routing.end();
                if self.decisions.is_some() && self.announcement.is_none() {
                    self.voice_request.finish(&t, now);
                }
                if self.assistant.state == State::Listening && !turn_created {
                    self.weather = weather::Weather::default();
                }
                self.weather.request(&t);
                if self.announcement.is_none() && self.reply.decide() {
                    self.whisper_hint();
                }
                if self.announcement.is_none() {
                    self.journal_text("user", None, &t);
                }
                self.remember(true, t);
                self.input(Input::UserTurn);
            }
            SessionEvent::AssistantSpeaking => {
                self.routing.assistant_turn(true);
                self.suppress_answer = false; // a new answer
                self.weather.created();
                self.input(Input::AssistantSpeaking);
            }
            SessionEvent::OutputText {
                start_ms,
                end_ms,
                text,
            } => {
                if self.assistant.output_fragment(&text) {
                    self.routing.assistant_turn(true);
                }
                self.weather.fragment(start_ms, end_ms, &text);
            }
            SessionEvent::AssistantTurn(t) => {
                self.routing.assistant_turn(false);
                self.weather.done();
                if let Some(p) = &self.player {
                    log::info!(
                        "playback: turn done, pending_speech_ms={} trailing_quiet_ms={}",
                        p.pending_speech_ms(),
                        p.trailing_quiet_ms()
                    );
                }
                if self.announcement.is_none() {
                    self.journal_text("assistant", None, &t);
                    self.remember(false, t);
                }
                self.input(Input::AssistantTurn);
                if self.announcement.is_some() {
                    self.finish_pending = true;
                }
            }
            SessionEvent::Audio(_) if self.suppress_answer => {}
            SessionEvent::Audio(pcm) => self.play_reply(pcm),
            SessionEvent::Delegation { .. } if self.announcement.is_some() => {}
            SessionEvent::Delegation { id, text } => {
                self.delegation(id, text);
                // This batch may itself contain a delegation followed by new speech.
                if newer_input {
                    self.new_turn();
                }
            }
            SessionEvent::Closed(why) => {
                log::warn!("session closed: {why}");
                self.input(Input::Closed(true));
            }
        }
    }

    fn play_reply(&mut self, mut pcm: Vec<i16>) {
        let rate = self
            .session
            .as_ref()
            .map(|s| s.output_rate())
            .unwrap_or(48000);
        if self.player.is_none() {
            match Player::start(&self.sink(), rate) {
                Ok(p) => self.player = Some(p),
                Err(e) => log::error!("playback: {e}"),
            }
        }
        let level = rms(&pcm);
        let loud = level > VOICE_OUT_RMS;
        // Use the original level for turn timing, even on quiet replies.
        self.played(&pcm, rate, loud);
        if self.announcement.is_none() {
            self.reply.process(
                &mut pcm,
                rate,
                level,
                self.assistant.state == State::Speaking,
            );
        }
        if let Some(p) = &mut self.player {
            if loud {
                self.weather.voice(p.queued_ms());
            }
            p.enqueue_reply(pcm, loud);
        }
        if loud {
            self.routing.audio(self.gen, Instant::now());
            self.input(Input::AnswerAudio);
        }
    }

    fn update_playback(&mut self, now: Instant) {
        let playing = self.voice_out_recent(now);
        if self.assistant.state == State::Speaking && !playing {
            self.input(Input::PlaybackFinished);
        }
        if self.cfg.weather_display && self.announcement.is_none() {
            if let Some(p) = &self.player {
                self.weather.render(p.played_ms());
            }
        }
        if self.finish_pending
            && !playing
            && !self.routing.outstanding()
            && matches!(self.assistant.state, State::Listening | State::Thinking)
        {
            self.finish_pending = false;
            log::info!("conversation finished by the voice");
            let spoken = self.loud_until.is_some()
                && self
                    .player
                    .as_ref()
                    .is_some_and(|p| p.pending_speech_ms() == 0)
                && self.reply.level() != Some(0);
            self.finish_announcement(spoken);
            self.input(Input::Finished);
        }
        self.check_timeout(now, playing);
    }

    fn check_timeout(&mut self, now: Instant, playing: bool) {
        if let Some(reason) = self.assistant.timeout(
            now,
            playing,
            Duration::from_millis(self.cfg.idle_close_ms as u64),
            Duration::from_millis(self.cfg.answer_timeout_ms as u64),
        ) {
            match reason {
                Timeout::Idle => log::info!("conversation idle, closing"),
                Timeout::RequestReadback => {
                    log::warn!(
                        "voice: completed delegation still silent, requesting readback once"
                    );
                    if let Some(s) = &mut self.session {
                        s.append(
                            "Speak only the result already supplied for the last completed delegation, in the user's language. Never delegate or repeat the action. If the result is unavailable, say you could not read it out.",
                            Channel::Speak, None,
                        );
                    }
                    return;
                }
                Timeout::ReadbackFailed => {
                    log::warn!("voice: no audio after result readback");
                    return self.turn_failed("result_not_spoken");
                }
                Timeout::Answer => {
                    log::warn!("no answer in time ({:?})", self.assistant.state);
                    if self.assistant.state == State::Thinking {
                        return self.turn_failed("no_answer");
                    }
                }
                Timeout::UserSilence | Timeout::UserTurnLimit => {
                    log::warn!(
                        "unfinished user turn, closing ({reason:?}) transcription_started={}",
                        self.assistant.transcription_started()
                    );
                    return self.turn_failed("unfinished_user_turn");
                }
            }
            self.input(Input::IdleTimeout);
        }
        if self.call_started.is_some_and(|t| {
            now.duration_since(t) > Duration::from_secs(self.cfg.max_call_s as u64)
        }) {
            log::warn!("conversation too long, closing");
            self.input(Input::Finished);
        }
    }
}

/// The start-of-conversation sound: built in (two soft rising notes, ~0.2 s) or a WAV file
/// (any rate; stereo is mixed down).
/// A directory means several variants, one picked at random each time (the stock firmware
/// varies its activation feedback the same way).
fn load_earcons(spec: &str) -> Vec<(Vec<i16>, u32)> {
    let p = std::path::Path::new(spec);
    if !spec.is_empty() && p.is_dir() {
        let mut files: Vec<_> = std::fs::read_dir(p)
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|f| f.extension().is_some_and(|x| x == "wav"))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        return files
            .iter()
            .filter_map(|f| load_earcon(&f.to_string_lossy()))
            .collect();
    }
    load_earcon(spec).into_iter().collect()
}

fn two_notes(first: f32, second: f32) -> Vec<i16> {
    let rate = 48_000.0;
    let n = (rate * 0.22) as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / rate;
            let (f, t0) = if t < 0.09 {
                (first, 0.0)
            } else {
                (second, 0.09)
            };
            let lt = t - t0;
            let env = (lt / 0.004).min(1.0) * (-lt / 0.045).exp();
            (0.25 * env * (2.0 * std::f32::consts::PI * f * t).sin() * 32767.0) as i16
        })
        .collect()
}

fn load_earcon(spec: &str) -> Option<(Vec<i16>, u32)> {
    match spec {
        "" => None,
        "builtin" => Some((two_notes(880., 1318.5), 48_000)),
        path => match ls_hal::wav::read_file(path) {
            Ok(w) => {
                let ch = w.spec.channels.max(1) as usize;
                let pcm = w
                    .samples
                    .chunks(ch)
                    .map(|f| ls_hal::wav::f32_to_s16(f.iter().sum::<f32>() / ch as f32))
                    .collect();
                Some((pcm, w.spec.rate))
            }
            Err(e) => {
                log::warn!("earcon {path}: {e}");
                None
            }
        },
    }
}

fn main() {
    ls_ipc::init_logging("llmd");
    if let Err(e) = startup::run() {
        eprintln!("llmd: {e}");
        std::process::exit(1);
    }
}

impl Daemon {
    fn run(&mut self, rx: mpsc::Receiver<Msg>, blocks: mpsc::Receiver<audio::Capture>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(Msg::Api(ServerMsg::Request { client, req })) => {
                    let r = self.handle(&req.method, &req.params);
                    self.api.reply(client, req.id, r);
                }
                Ok(Msg::Api(_)) => {}
                Ok(Msg::Maind(event)) => self.platform_event(event),
                Ok(Msg::Snapshot(snapshot)) => self.apply_snapshot(snapshot),
                Ok(Msg::Mediad(event @ (LinkEvent::Connected | LinkEvent::Disconnected))) => {
                    // Tokens are scoped to a connection. A queued disconnect may be stale.
                    if self
                        .focus_token
                        .is_some_and(|(g, _)| Some(g) != self.mediad.generation())
                    {
                        self.focus_token = None;
                    }
                    if matches!(event, LinkEvent::Connected) && self.assistant.state != State::Idle
                    {
                        self.exec(Cmd::AcquireFocus);
                    }
                }
                Ok(Msg::Mediad(_)) => {}
                Ok(Msg::Voice) => {
                    if let Ok(frame) = blocks.try_recv() {
                        let stale = frame.stale();
                        if frame.gap || stale {
                            self.preroll.clear();
                            self.speech_input = audio::SpeechInput::default();
                            self.reply.gap();
                        }
                        if !stale {
                            self.preroll_at = Some(frame.at);
                            self.on_voice(frame.block);
                        }
                    }
                }
                Ok(Msg::Wake {
                    word,
                    probability,
                    heard,
                }) => {
                    log::info!("wake word «{word}»");
                    self.api.emit(
                        "assistant.wake",
                        json!({ "word": word, "probability": probability }),
                    );
                    if let Some(heard) = heard {
                        self.drop_wake_word(heard);
                    }
                    self.input(Input::Activate);
                }
                Ok(Msg::VoiceUp(up)) => {
                    log::info!("voice input {}", if up { "up" } else { "down" });
                    self.clear_audio();
                    if !up {
                        self.input(Input::Closed(true));
                    }
                }
                Ok(Msg::Thought { gen, id, result }) => self.on_thought(gen, id, result),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.tick(Instant::now());
            self.wake
                .speaking
                .store(self.voice_out_recent(Instant::now()), Ordering::Relaxed);
        }
    }
}
