//! `llmd` — the assistant. Independent of the platform: it may crash or restart at any time;
//! maind keeps the device working and mediad releases its focus when it disconnects.
//!
//! A conversation is one GPT-Live session (WebRTC, `gptlive.rs`): opened by the action button
//! (`assistant.activate` from maind) or `lsctl llmd assistant.activate`, kept while the user and
//! the assistant talk — the server detects turns — and closed after a pause. The voice
//! delegates requests to the built-in Codex thinker or an optional paired backend.
//! The live voice speaks the result.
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
mod delegation;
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
mod reply;
mod search;
mod session;
mod wake;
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
mod weather;
mod xsearch;

use assistant::{Assistant, Cmd, Input, State, Timeout};
use ls_hal::playback::{handle_signals, rms, Player, Sink};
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
use thinker::{external, Answer, Thinker, Turn};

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
    /// Opt in to maind's two synchronized VQE outputs on Orion.
    dual_vqe: bool,
    reply: reply::Config,
    /// Show forecast pictures in sync with GPT-Live playback on the built-in display.
    weather_display: bool,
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
    /// Optional BNR threshold for a corroborated two-channel hit during music.
    playback_cutoff: Option<f32>,
    /// Optional threshold for closely matching peaks in both VQE outputs.
    paired_cutoff: Option<f32>,
    /// Optional paired threshold for an isolated word after a quiet baseline.
    quiet_paired_cutoff: Option<f32>,
    /// Minimum rise over sustained external sound on Orion. Zero disables it.
    background_margin_db: f32,
    /// Ignore further detections for this long.
    refractory_ms: u64,
}

