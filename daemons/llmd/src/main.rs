//! `llmd` — the assistant. Independent of the platform: it may crash or restart at any time;
//! maind keeps the device working and mediad releases its focus when it disconnects.
//!
//! A conversation is one GPT-Live session (WebRTC, `gptlive.rs`): opened by the action button
//! (`assistant.activate` from maind) or `lsctl llmd assistant.activate`, kept while the user and
//! the assistant talk — the server detects turns — and closed after a pause. Requests the voice
//! cannot do itself (timers, volume, music, web search) it "delegates"; a Codex model with
//! tools answers them (`thinker.rs`) and the voice says the result.
//!
//! Inputs: clean voice from maind (`voice.sock`) or, for development, an ALSA microphone
//! (`voice_source: "alsa:default"`); `assistant.*` / `mic.muted` events from maind. Outputs:
//! ring state to maind, focus (ducking) to mediad, answer audio to the speakers.
//!
//! Usage: `llmd [--config llmd.json]`, `llmd login [--config llmd.json]` (ChatGPT sign-in).
//! API (`llmd.sock`): `assistant.status`, `assistant.activate`, `assistant.cancel`,
//! `assistant.say {text, context?}` (typed input / silent context, for testing).

mod assistant;
mod audio;
mod auth;
// Opt-in audio recordings for tuning on a development machine: only with `--features
// audio-debug`; debug.rs is local and not in git.
#[cfg(feature = "audio-debug")]
mod debug;
#[cfg(not(feature = "audio-debug"))]
#[path = "debug_off.rs"]
mod debug;
mod g711;
mod gptlive;
mod hass;
mod mcp;
mod net;
mod search;
mod session;
// Direct tidal-connect-ng controller for local (Mac/laptop) runs without mediad: only with
// `--features tcng-direct`; tcng.rs is local and not in git.
#[cfg(feature = "tcng-direct")]
mod tcng;
#[cfg(not(feature = "tcng-direct"))]
#[path = "tcng_off.rs"]
mod tcng;
mod thinker;
mod timer;
mod tools;
mod xsearch;

use assistant::{Assistant, Cmd, Input, State};
use audio::{Player, Sink};
use ls_hal::{HwMode, OutputPolicy};
use ls_ipc::{services, socket_path, Link, LinkEvent, RpcError, Server, ServerMsg};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use session::{Channel, LiveSession, LoopbackFactory, SessionEvent, SessionFactory};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thinker::{Answer, Thinker, Turn};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    mode: HwMode,
    outputs: OutputPolicy,
    /// `alsa:<pcm>` for real playback (needs `outputs.audio`), `files:<dir>` or `null`.
    playback: String,
    /// `maind` (VQE-cleaned voice socket) or `alsa:<pcm>` (a plain microphone, development).
    voice_source: String,
    /// `gpt-live` or `loopback` (offline stand-in).
    session: String,
    /// GPT-Live voice model on the ChatGPT/Codex endpoint.
    live_model: String,
    focus_mode: String,
    /// With `focus_mode: duck` and `tcng_socket`: the music's level (amplitude, 0..1) while the
    /// assistant talks; 0.1 = −20 dB, as mediad's default duck.
    duck_level: f32,
    /// Talk to a local tidal-connect-ng directly (its controller socket, e.g.
    /// `/tmp/tisoc-controller`) instead of mediad: music tools and the focus (pause while the
    /// conversation lasts). For running llmd alone, e.g. on a laptop.
    tcng_socket: Option<String>,
    /// Microphone audio sent before the activation (the wake word itself).
    preroll_ms: u32,
    /// Gain (dB) on what goes to the session, with a soft limiter. The station's far-field VQE
    /// output is quiet (speech around -60 dBFS), too quiet for GPT-Live to hear reliably.
    /// The wake word is not affected (it reads the microphone before this).
    mic_gain_db: f32,
    /// Quiet this long after the last answer ends the conversation.
    idle_close_ms: u32,
    /// Hard limit per conversation (voice minutes are metered).
    max_call_s: u32,
    /// Waiting for an answer longer than this (no delegation running) goes back to listening.
    answer_timeout_ms: u32,
    /// Send silence while the assistant speaks: for speakers without echo cancellation.
    half_duplex: bool,
    /// With `half_duplex`: keep the microphone closed this long after the answer was heard
    /// (room echo tail).
    echo_tail_ms: u32,
    /// ALSA microphone: take this channel of a stereo capture (0 = left, 1 = right) instead of
    /// letting the stack average both (a one-sided wireless mic then loses 6 dB).
    mic_channel: Option<usize>,
    /// Development only, never on the station: save the microphone, the wake-word input and
    /// what is sent to GPT-Live as WAV files here (rotated), and log wake-word near misses.
    audio_debug_dir: Option<String>,
    /// GPT-Live voice: viola, cove, juniper, maple, spruce, ember, vale, breeze, arbor, sol.
    voice: String,
    /// The assistant's name (what its wake word calls it), told to both models.
    assistant_name: Option<String>,
    /// `male` | `female`: the grammatical gender it uses for itself (Russian past tense:
    /// «включил» / «включила»), whatever the voice sounds like. Unset: the models choose.
    assistant_gender: Option<String>,
    /// The language to speak by default.
    language: String,
    /// Proxy for OpenAI (HTTPS and the control channel): `socks5://…`, `http://…`.
    proxy: Option<String>,
    /// Sign-in file (`llmd login`); default `/data/librestation/var/codex-auth.json` on the
    /// station, `~/.config/librestation/codex-auth.json` elsewhere.
    auth_file: Option<String>,
    /// Refresh the sign-in when it nears expiry. Turn off only when `auth_file` is shared with
    /// the Codex CLI (`~/.codex/auth.json`): refresh tokens rotate, one holder signs the other out.
    auth_refresh: bool,
    /// Codex model answering delegations.
    think_model: String,
    think_effort: String,
    /// X search keys (else `TWITTERAPI_IO_API_KEY` / `GETXAPI_API_KEY` from the environment).
    twitterapi_key: Option<String>,
    getxapi_key: Option<String>,
    /// Research endpoints and Go-style durations; absent values use defaults/environment.
    twitterapi_base_url: Option<String>,
    getxapi_base_url: Option<String>,
    genius_base_url: Option<String>,
    sefaria_base_url: Option<String>,
    http_timeout: Option<String>,
    search_timeout: Option<String>,
    scrape_timeout: Option<String>,

    /// Sound played when a conversation starts (wake word or button), like the stock
    /// "I'm listening" earcon: `builtin` (a short soft chime), a WAV file path, or "" for none.
    earcon: String,
    /// Repeat a local three-note chime while maind reports a ringing timer.
    timer_chime: bool,
    /// Play a ringing wall-clock alarm, including during DND.
    alarm_chime: bool,
    /// Wake word (microWakeWord models); off when absent.
    wake_word: Option<WakeCfg>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct WakeCfg {
    /// Model manifests (`<name>.json` next to `<name>.tflite`), e.g. `wakeword/irina.json`.
    models: Vec<String>,
    /// Overrides the manifests' `probability_cutoff` (higher = fewer false wakes).
    cutoff: Option<f32>,
    /// Ignore further detections for this long.
    refractory_ms: u64,
}

