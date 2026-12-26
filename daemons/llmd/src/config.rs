use crate::{auth, decisions, gptlive, reply};
use ls_hal::{HwMode, OutputPolicy};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct Config {
    pub(super) mode: HwMode,
    pub(super) outputs: OutputPolicy,
    /// `alsa:<pcm>` for real playback (needs `outputs.audio`), `files:<dir>` or `null`.
    pub(super) playback: String,
    /// `maind` (VQE-cleaned voice socket) or `alsa:<pcm>` (a plain microphone, development).
    pub(super) voice_source: String,
    /// `gpt-live` or `loopback` (offline stand-in).
    pub(super) session: String,
    /// GPT-Live voice model on the ChatGPT/Codex endpoint.
    pub(super) live_model: String,
    pub(super) focus_mode: String,
    /// Microphone audio sent before the activation. After the wake word only what follows it.
    pub(super) preroll_ms: u32,
    /// Gain (dB) on what goes to the session, with a soft limiter. The station's far-field VQE
    /// output is quiet (speech around -60 dBFS), too quiet for GPT-Live to hear reliably.
    /// The wake word is not affected (it reads the microphone before this).
    pub(super) mic_gain_db: f32,
    /// Opt in to maind's two synchronized VQE outputs on Orion.
    pub(super) dual_vqe: bool,
    pub(super) reply: reply::Config,
    /// Show forecast pictures in sync with GPT-Live playback on the built-in display.
    pub(super) weather_display: bool,
    /// Quiet this long after the last answer ends the conversation.
    pub(super) idle_close_ms: u32,
    /// Hard limit per conversation (voice minutes are metered).
    pub(super) max_call_s: u32,
    /// Waiting for an answer longer than this (no delegation running) goes back to listening.
    pub(super) answer_timeout_ms: u32,
    /// Send silence while the assistant speaks: for speakers without echo cancellation.
    pub(super) half_duplex: bool,
    /// With `half_duplex`: keep the microphone closed this long after the answer was heard
    /// (room echo tail).
    pub(super) echo_tail_ms: u32,
    /// ALSA microphone: take this channel of a stereo capture (0 = left, 1 = right) instead of
    /// letting the stack average both (a one-sided wireless mic then loses 6 dB).
    pub(super) mic_channel: Option<usize>,
    /// GPT-Live voice: viola, cove, juniper, maple, spruce, ember, vale, breeze, arbor, sol.
    pub(super) voice: String,
    /// The assistant's name (what its wake word calls it), told to both models.
    pub(super) assistant_name: Option<String>,
    /// `male` | `female`: the grammatical gender it uses for itself (Russian past tense:
    /// «включил» / «включила»), whatever the voice sounds like. Unset: the models choose.
    pub(super) assistant_gender: Option<String>,
    /// The language to speak by default.
    pub(super) language: String,
    /// Proxy for OpenAI (HTTPS and the control channel): `socks5://…`, `http://…`.
    pub(super) proxy: Option<String>,
    /// Sign-in file (`llmd login`); default `/data/librestation/var/codex-auth.json` on the
    /// station, `~/.config/librestation/codex-auth.json` elsewhere.
    pub(super) auth_file: Option<String>,
    /// Refresh the sign-in when it nears expiry. Turn off only when `auth_file` is shared with
    /// the Codex CLI (`~/.codex/auth.json`): refresh tokens rotate, one holder signs the other out.
    pub(super) auth_refresh: bool,
    /// Opt in to Decisions with a separate, private file for the API key of the service.
    pub(super) decisions: decisions::Config,
    /// Append the dialogue (transcripts, delegations, routes, results) to this private file.
    /// Unset: nothing is stored.
    pub(super) dialogue_log: Option<String>,
    /// Codex model answering delegations.
    pub(super) think_model: String,
    pub(super) think_effort: String,
    /// X search keys (else `TWITTERAPI_IO_API_KEY` / `GETXAPI_API_KEY` from the environment).
    pub(super) twitterapi_key: Option<String>,
    pub(super) getxapi_key: Option<String>,
    /// Research endpoints and Go-style durations; absent values use defaults/environment.
    pub(super) twitterapi_base_url: Option<String>,
    pub(super) getxapi_base_url: Option<String>,
    pub(super) genius_base_url: Option<String>,
    pub(super) sefaria_base_url: Option<String>,
    pub(super) http_timeout: Option<String>,
    pub(super) search_timeout: Option<String>,
    pub(super) scrape_timeout: Option<String>,

    /// Sound played when a conversation starts (wake word or button), like the stock
    /// "I'm listening" earcon: `builtin` (a short soft chime), a WAV file path, or "" for none.
    pub(super) earcon: String,
    /// Wake word (microWakeWord models); off when absent.
    pub(super) wake_word: Option<WakeCfg>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct WakeCfg {
    /// Model manifests (`<name>.json` next to `<name>.tflite`), e.g. `wakeword/irina.json`.
    pub(super) models: Vec<String>,
    /// Overrides the manifests' `probability_cutoff` (higher = fewer false wakes).
    pub(super) cutoff: Option<f32>,
    /// Optional BNR threshold for a corroborated two-channel hit during music.
    pub(super) playback_cutoff: Option<f32>,
    /// Optional threshold for closely matching peaks in both VQE outputs.
    pub(super) paired_cutoff: Option<f32>,
    /// Optional paired threshold for an isolated word after a quiet baseline.
    pub(super) quiet_paired_cutoff: Option<f32>,
    /// Minimum rise over sustained external sound on Orion. Zero disables it.
    pub(super) background_margin_db: f32,
    /// Ignore further detections for this long.
    pub(super) refractory_ms: u64,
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
            voice: "viola".into(),
            assistant_name: None,
            assistant_gender: None,
            language: "Russian".into(),
            proxy: None,
            auth_file: None,
            auth_refresh: true,
            decisions: decisions::Config::default(),
            dialogue_log: None,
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
    pub(super) fn auth_path(&self) -> PathBuf {
        self.auth_file
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(auth::default_path)
    }
}