impl Default for WakeCfg {
    fn default() -> Self {
        WakeCfg {
            models: vec!["wakeword/irina.json".into()],
            cutoff: None,
            playback_cutoff: None,
            paired_cutoff: None,
            quiet_paired_cutoff: None,
            background_margin_db: 4.0,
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
            dual_vqe: false,
            reply: reply::Config::default(),
            weather_display: true,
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
    Voice(ls_ipc::voice::Block),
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
    mediad: Link,
    tx: Sender<Msg>,
    assistant: Assistant,
    factory: Box<dyn SessionFactory>,
    thinker: Option<Arc<Thinker>>,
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
    /// Opt-in debug recordings (development only).
    debug: Option<debug::Debug>,
    session: Option<Box<dyn LiveSession>>,
    /// Incremented per session: late delegation answers of an old one are dropped.
    gen: u64,
    player: Option<Player>,
    weather: weather::Weather,
    /// mediad focus token and the mediad connection generation it belongs to.
    focus_token: Option<(u64, u64)>,
    /// Direct tidal-connect-ng controller (`tcng_socket`), used instead of mediad.
    tcng: Option<tcng::Tcng>,
    preroll: VecDeque<i16>,
    reply: reply::Reply,
    wake: wake::Monitor,
    speech_input: audio::SpeechInput,
    history: VecDeque<Turn>,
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
        Self {
            config_path: None,
            reply: reply::Reply::new(reply_config),
            wake: wake::Monitor::default(),
            speech_input: audio::SpeechInput::default(),
            cfg,
            api,
            maind,
            mediad,
            tx,
            assistant: Assistant::default(),
            factory,
            thinker: None,
            external: None,
            reload_after_session: false,
            mcp: mcp::Registry::default(),
            announcement: None,
            last_error: None,
            session_model: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            next_announcement: Instant::now(),
            dnd: true,
            debug: None,
            earcon: Vec::new(),
            earcon_player: None,
            timer_ringing: None,
            alarm_ringing: false,
            session: None,
            gen: 0,
            player: None,
            weather: weather::Weather::default(),
            focus_token: None,
            tcng: None,
            preroll: VecDeque::new(),
            history: VecDeque::new(),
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
        s += &format!("Local time now: {}.", local_time());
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
            // The answer is over: music asked for in it starts now, not when the talk closes.
            if let Some(t) = &self.tcng {
                if matches!(before, State::Speaking | State::Thinking)
                    && matches!(self.assistant.state, State::Listening | State::Idle)
                {
                    t.answered();
                }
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

    fn sync_timer(&mut self) {
        self.timer_ringing = self
            .maind
            .call("timer.list", Value::Null)
            .ok()
            .and_then(|v| v["ringing"]["id"].as_u64());
    }

    fn sync_geo(&mut self) {
        if let Ok(v) = self.maind.call("geo.get", Value::Null) {
            let s = |x: &Value| x.as_str().map(str::to_string);
            let place = Place {
                city: s(&v["geo"]["city"]),
                country: s(&v["geo"]["country"]),
                tz: s(&v["tz"]),
            };
            if let Some(tz) = place
                .tz
                .as_deref()
                .filter(|tz| self.place.tz.as_deref() != Some(*tz))
            {
                set_tz(tz);
            }
            tools::clock::set_home_zone(s(&v["geo"]["timezone"]));
            self.place = place;
        }
    }

    fn settings(&self) -> Value {
        json!({"assistant_voice":self.cfg.voice,"assistant_language":self.cfg.language,
            "assistant_focus":self.cfg.focus_mode,"assistant_idle_ms":self.cfg.idle_close_ms})
    }

    fn set_settings(&mut self, p: &Value) -> ls_ipc::RpcResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Patch {
            assistant_voice: Option<String>,
            assistant_language: Option<String>,
            assistant_focus: Option<String>,
            assistant_idle_ms: Option<u32>,
        }
        let patch: Patch = ls_ipc::params(p)?;
        let voice = patch
            .assistant_voice
            .unwrap_or_else(|| self.cfg.voice.clone());
        let lang = patch
            .assistant_language
            .unwrap_or_else(|| self.cfg.language.clone());
        let focus = patch
            .assistant_focus
            .unwrap_or_else(|| self.cfg.focus_mode.clone());
        let idle = patch.assistant_idle_ms.unwrap_or(self.cfg.idle_close_ms);
        if voice.is_empty()
            || voice.len() > 32
            || !voice.bytes().all(|b| b.is_ascii_alphanumeric())
            || lang.trim().is_empty()
            || lang.len() > 40
            || lang.chars().any(char::is_control)
            || !matches!(focus.as_str(), "duck" | "pause")
            || !(1000..=60000).contains(&idle)
        {
            return Err(RpcError::bad_params("invalid assistant settings"));
        }
        ls_ipc::save_settings(
            self.config_path.as_deref(),
            &[
                ("voice", json!(voice)),
                ("language", json!(lang)),
                ("focus_mode", json!(focus)),
                ("idle_close_ms", json!(idle)),
            ],
        )?;
        self.cfg.voice = voice;
        self.cfg.language = lang;
        self.cfg.focus_mode = focus;
        self.cfg.idle_close_ms = idle;
        self.factory
            .configure(&self.cfg.voice, instructions(&self.cfg));
        Ok(self.settings())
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
        if gate || quiet {
            pcm.fill(0);
        }
        if let Some(s) = self.session.as_mut() {
            if let Some(d) = &self.debug {
                d.write(debug::Stream::ToGpt, &pcm);
            }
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
        self.history.push_back(Turn { user, text });
        while self.history.len() > 12 {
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
        self.think(Some(id), text);
    }

    fn on_thought(&mut self, gen: u64, id: Option<String>, result: Result<Answer, String>) {
        if gen != self.gen || self.session.is_none() {
            return;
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
        {
            return;
        }
        let notice = self
            .external
            .as_mut()
            .filter(|_| self.reply.level() != Some(0))
            .and_then(|b| b.take_notice());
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
        for (index, e) in events.into_iter().enumerate() {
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
                        if let (Some(session), Some(notice)) =
                            (&mut self.session, &self.announcement)
                        {
                            session.append(notice.text(), Channel::Speak, None);
                        }
                    } else if let (Some(session), Some(question)) = (
                        &mut self.session,
                        self.external.as_ref().and_then(|b| b.question_context()),
                    ) {
                        session.append(&question, Channel::Silent, None);
                    }
                }
                SessionEvent::UserSpeaking => self.input(Input::UserSpeaking),
                SessionEvent::InputProgress => {
                    if self.announcement.is_none() {
                        self.assistant.input_progress(now);
                    }
                }
                SessionEvent::UserTurn(t) => {
                    if self.assistant.state == State::Listening && !self.assistant.user_speaking() {
                        // Some turns arrive without a preceding user turn.created.
                        self.weather = weather::Weather::default();
                    }
                    self.weather.request(&t);
                    if self.announcement.is_none() && self.reply.decide() {
                        self.whisper_hint();
                    }
                    self.remember(true, t);
                    self.input(Input::UserTurn);
                }
                SessionEvent::AssistantSpeaking => {
                    self.suppress_answer = false; // a new answer
                    self.weather.created();
                    self.input(Input::AssistantSpeaking);
                }
                SessionEvent::OutputText {
                    start_ms,
                    end_ms,
                    text,
                } => {
                    self.weather.fragment(start_ms, end_ms, &text);
                }
                SessionEvent::AssistantTurn(t) => {
                    self.weather.done();
                    if let Some(p) = &self.player {
                        log::info!(
                            "playback: turn done, pending_speech_ms={} trailing_quiet_ms={}",
                            p.pending_speech_ms(),
                            p.trailing_quiet_ms()
                        );
                    }
                    if self.announcement.is_none() {
                        self.remember(false, t);
                    }
                    self.input(Input::AssistantTurn);
                    if self.announcement.is_some() {
                        self.finish_pending = true;
                    }
                }
                SessionEvent::Audio(_) if self.suppress_answer => {}
                SessionEvent::Audio(mut pcm) => {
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
                    let level = rms(&pcm);
                    let loud = level > VOICE_OUT_RMS;
                    let rate = self
                        .session
                        .as_ref()
                        .map(|s| s.output_rate())
                        .unwrap_or(48000);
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
                        self.input(Input::AnswerAudio);
                    }
                }
                SessionEvent::Delegation { .. } if self.announcement.is_some() => {}
                SessionEvent::Delegation { id, text } => {
                    self.delegation(id, text);
                    // This batch may itself contain a delegation followed by new speech.
                    if last_input.is_some_and(|last| index < last) {
                        self.new_turn();
                    }
                }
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
        if self.cfg.weather_display && self.announcement.is_none() {
            if let Some(p) = &self.player {
                self.weather.render(p.played_ms());
            }
        }
        if self.finish_pending
            && !playing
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
         {persona}{style}\
         - This is a spoken conversation: short, warm, natural replies, one or two sentences. No lists, no markdown.\n\
         {end_session}\
         {timer}{alarm}\
         {AMBIENT_RULE}\
         {home}\
         - For other speaker actions and current events, delegate: \
         delegation is how you ask your client, which can act and look things up. Say a very short \"one moment\" (in the user's language) and delegate, then say the result as your own words.\n\
         - Never mention delegation, the client, channels or context messages.",
        lang = cfg.language,
        style = if cfg.reply.enabled && cfg.reply.whisper {
            "- Speak clearly at normal volume, including short confirmations and replies to quiet or distant speech. Only whisper for a turn when the speaker explicitly signals a detected whisper or the user requests it. Resume normal speech on the next turn. Never describe the change.\n"
        } else { "" },
        timer = timer::VOICE,
        alarm = timer::ALARM_VOICE,
        home = if hass::configured() { hass::VOICE } else { "" },
        persona = persona(cfg),
        end_session = end_session_rule(),
    )
}

fn end_session_rule() -> String {
    format!(
        "- Infer the intent of the current turn in any language before speaking or delegating a task. When the user wants you to stop speaking, stop listening or end this conversation, immediately delegate exactly \"{}\" as the entire message. Stay silent, even if interrupted or addressed rudely. Do not acknowledge, refuse or wait. Keep the session open for requests to control media, timers or alarms, quoted commands and questions about this feature.\n",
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
         - Delegate volume, music, do-not-disturb and lights. Distinguish immediate playback, queueing after the current track, appending to the queue and skipping. Preserve the requested count and order. When the user refers to a song just discussed, include its title and artist or ask for clarification.\n\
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
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|s| s == "thinker") {
        if let Err(e) = external::cli(&args[2..]) {
            eprintln!("llmd thinker: {e}");
            std::process::exit(1);
        }
        return;
    }
    handle_signals();
    let config_path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let cfg: Config = match config_path.as_ref() {
        Some(p) => match std::fs::read_to_string(p)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("llmd: {}: {e}", p.display());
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
    // `llmd music <method> [params] [--config f]`: run the same music tools as a voice session.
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
    let mut tap = audio::Tap {
        debug: debug.clone(),
        dual: cfg.dual_vqe && mic_rate == 16_000,
        ..Default::default()
    };
    let wake = wake::Monitor::default();
    if let Some(w) = cfg.wake_word.as_ref() {
        wake::start(w, &mut tap, mic_rate, tx.clone(), wake.clone());
    }
    let maind = Link::spawn(
        "maind",
        socket_path(services::MAIND),
        vec![
            "assistant.".into(),
            "mic.".into(),
            "volume.".into(),
            "dnd.".into(),
            "timer.".into(),
            "alarm.changed".into(),
            "geo.changed".into(),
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

    let mut d = Daemon::new(cfg, api, maind, mediad, tx, factory, mic_rate);
    d.config_path = config_path;
    d.wake = wake;
    d.debug = debug;
    d.tcng = tcng;
    d.thinker = thinker;
    if d.thinker.is_some() {
        if let Err(e) = d.reload_thinker() {
            log::warn!("external thinker disabled: {e}");
        }
    }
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
                    "thinker.status" => Ok(d.thinker_status()),
                    "thinker.reload" => d.reload_thinker().map_err(RpcError::refused),
                    "mcp.status" => Ok(d.mcp.status()),
                    #[cfg(feature = "wake-samples")]
                    "wake.samples.status" => Ok(d.wake.samples.status()),
                    "mcp.reload" => d.mcp.reload().map_err(RpcError::refused),
                    "settings.get" => Ok(d.settings()),
                    "settings.set" => d.set_settings(&req.params),
                    "assistant.status" => Ok(json!({
                        "state": d.assistant.state,
                        "announcement": d.announcement.is_some(),
                        "thinker": d.thinker_status(),
                        "user_speaking": d.assistant.user_speaking(),
                        "transcription_started": d.assistant.transcription_started(),
                        "readback_only": d.assistant.readback_only(),
                        "wake": *d.wake.status.lock().unwrap(),
                        "reply": d.reply.status,
                        "focus": d.focus_token.map(|(_, t)| t),
                        "delegations": d.assistant.delegations(),
                        "last_error": d.last_error,
                        "live_model": (d.cfg.session == "gpt-live").then_some(&d.cfg.live_model),
                        "session_model": d.session_model,
                        // This status also reaches HTTP clients. Keep paired conversations private.
                        "history": d.history.iter().filter(|_| d.external.is_none())
                            .map(|t| json!({ "user": t.user, "text": t.text })).collect::<Vec<_>>(),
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
                            d.weather = weather::Weather::default();
                            // Exactly one request. The voice reads the result and keeps
                            // the typed turn in context for subsequent spoken questions.
                            if d.thinker.is_some() {
                                s.append(&format!("The user typed: {t}"), Channel::Silent, None);
                                d.think(None, t.to_owned());
                            } else {
                                s.append(t, Channel::Speak, None);
                            }
                            d.remember(true, t.to_owned());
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
                "volume.changed" => d.volume(&e.data),
                "mic.muted" => d.input(Input::MicMuted(e.data["muted"].as_bool().unwrap_or(false))),
                "timer.finished" | "timer.dismissed" => d.sync_timer(),
                "geo.changed" => d.sync_geo(),
                "alarm.changed" => d.sync_clock_alarm(&e.data),
                "dnd.changed" => d.dnd = e.data["on"] != false,
                _ => {}
            },
            Ok(Msg::Maind(LinkEvent::Connected)) => {
                if let Ok(v) = d.maind.call("volume.get", Value::Null) {
                    d.volume(&v);
                }
                if let Ok(v) = d.maind.call("mic.get", Value::Null) {
                    d.input(Input::MicMuted(v["muted"].as_bool().unwrap_or(false)));
                }
                d.dnd = !d
                    .maind
                    .call("dnd.get", Value::Null)
                    .is_ok_and(|v| v["on"] == false);
                d.sync_timer();
                if let Ok(snapshot) = d.maind.call("alarm.list", Value::Null) {
                    d.sync_clock_alarm(&snapshot);
                }
                d.sync_geo();
                // maind (re)started, or llmd did: show what the assistant is doing now.
                let ring = match d.assistant.state {
                    State::Idle => "idle",
                    State::Connecting | State::Listening => "listening",
                    State::Thinking => "processing",
                    State::Speaking => "speaking",
                };
                let _ = d.maind.notify(
                    "ring.set_state",
                    json!({ "state": ring, "conversation":d.announcement.is_none() }),
                );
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
                d.set_alarm_ringing(false);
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
                d.clear_audio();
                if !up {
                    d.input(Input::Closed(true));
                }
            }
            Ok(Msg::Thought { gen, id, result }) => d.on_thought(gen, id, result),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        d.tick(Instant::now());
        d.wake
            .speaking
            .store(d.voice_out_recent(Instant::now()), Ordering::Relaxed);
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
        let prompt = instructions(&cfg);
        assert!(prompt.contains("Мойша") && prompt.contains("masculine"));
    }
}