impl Default for WakeCfg {
    fn default() -> Self {
        WakeCfg {
            models: vec!["wakeword/irina.json".into()],
            cutoff: None,
            refractory_ms: 2000,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mode: HwMode::Sim,
            outputs: OutputPolicy::default(),
            playback: "null".into(),
            voice_source: "maind".into(),
            session: "loopback".into(),
            live_model: gptlive::DEFAULT_MODEL.into(),
            focus_mode: "duck".into(),
            duck_level: 0.1,
            tcng_socket: None,
            preroll_ms: 300,
            mic_gain_db: 0.0,
            idle_close_ms: 3000,
            max_call_s: 600,
            answer_timeout_ms: 20_000,
            half_duplex: false,
            echo_tail_ms: 250,
            mic_channel: None,
            audio_debug_dir: None,
            voice: "viola".into(),
            assistant_name: None,
            assistant_gender: None,
            language: "Russian".into(),
            proxy: None,
            auth_file: None,
            auth_refresh: true,
            think_model: "gpt-6.1-terra".into(),
            think_effort: "low".into(),
            twitterapi_key: None,
            getxapi_key: None,
            twitterapi_base_url: None,
            getxapi_base_url: None,
            genius_base_url: None,
            sefaria_base_url: None,
            http_timeout: None,
            search_timeout: None,
            scrape_timeout: None,

            earcon: "builtin".into(),
            timer_chime: true,
            alarm_chime: true,
            wake_word: None,
        }
    }
}

impl Config {
    fn auth_path(&self) -> PathBuf {
        self.auth_file
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(auth::default_path)
    }
}

enum Msg {
    Api(ServerMsg),
    Maind(LinkEvent),
    Mediad(LinkEvent),
    Voice(Vec<i16>),
    VoiceUp(bool),
    /// A delegation (`id`) or a typed request (`None`) answered, for session `gen`.
    Thought {
        gen: u64,
        id: Option<String>,
        result: Result<Answer, String>,
    },
    /// The wake word was heard.
    Wake(ls_wake::Detection),
}

#[derive(Default, Clone)]
struct Place {
    city: Option<String>,
    country: Option<String>,
    /// POSIX TZ rule from maind (e.g. `MSK-3`).
    tz: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChimeSource {
    Alarm,
    Timer(u64),
}

struct Daemon {
    cfg: Config,
    api: Server,
    maind: Link,
    mediad: Link,
    tx: Sender<Msg>,
    assistant: Assistant,
    factory: Box<dyn SessionFactory>,
    thinker: Option<Arc<Thinker>>,
    mcp: mcp::Registry,
    announcement: Option<&'static str>,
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
    chime: Option<(ChimeSource, timer::Chime)>,
    /// Opt-in debug recordings (development only).
    debug: Option<debug::Debug>,
    session: Option<Box<dyn LiveSession>>,
    /// Incremented per session: late delegation answers of an old one are dropped.
    gen: u64,
    player: Option<Player>,
    /// mediad focus token and the mediad connection generation it belongs to.
    focus_token: Option<(u64, u64)>,
    /// Direct tidal-connect-ng controller (`tcng_socket`), used instead of mediad.
    tcng: Option<tcng::Tcng>,
    preroll: VecDeque<i16>,
    history: VecDeque<Turn>,
    place: Place,
    call_started: Option<Instant>,
    quiet_since: Option<Instant>,
    /// The server heard the user start a turn that has not ended yet.
    user_speaking: bool,
    thinking_since: Option<Instant>,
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
    /// Delegations seen in this session (to notice a typed request that got none).
    delegations_seen: u64,
    /// A replayed delegation must not create another timer or repeat another write.
    handled_ids: std::collections::HashSet<String>,
    /// Typed request waiting to see whether the voice delegates it: (text, when, delegations seen).
    typed: Option<(String, Instant, u64)>,
}

/// Received audio louder than this (RMS) counts as the assistant talking.
const VOICE_OUT_RMS: f32 = 150.0;
/// Output latency after a chunk's computed end (ALSA/PipeWire buffering) before it is surely
/// heard; the answer counts as played this long after its last loud sample.
const PLAYBACK_SLACK: Duration = Duration::from_millis(150);

fn rms(pcm: &[i16]) -> f32 {
    (pcm.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / pcm.len().max(1) as f32).sqrt()
}

/// Local time as people say it (the process TZ: maind's zone once known, else the system's).
fn local_time() -> String {
    // SAFETY: plain libc time conversion into a local struct.
    let tm = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    format!(
        "{}, {} {} {}, {:02}:{:02}",
        DAYS[(tm.tm_wday as usize) % 7],
        tm.tm_mday,
        MONTHS[(tm.tm_mon as usize) % 12],
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Uses maind's POSIX TZ rule for local time (set once per change, from the main thread).
fn set_tz(tz: &str) {
    extern "C" {
        fn tzset();
    }
    std::env::set_var("TZ", tz);
    // SAFETY: re-reads TZ; called from the main thread only.
    unsafe { tzset() };
}

impl Daemon {
    fn place_text(&self) -> String {
        let mut s = String::new();
        if let Some(c) = &self.place.city {
            s += &format!("The speaker is in {c}");
            if let Some(k) = &self.place.country {
                s += &format!(", {k}");
            }
            s += ". ";
        }
        s += &format!("Local time now: {}.", local_time());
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

    fn input(&mut self, i: Input) {
        if self.announcement.is_some()
            && self.assistant.state != State::Idle
            && i == Input::Activate
        {
            // Button/wake word starts a normal conversation, with its own session.
            self.input(Input::Cancel);
        }
        let before = self.assistant.state;
        let cmds = self.assistant.input(i.clone());
        if self.assistant.state != before {
            log::info!("{before:?} -> {:?} ({i:?})", self.assistant.state);
            // The answer is over: music asked for in it starts now, not when the talk closes.
            if let Some(t) = &self.tcng {
                if matches!(before, State::Speaking | State::Thinking)
                    && matches!(self.assistant.state, State::Listening | State::Idle)
                {
                    t.answered();
                }
            }
            self.api
                .emit("assistant.state", json!({ "state": self.assistant.state }));
            self.quiet_since = None;
            self.thinking_since = (self.assistant.state == State::Thinking).then(Instant::now);
        }
        for c in cmds {
            self.exec(c);
        }
    }

    fn exec(&mut self, c: Cmd) {
        match c {
            Cmd::Ring(state) => {
                if let Err(e) = self
                    .maind
                    .notify("ring.set_state", json!({ "state": state }))
                {
                    log::debug!("ring: {e}");
                }
            }
            Cmd::AcquireFocus => {
                if let Some(t) = &self.tcng {
                    return t.focus(true); // answered on its own thread, in order
                }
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
                if let Some(t) = &self.tcng {
                    return t.focus(false);
                }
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
                if let Some(mut s) = self.session.take() {
                    s.close();
                }
                self.call_started = None;
                self.announcement = None;
                self.typed = None;
                self.finish_pending = false;
            }
            Cmd::StopPlayback => {
                if let Some(mut p) = self.player.take() {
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
        match Player::start(&self.sink(), rate) {
            Ok(p) => {
                self.played(&pcm, rate, true);
                p.enqueue(pcm);
                self.earcon_player = Some(p); // dropping it would cut the sound
            }
            Err(e) => log::warn!("earcon: {e}"),
        }
    }

    fn update_chime(&mut self) {
        let source = if self.cfg.alarm_chime && self.alarm_ringing {
            Some(ChimeSource::Alarm)
        } else if self.cfg.timer_chime && !self.dnd {
            self.timer_ringing.map(ChimeSource::Timer)
        } else {
            None
        };
        if self.chime.as_ref().map(|(source, _)| *source) != source {
            self.chime = None;
            self.chime = source.and_then(|source| match timer::Chime::new(self.sink()) {
                Ok(chime) => {
                    log::info!("{source:?}: chime started");
                    Some((source, chime))
                }
                Err(e) => {
                    log::warn!("{source:?}: chime: {e}");
                    None
                }
            });
        }
    }

    fn sync_clock_alarm(&mut self, fallback: &Value) {
        if self.cfg.alarm_chime {
            let snapshot = self
                .maind
                .call("alarm.list", Value::Null)
                .unwrap_or_else(|e| {
                    if e.code != RpcError::NO_METHOD {
                        log::warn!("alarm.list: {e}");
                    }
                    fallback.clone()
                });
            self.alarm_ringing = snapshot["ringing"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
        }
        self.update_chime();
    }

    fn open_session(&mut self) {
        self.session_model = None;
        let brief = if self.announcement.is_some() {
            "This is a one-way notification. Speak only the supplied announcement once. Never delegate, ask questions or take actions.".into()
        } else {
            developer_brief(&format!(
                "{}{}\n{}",
                persona(&self.cfg),
                self.place_text(),
                self.mcp.brief()
            ))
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
                self.history.clear();
                self.call_started = Some(Instant::now());
                self.user_speaking = false;
                self.suppress_answer = false;
                self.finish_pending = false;
            }
            Err(e) => {
                log::error!("session: {e}");
                self.input(Input::Closed(true));
            }
        }
    }

    fn on_voice(&mut self, mut pcm: Vec<i16>) {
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
        let out = if gate { vec![0; pcm.len()] } else { pcm };
        if let Some(s) = self.session.as_mut() {
            if let Some(d) = &self.debug {
                d.write(debug::Stream::ToGpt, &out);
            }
            s.send_audio(&out);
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
        self.loud_until.is_some_and(|t| now < t + PLAYBACK_SLACK)
    }

    fn remember(&mut self, user: bool, text: String) {
        if text.is_empty() {
            return;
        }
        log::info!("{} {text}", if user { "you>" } else { "gpt>" });
        self.history.push_back(Turn { user, text });
        while self.history.len() > 12 {
            self.history.pop_front();
        }
    }

    fn delegation(&mut self, id: String, text: String) {
        if !self.handled_ids.insert(id.clone()) {
            return;
        }
        log::info!("delegation {id}: {text}");
        self.delegations_seen += 1;
        if text.trim().eq_ignore_ascii_case("conversation finished") {
            self.finish_pending = true;
            return;
        }
        self.think(Some(id), text);
    }

    /// Answers a request with the thinking model in the background (`id`: the delegation).
    fn think(&mut self, id: Option<String>, text: String) {
        self.input(Input::DelegationStarted);
        let (tx, gen) = (self.tx.clone(), self.gen);
        let Some(t) = self.thinker.clone() else {
            let _ = tx.send(Msg::Thought {
                gen,
                id,
                result: Ok(Answer::Speak(
                    "No thinking backend is connected; say that you cannot do this right now."
                        .into(),
                )),
            });
            return;
        };
        let recent: Vec<Turn> = self.history.iter().cloned().collect();
        let context = format!("{}{}", persona(&self.cfg), self.place_text());
        let mcp = self.mcp.snapshot();
        let cancelled = self.cancelled.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = match id.as_ref().and_then(|_| timer::direct(&t.device, &text)) {
                Some(reply) => Ok(Answer::Speak(reply)),
                None => t.answer(&text, &recent, &context, &mcp, &cancelled),
            };
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            match &result {
                Ok(Answer::Speak(a)) => {
                    log::info!("thought ({:.1}s): {a}", started.elapsed().as_secs_f32())
                }
                Ok(Answer::EndSession) => log::info!("end_session tool called"),
                Err(e) => log::warn!("thinking failed: {e}"),
            }
            let _ = tx.send(Msg::Thought { gen, id, result });
        });
    }

    fn on_thought(&mut self, gen: u64, id: Option<String>, result: Result<Answer, String>) {
        if gen != self.gen || self.session.is_none() {
            return;
        }
        let text = match result {
            Ok(Answer::EndSession) => return self.input(Input::Finished),
            Ok(Answer::Speak(text)) => text,
            Err(_) => {
                "Tell the user that looking this up failed, so you cannot answer right now.".into()
            }
        };
        if let Some(s) = self.session.as_mut() {
            s.append(&text, Channel::Speak, id.as_deref());
        }
        self.input(Input::DelegationDone);
    }

    /// GPT-Live delegates spoken requests but not typed ones: it says "one moment" and does
    /// nothing. When a typed request got no delegation, ask the thinking model directly.
    fn typed_fallback(&mut self, now: Instant) {
        let Some((text, at, seen)) = self.typed.clone() else {
            return;
        };
        if self.delegations_seen != seen {
            self.typed = None;
            return;
        }
        if now.duration_since(at) < Duration::from_secs(6) || self.voice_out_recent(now) {
            return;
        }
        self.typed = None;
        let last = self
            .history
            .iter()
            .rev()
            .find(|t| !t.user)
            .map(|t| t.text.to_lowercase())
            .unwrap_or_default();
        let deferred = [
            "минут",
            "секунд",
            "посмотр",
            "гляну",
            "уточн",
            "провер",
            "узна",
            "moment",
            "let me",
            "check",
        ]
        .iter()
        .any(|p| last.contains(p));
        // No real answer either ("Hmm.", "one moment"): think it through directly.
        if deferred || last.chars().count() < 25 {
            log::info!("typed request not delegated, asking the thinking model directly");
            self.think(None, text);
        }
    }

    fn tick(&mut self, now: Instant) {
        if let Some((_, chime)) = &mut self.chime {
            chime.tick(now);
        } else if self.assistant.can_announce(self.dnd) && now >= self.next_announcement {
            if let Some(outcome) = self.mcp.take_notice() {
                self.next_announcement = now + Duration::from_secs(15);
                self.api
                    .emit("assistant.mcp_completion", json!({"outcome":outcome}));
                // No text from an event is interpreted as a prompt.
                self.announcement = Some(match outcome {
                    ls_mcp::Outcome::Completed => "Задача в T3 Code выполнена.",
                    ls_mcp::Outcome::Failed => "Задача в T3 Code завершилась с ошибкой.",
                    ls_mcp::Outcome::Interrupted => "Выполнение задачи в T3 Code прервано.",
                    ls_mcp::Outcome::Cancelled => "Задача в T3 Code отменена.",
                });
                self.input(Input::Activate);
            }
        }
        let events = self.session.as_mut().map(|s| s.poll()).unwrap_or_default();
        // A filter event can share a batch with a delegation, audio or a socket
        // close. Discard the whole batch and stop further tools for that turn.
        if events.contains(&SessionEvent::ContentFiltered) {
            log::warn!("GPT-Live stopped generation (content_filter)");
            self.last_error = Some("content_filter");
            self.api
                .emit("assistant.error", json!({"code":"content_filter"}));
            let notify = self.announcement.is_none();
            self.input(Input::Closed(true));
            if notify && self.assistant.can_announce(self.dnd) {
                // One status message in a clean, microphone-free session. No
                // transcript, buffered speech or previous reply is resubmitted.
                self.announcement =
                    Some("Голосовой сервис остановил ответ из-за фильтра содержимого.");
                self.input(Input::Activate);
            }
            return;
        }
        for e in events {
            match e {
                SessionEvent::ContentFiltered => unreachable!(),
                SessionEvent::Model(model) => {
                    log::info!("gpt-live: server reports {model}");
                    self.session_model = Some(model);
                }
                SessionEvent::EndSession => {
                    log::info!("end_session delegated by the voice");
                    // Discard the rest of the batch, including any queued reply audio.
                    return self.input(Input::Finished);
                }
                SessionEvent::Ready => {
                    log::info!("conversation started");
                    self.input(Input::Ready);
                    if let Some(text) = self.announcement {
                        self.input(Input::UserTurn);
                        if let Some(session) = self.session.as_mut() {
                            session.append(text, Channel::Speak, None);
                        }
                    }
                }
                SessionEvent::UserSpeaking => {
                    self.user_speaking = true;
                    self.input(Input::UserSpeaking);
                }
                SessionEvent::UserTurn(t) => {
                    self.user_speaking = false;
                    self.remember(true, t);
                    self.input(Input::UserTurn);
                }
                SessionEvent::AssistantSpeaking => {
                    self.suppress_answer = false; // a new answer
                    self.input(Input::AssistantSpeaking);
                }
                SessionEvent::AssistantTurn(t) => {
                    self.remember(false, t);
                    self.input(Input::AssistantTurn);
                    if self.announcement.is_some() {
                        self.finish_pending = true;
                    }
                }
                SessionEvent::Audio(_) if self.suppress_answer => {}
                SessionEvent::Audio(pcm) => {
                    if self.player.is_none() {
                        let rate = self
                            .session
                            .as_ref()
                            .map(|s| s.output_rate())
                            .unwrap_or(48000);
                        match Player::start(&self.sink(), rate) {
                            Ok(p) => self.player = Some(p),
                            Err(e) => log::error!("playback: {e}"),
                        }
                    }
                    let loud = rms(&pcm) > VOICE_OUT_RMS;
                    let rate = self
                        .session
                        .as_ref()
                        .map(|s| s.output_rate())
                        .unwrap_or(48000);
                    self.played(&pcm, rate, loud);
                    if let Some(p) = &self.player {
                        p.enqueue(pcm);
                    }
                    if loud && self.assistant.state != State::Speaking {
                        self.input(Input::AnswerAudio);
                    }
                }
                SessionEvent::Delegation { .. } if self.announcement.is_some() => {}
                SessionEvent::Delegation { id, text } => self.delegation(id, text),
                SessionEvent::Closed(why) => {
                    log::warn!("session closed: {why}");
                    return self.input(Input::Closed(true));
                }
            }
        }
        let playing = self.voice_out_recent(now);
        if self.assistant.state == State::Speaking && !playing {
            self.input(Input::PlaybackFinished);
        }
        if self.finish_pending
            && !playing
            && matches!(self.assistant.state, State::Listening | State::Thinking)
        {
            self.finish_pending = false;
            log::info!("conversation finished by the voice");
            self.input(Input::Finished);
        }
        // Quiet after the last answer: end the conversation.
        // (Not while the user is still talking: a long sentence is not silence.)
        if self.assistant.state == State::Listening
            && self.assistant.delegations() == 0
            && self.typed.is_none()
            && !playing
            && !self.user_speaking
        {
            let q = *self.quiet_since.get_or_insert(now);
            if now.duration_since(q) > Duration::from_millis(self.cfg.idle_close_ms as u64) {
                log::info!("conversation idle, closing");
                self.input(Input::IdleTimeout);
            }
        } else {
            self.quiet_since = None;
        }
        if self.thinking_since.is_some_and(|t| {
            now.duration_since(t) > Duration::from_millis(self.cfg.answer_timeout_ms as u64)
        }) && self.assistant.delegations() == 0
        {
            log::warn!("no answer in time");
            self.thinking_since = None;
            self.input(Input::IdleTimeout);
        }
        self.typed_fallback(now);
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

fn load_earcon(spec: &str) -> Option<(Vec<i16>, u32)> {
    match spec {
        "" => None,
        "builtin" => {
            let rate = 48_000.0;
            let n = (rate * 0.22) as usize;
            let pcm = (0..n)
                .map(|i| {
                    let t = i as f32 / rate;
                    let (f, t0) = if t < 0.09 {
                        (880.0, 0.0)
                    } else {
                        (1318.5, 0.09)
                    };
                    let lt = t - t0;
                    // Fast attack, exponential decay per note.
                    let env = (lt / 0.004).min(1.0) * (-lt / 0.045).exp();
                    (0.25 * env * (2.0 * std::f32::consts::PI * f * t).sin() * 32767.0) as i16
                })
                .collect();
            Some((pcm, 48_000))
        }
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

/// Who the assistant is: its name and the gender it speaks of itself in; "" when unset.
fn persona(cfg: &Config) -> String {
    let mut s = String::new();
    if let Some(name) = cfg
        .assistant_name
        .as_deref()
        .filter(|n| !n.trim().is_empty())
    {
        s += &format!("- Your name is {name}.\n");
    }
    match cfg.assistant_gender.as_deref() {
        Some("male") => s += "- Speak of yourself in the masculine gender (Russian: «включил», «нашёл», «я готов»), \
                              never the feminine, whatever your voice sounds like.\n",
        Some("female") => s += "- Speak of yourself in the feminine gender (Russian: «включила», «нашла», «я готова»).\n",
        _ => {}
    }
    s
}

const AMBIENT_RULE: &str = "- Delegate requests about music animations on the speaker's top LED ring (кольцо, светомузыка). \
    Include the requested mode (auto, ball, blink, disco, polar, off). Changing the ring does not skip a song or change the rear light.\n\
    - You can control this speaker's own rear light strip (задняя полоска, подсветка колонки, амбилайт). \
    Delegate requests to check it, switch it on or off, change color or brightness, fade or cycle effects (static, breathing, rainbow, candle). \
    Include the requested settings and wait for the result before confirming. This is separate from room lights and do-not-disturb.\n";

fn instructions(cfg: &Config) -> String {
    format!(
        "You are the voice assistant of a smart speaker at someone's home. Speak {lang} unless the user speaks another language; then use theirs.\n\
         {persona}\
         - This is a spoken conversation: short, warm, natural replies, one or two sentences. No lists, no markdown.\n\
         {end_session}\
         {timer}{alarm}\
         {AMBIENT_RULE}\
         {home}\
         - For other speaker actions and current events, delegate: \
         delegation is how you ask your client, which can act and look things up. Say a very short \"one moment\" (in the user's language) and delegate, then say the result as your own words.\n\
         - Never mention delegation, the client, channels or context messages.",
        lang = cfg.language,
        timer = timer::VOICE,
        alarm = timer::ALARM_VOICE,
        home = if hass::configured() { hass::VOICE } else { "" },
        persona = persona(cfg),
        end_session = end_session_rule(),
    )
}

fn end_session_rule() -> String {
    format!(
        "- You can end this voice session. When the user wants you to stop speaking, stop listening or end the conversation, immediately delegate exactly \"{}\" as the entire message. Stay silent, even if interrupted or addressed rudely. Do not acknowledge, refuse or wait. Keep the session open for requests to control media, timers or alarms, quoted commands and questions about this feature.\n",
        session::END_SESSION
    )
}

fn developer_brief(place: &str) -> String {
    format!(
        "SPEAKER BRIEF:\n{place}\n\
         {end_session}\
         {timer}{alarm}\
         {AMBIENT_RULE}\
         {home}\
         - Reminders: delegate.\n\
         - Volume, music (play, pause, next, what is playing), do-not-disturb, lights: you do NOT do them yourself: delegate.\n\
         - Weather, news, prices, schedules, anything that changes over time or that you are not sure of: you do NOT answer from memory: delegate.\n\
         - The time or date in other places, time differences, holidays and days off (yours or another country's or religion's): delegate, the client has exact clocks and calendars.\n\
         - When the user says goodbye or thanks and wants nothing else, say a short goodbye and delegate \"conversation finished\".\n\
         - Anything else you can answer yourself, answer directly.",
        home = if hass::configured() { hass::VOICE } else { "" },
        end_session = end_session_rule(),
        timer = timer::VOICE,
        alarm = timer::ALARM_VOICE,
    )
}

/// `llmd music …` through a running llmd (`music.call` on its socket): None when no llmd
/// with a TIDAL receiver is running, so the command may talk to the receiver itself.
fn music_via_daemon(method: &str, params: &Value) -> Option<Result<Value, String>> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let candidates = [
        socket_path(services::LLMD),
        PathBuf::from(runtime).join("librestation/llmd.sock"), // where talk.sh puts it
    ];
    for path in candidates {
        let Ok(c) = ls_ipc::Client::connect(&path, |_| {}, || {}) else {
            continue;
        };
        return match c.call(
            "music.call",
            json!({ "method": method, "params": params }),
            Duration::from_secs(40),
        ) {
            Ok(v) => Some(Ok(v)),
            // An older llmd, or one without tcng_socket: it holds no receiver connection.
            Err(e) if e.code == RpcError::NO_METHOD || e.code == RpcError::REFUSED => None,
            Err(e) => Some(Err(e.message)),
        };
    }
    None
}

/// SIGTERM/SIGINT (supervise.sh --stop, a deploy, Ctrl-C): close the speakers before exiting.
/// A process that dies with a playback device open leaves the speaker dmix (shared with TIDAL)
/// dead for whoever opens it next.
fn handle_signals() {
    // SAFETY: signal-mask calls on a local set, made before any other thread exists, so every
    // thread inherits the mask and only `sigwait` below ever receives these signals.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    let spawned = std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut sig: libc::c_int = 0;
            // SAFETY: waits on the signal set blocked above.
            unsafe { libc::sigwait(&set, &mut sig) };
            log::info!("signal {sig}: closing the speakers, exiting");
            audio::shutdown_playback(Duration::from_secs(1));
            std::process::exit(0);
        });
    if let Err(e) = spawned {
        log::error!("signal thread: {e}");
    }
}

/// Rear light commands need no event subscription. Reconnect for each request.
fn ambient_call(method: &str, params: Value) -> Result<Value, String> {
    let client = ls_ipc::Client::connect(socket_path(services::AMBILIGHTD), |_| {}, || {})
        .map_err(|e| format!("rear light unavailable: {e}"))?;
    client
        .call(method, params, Duration::from_secs(2))
        .map_err(|e| e.to_string())
}

fn main() {
    ls_ipc::init_logging("llmd");
    handle_signals();
    let args: Vec<String> = std::env::args().collect();
    let cfg: Config = match args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
    {
        Some(p) => match std::fs::read_to_string(p)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("llmd: {p}: {e}");
                std::process::exit(2);
            }
        },
        None => Config::default(),
    };
    let agent = match net::agent(cfg.proxy.as_deref(), Duration::from_secs(30)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("llmd: {e}");
            std::process::exit(2);
        }
    };
    // `llmd music <method> [params] [--config f]`: the music tools' calls by hand, through the
    // same tidal-connect-ng controller llmd uses (`tcng_socket`, default /tmp/tisoc-controller).
    if args.get(1).map(String::as_str) == Some("music") {
        let Some(method) = args.get(2).filter(|m| !m.starts_with("--")) else {
            eprintln!("usage: llmd music <music.search|music.play|...|media.command|media.status> [json] [--config f]");
            std::process::exit(2);
        };
        let params = match args.get(3).filter(|a| !a.starts_with("--")) {
            Some(t) => serde_json::from_str(t).unwrap_or_else(|e| {
                eprintln!("llmd: params: {e}");
                std::process::exit(2)
            }),
            None => json!({}),
        };
        // The receiver serves one controller: through a running llmd, so it is not kicked off.
        let result = match music_via_daemon(method, &params) {
            Some(r) => r,
            None => {
                let path = cfg
                    .tcng_socket
                    .clone()
                    .unwrap_or_else(|| "/tmp/tisoc-controller".into());
                let t = tcng::Tcng::spawn(PathBuf::from(path), None);
                t.sync(Duration::from_secs(2)); // connect and hear the current state
                t.call(method, params)
            }
        };
        match result {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                std::process::exit(0)
            }
            Err(e) => {
                eprintln!("llmd: {e}");
                std::process::exit(1)
            }
        }
    }
    if args.get(1).map(String::as_str) == Some("login") {
        match auth::device_login(&agent, &cfg.auth_path()) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("llmd login: {e}");
                std::process::exit(1);
            }
        }
    }

    let (tx, rx) = mpsc::channel();
    let api = match Server::bind(socket_path(services::LLMD), tx.clone(), Msg::Api) {
        Ok(s) => s,
        Err(e) => {
            log::error!("bind: {e}");
            std::process::exit(1);
        }
    };
    // The microphone: 48 kHz straight from ALSA (full band for GPT-Live), 16 kHz from maind.
    let mic_rate: u32 = if cfg.voice_source.starts_with("alsa:") {
        48_000
    } else {
        16_000
    };
    let debug = cfg.audio_debug_dir.as_ref().and_then(|d| {
        match debug::Debug::start(PathBuf::from(d), mic_rate) {
            Ok(dbg) => {
                log::warn!("audio debug recordings in {d} (development only)");
                Some(dbg)
            }
            Err(e) => {
                log::error!("audio debug: {e}");
                None
            }
        }
    });
    // Wake word on its own thread, fed by the capture thread directly (≈ 5 s of queue), so a
    // busy main loop never delays or drops its audio. An empty block marks a gap: reset.
    let mut tap = audio::Tap {
        debug: debug.clone(),
        ..Default::default()
    };
    if let Some(w) = cfg.wake_word.as_ref() {
        let mut dets = Vec::new();
        for m in &w.models {
            match ls_wake::MicroWakeWord::load(std::path::Path::new(m)) {
                Ok(mut d) => {
                    if let Some(c) = w.cutoff {
                        d.cutoff = c;
                    }
                    d.set_refractory_ms(w.refractory_ms);
                    log::info!("wake word «{}» (cutoff {})", d.word, d.cutoff);
                    dets.push(d);
                }
                Err(e) => log::error!("wake word: {e}"),
            }
        }
        if !dets.is_empty() {
            let (wtx, wrx) = mpsc::sync_channel::<Vec<i16>>(250);
            let (tx, dbg, dropped) = (tx.clone(), debug.clone(), tap.wake_dropped.clone());
            let spawned = std::thread::Builder::new()
                .name("wakeword".into())
                .spawn(move || {
                    let mut down = audio::Down3::default();
                    let mut last_report = Instant::now();
                    let mut fired = false;
                    for pcm in wrx {
                        if pcm.is_empty() {
                            for d in dets.iter_mut() {
                                let _ = d.reset();
                            }
                            down = audio::Down3::default();
                            continue;
                        }
                        let pcm16 = if mic_rate == 48_000 {
                            let mut o = Vec::with_capacity(pcm.len() / 3);
                            down.push(&pcm, &mut o);
                            o
                        } else {
                            pcm
                        };
                        if let Some(d) = &dbg {
                            d.write(debug::Stream::Wake, &pcm16);
                        }
                        for d in dets.iter_mut() {
                            match d.feed(&pcm16) {
                                Ok(Some(hit)) => {
                                    fired = true;
                                    if tx.send(Msg::Wake(hit)).is_err() {
                                        return;
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => log::error!("wake word: {e}"),
                            }
                        }
                        // Near misses: what the detector thought, once a second, when it was close.
                        if last_report.elapsed() >= Duration::from_secs(1) {
                            last_report = Instant::now();
                            for d in dets.iter_mut() {
                                let peak = d.take_peak();
                                if !fired && peak >= 0.5 && peak <= d.cutoff {
                                    log::info!(
                                        "wake word «{}» near miss: {peak:.3} (cutoff {})",
                                        d.word,
                                        d.cutoff
                                    );
                                }
                            }
                            fired = false;
                            let lost = dropped.swap(0, std::sync::atomic::Ordering::Relaxed);
                            if lost > 0 {
                                log::warn!("wake word fell behind: {lost} audio blocks dropped");
                            }
                        }
                    }
                });
            match spawned {
                Ok(_) => tap.wake = Some(wtx),
                Err(e) => log::error!("wake word thread: {e}"),
            }
        }
    }
    let maind = Link::spawn(
        "maind",
        socket_path(services::MAIND),
        vec![
            "assistant.".into(),
            "mic.".into(),
            "dnd.".into(),
            "timer.".into(),
            "alarm.changed".into(),
        ],
        tx.clone(),
        Msg::Maind,
    );
    let tcng = cfg.tcng_socket.as_ref().map(|p| {
        let duck = (cfg.focus_mode == "duck").then(|| cfg.duck_level.clamp(0.0, 1.0));
        log::info!(
            "music: tidal-connect-ng at {p} directly (no mediad), focus {}",
            cfg.focus_mode
        );
        tcng::Tcng::spawn(PathBuf::from(p), duck)
    });
    let mediad = Link::spawn(
        "mediad",
        socket_path(services::MEDIAD),
        vec![],
        tx.clone(),
        Msg::Mediad,
    );
    match cfg.voice_source.strip_prefix("alsa:") {
        Some(dev) => audio::spawn_alsa_reader(
            dev.to_string(),
            mic_rate,
            cfg.mic_channel,
            tx.clone(),
            Msg::Voice,
            Msg::VoiceUp,
            tap,
        ),
        None => audio::spawn_voice_reader(
            socket_path(services::VOICE),
            tx.clone(),
            Msg::Voice,
            Msg::VoiceUp,
            tap,
        ),
    }

    let tokens = Arc::new(auth::TokenSource::new(
        cfg.auth_path(),
        agent.clone(),
        cfg.auth_refresh,
    ));
    let (factory, thinker): (Box<dyn SessionFactory>, Option<Arc<Thinker>>) =
        match cfg.session.as_str() {
            "loopback" => (Box::new(LoopbackFactory), None),
            "gpt-live" => {
                if let Err(e) = tokens.creds(false) {
                    log::error!("{e}");
                }
                let (m, md, direct) = (maind.clone(), mediad.clone(), tcng.clone());
                let device: thinker::DeviceCall =
                    Arc::new(move |svc: &str, method: &str, p: Value| {
                        if let (Some(t), "mediad") = (&direct, svc) {
                            return t.call(method, p);
                        }
                        let link = match svc {
                            services::MAIND => &m,
                            services::MEDIAD => &md,
                            services::AMBILIGHTD => return ambient_call(method, p),
                            _ => return Err(format!("unknown service {svc}")),
                        };
                        // music.* and transport (seek/shuffle/repeat on an app's queue) wait for
                        // the provider; mediad answers within 20 s.
                        if method.starts_with("music.") || method == "media.command" {
                            link.call_timeout(method, p, std::time::Duration::from_secs(25))
                        } else {
                            link.call(method, p)
                        }
                        .map_err(|e| match e.data {
                            // The reason (not_found, auth_required, ...) is what the model needs.
                            Some(d) => format!("{} ({})", e.message, d),
                            None => e.to_string(),
                        })
                    });
                let th = Thinker {
                    agent: agent.clone(),
                    tokens: tokens.clone(),
                    search: Arc::new(search::Search::with_timeout(
                        agent.clone(),
                        tools::duration(cfg.search_timeout.as_deref(), "SEARCH_TIMEOUT", 20)
                            .unwrap_or_else(|e| {
                                log::error!("research tools: {e}");
                                std::process::exit(2)
                            }),
                    )),
                    x: Arc::new(
                        xsearch::XSearch::configured(
                            agent.clone(),
                            xsearch::XKeys::resolve(
                                cfg.twitterapi_key.clone(),
                                cfg.getxapi_key.clone(),
                            ),
                            &cfg,
                        )
                        .unwrap_or_else(|e| {
                            log::error!("research tools: {e}");
                            std::process::exit(2)
                        }),
                    ),
                    research: tools::Tools::new(agent.clone(), &cfg).unwrap_or_else(|e| {
                        log::error!("research tools: {e}");
                        std::process::exit(2)
                    }),
                    device,
                    model: cfg.think_model.clone(),
                    effort: cfg.think_effort.clone(),
                };
                let f = gptlive::GptLiveFactory {
                    cfg: gptlive::LiveConfig {
                        model: cfg.live_model.clone(),
                        voice: cfg.voice.clone(),
                        instructions: instructions(&cfg),
                        proxy: cfg.proxy.clone(),
                        mic_rate,
                    },
                    tokens: tokens.clone(),
                    agent: agent.clone(),
                };
                (Box::new(f), Some(Arc::new(th)))
            }
            other => {
                eprintln!("llmd: unknown session backend {other}");
                std::process::exit(2);
            }
        };

    let mut d = Daemon {
        cfg,
        api,
        maind,
        mediad,
        tx,
        assistant: Assistant::default(),
        factory,
        thinker,
        mcp: mcp::Registry::default(),
        announcement: None,
        last_error: None,
        session_model: None,
        cancelled: Arc::new(AtomicBool::new(false)),
        next_announcement: Instant::now(),
        dnd: true,
        debug,
        earcon: Vec::new(),
        earcon_player: None,
        timer_ringing: None,
        alarm_ringing: false,
        chime: None,
        session: None,
        gen: 0,
        player: None,
        focus_token: None,
        tcng: tcng.clone(),
        preroll: VecDeque::new(),
        history: VecDeque::new(),
        place: Place::default(),
        call_started: None,
        quiet_since: None,
        user_speaking: false,
        thinking_since: None,
        finish_pending: false,
        play_end: None,
        loud_until: None,
        suppress_answer: false,
        mic_rate,
        delegations_seen: 0,
        handled_ids: Default::default(),
        typed: None,
    };
    if let Err(e) = d.mcp.reload() {
        log::warn!("MCP disabled: {e}");
    }
    d.earcon = load_earcons(&d.cfg.earcon);
    log::info!(
        "llmd ready on {} (session {}, voice from {})",
        d.api.path().display(),
        d.cfg.session,
        d.cfg.voice_source
    );
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Msg::Api(ServerMsg::Request { client, req })) => {
                let r = match req.method.as_str() {
                    "mcp.status" => Ok(d.mcp.status()),
                    "mcp.reload" => d.mcp.reload().map_err(RpcError::refused),
                    "assistant.status" => Ok(json!({
                        "state": d.assistant.state,
                        "focus": d.focus_token.map(|(_, t)| t),
                        "delegations": d.assistant.delegations(),
                        "last_error": d.last_error,
                        "live_model": (d.cfg.session == "gpt-live").then_some(&d.cfg.live_model),
                        "session_model": d.session_model,
                        "history": d.history.iter().map(|t| json!({ "user": t.user, "text": t.text })).collect::<Vec<_>>(),
                    })),
                    "assistant.activate" => {
                        d.input(Input::Activate);
                        Ok(Value::Null)
                    }
                    "assistant.cancel" => {
                        d.input(Input::Cancel);
                        Ok(Value::Null)
                    }
                    // Typed input for testing; `context: true` adds silent background facts.
                    "assistant.say" if d.announcement.is_some() => {
                        Err(RpcError::refused("announcement in progress"))
                    }
                    "assistant.say" => match (req.params["text"].as_str(), d.session.as_mut()) {
                        (Some(t), Some(s)) if req.params["context"].as_bool() == Some(true) => {
                            s.append(t, Channel::Silent, None);
                            Ok(Value::Null)
                        }
                        (Some(t), Some(s)) => {
                            s.append(&format!("The user typed: {t}"), Channel::Speak, None);
                            d.typed = Some((t.to_string(), Instant::now(), d.delegations_seen));
                            d.remember(true, t.to_string());
                            Ok(Value::Null)
                        }
                        (None, _) => Err(RpcError::bad_params("text required")),
                        (_, None) => Err(RpcError::refused(
                            "no conversation: assistant.activate first",
                        )),
                    },
                    // `llmd music …` from a shell: the music tools' calls over this daemon's
                    // receiver connection (the receiver takes one controller only).
                    "music.call" => match &d.tcng {
                        Some(t) => {
                            let (t, api, id) = (t.clone(), d.api.clone(), req.id);
                            let method = req.params["method"].as_str().unwrap_or("").to_string();
                            let params = req.params["params"].clone();
                            std::thread::spawn(move || {
                                let r = t
                                    .call(&method, params)
                                    .map_err(|e| RpcError::new(RpcError::PROVIDER, e));
                                api.reply(client, id, r);
                            });
                            continue; // answered by that thread
                        }
                        None => Err(RpcError::refused("llmd has no tcng_socket")),
                    },
                    m => Err(RpcError::no_method(m)),
                };
                d.api.reply(client, req.id, r);
            }
            Ok(Msg::Api(_)) => {}
            Ok(Msg::Maind(LinkEvent::Event(e))) => match e.event.as_str() {
                "assistant.activate" => d.input(Input::Activate),
                "assistant.cancel" => d.input(Input::Cancel),
                "mic.muted" => d.input(Input::MicMuted(e.data["muted"].as_bool().unwrap_or(false))),
                "timer.finished" => {
                    d.timer_ringing = e.data["id"].as_u64();
                    d.update_chime();
                }
                "timer.dismissed" => {
                    if d.timer_ringing == e.data["id"].as_u64() {
                        d.timer_ringing = None;
                        d.update_chime();
                    }
                }
                "alarm.changed" => d.sync_clock_alarm(&e.data),
                "dnd.changed" => {
                    d.dnd = e.data["on"] != false;
                    d.update_chime();
                    if d.dnd && d.announcement.is_some() {
                        d.input(Input::Cancel);
                    }
                }
                _ => {}
            },
            Ok(Msg::Maind(LinkEvent::Connected)) => {
                if let Ok(v) = d.maind.call("mic.get", Value::Null) {
                    d.input(Input::MicMuted(v["muted"].as_bool().unwrap_or(false)));
                }
                d.dnd = !d
                    .maind
                    .call("dnd.get", Value::Null)
                    .is_ok_and(|v| v["on"] == false);
                d.timer_ringing = d
                    .maind
                    .call("timer.list", Value::Null)
                    .ok()
                    .and_then(|v| v["ringing"]["id"].as_u64());
                d.sync_clock_alarm(&Value::Null);
                if let Ok(v) = d.maind.call("geo.get", Value::Null) {
                    let s = |x: &Value| x.as_str().map(str::to_string);
                    let place = Place {
                        city: s(&v["geo"]["city"]),
                        country: s(&v["geo"]["country"]),
                        tz: s(&v["tz"]),
                    };
                    if let Some(tz) = place
                        .tz
                        .as_deref()
                        .filter(|tz| d.place.tz.as_deref() != Some(*tz))
                    {
                        set_tz(tz);
                    }
                    tools::clock::set_home_zone(s(&v["geo"]["timezone"]));
                    d.place = place;
                }
                // maind (re)started, or llmd did: show what the assistant is doing now.
                let ring = match d.assistant.state {
                    State::Idle => "idle",
                    State::Connecting | State::Listening => "listening",
                    State::Thinking => "processing",
                    State::Speaking => "speaking",
                };
                let _ = d.maind.notify("ring.set_state", json!({ "state": ring }));
            }
            Ok(Msg::Mediad(LinkEvent::Disconnected)) => {
                // The token died with its connection (numbers get reused after a restart). The
                // event may be stale: keep a token acquired on the current connection.
                if d.focus_token
                    .is_some_and(|(g, _)| Some(g) != d.mediad.generation())
                {
                    d.focus_token = None;
                }
            }
            Ok(Msg::Mediad(LinkEvent::Connected)) => {
                if d.focus_token
                    .is_some_and(|(g, _)| Some(g) != d.mediad.generation())
                {
                    d.focus_token = None;
                }
                if d.assistant.state != State::Idle {
                    d.exec(Cmd::AcquireFocus);
                }
            }
            Ok(Msg::Maind(LinkEvent::Disconnected)) => {
                d.dnd = true;
                d.timer_ringing = None;
                d.alarm_ringing = false;
                d.update_chime();
                if d.announcement.is_some() {
                    d.input(Input::Cancel);
                }
            }
            Ok(Msg::Mediad(_)) => {}
            Ok(Msg::Voice(pcm)) => d.on_voice(pcm),
            Ok(Msg::Wake(hit)) => {
                log::info!("wake word «{}» ({:.3})", hit.word, hit.probability);
                d.api.emit(
                    "assistant.wake",
                    json!({ "word": hit.word, "probability": hit.probability }),
                );
                d.input(Input::Activate);
            }
            Ok(Msg::VoiceUp(up)) => {
                log::info!("voice input {}", if up { "up" } else { "down" });
                if !up {
                    d.input(Input::Closed(true));
                }
            }
            Ok(Msg::Thought { gen, id, result }) => d.on_thought(gen, id, result),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        d.tick(Instant::now());
    }
}

#[cfg(test)]
mod persona_tests {
    use super::*;

    #[test]
    fn persona_names_the_assistant_and_its_gender() {
        let mut cfg = Config::default();
        assert_eq!(persona(&cfg), "");
        cfg.assistant_name = Some("Мойша".into());
        cfg.assistant_gender = Some("male".into());
        let p = persona(&cfg);
        assert!(p.contains("Your name is Мойша.") && p.contains("masculine"));
        assert!(instructions(&cfg).contains("Мойша"));
    }
}
