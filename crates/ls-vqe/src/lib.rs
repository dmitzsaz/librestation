//! Voice front-end for Orion.
//!
//! * [`yandex`] — the firmware's VQE (`libyandex_evil.so`, C API `YandexVqeC_*`), loaded with
//!   `dlopen` at run time; nothing proprietary is linked or shipped.
//! * [`sim`] — a dependency-free stand-in (one microphone, low-pass, decimation) so the whole
//!   pipeline runs on a development machine and in CI.
//! * [`framer`] — turns arbitrary capture reads into VQE chunks with a configurable channel map.
//!
//! The stock call sequence and buffer layout are documented in docs/research/orion-vqe.md;
//! still to verify live: physical channel meaning, reference/mic synchronisation, and the
//! speaker-volume scale.

pub mod framer;
pub mod resample;
pub mod sim;
pub mod yandex;

use serde::{Deserialize, Serialize};

/// VQE output channel types (`voicetech.AudioInputChannelType`), as far as known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    RawMainMic,
    RawAuxMic,
    RawFeedback,
    /// After echo cancellation, without gain — stock `vqe_0`.
    Omni,
    Beamforming,
    NoiseReduced,
    /// Omni × preset gain — stock `vqe_gain`, used for calls.
    OmniGain,
}

impl OutputKind {
    pub fn type_id(self) -> i32 {
        match self {
            OutputKind::RawMainMic => 2,
            OutputKind::RawAuxMic => 3,
            OutputKind::RawFeedback => 5,
            OutputKind::Omni => 6,
            OutputKind::Beamforming => 7,
            OutputKind::NoiseReduced => 8,
            OutputKind::OmniGain => 9,
        }
    }
    pub fn from_type_id(t: i32) -> Option<Self> {
        Some(match t {
            2 => OutputKind::RawMainMic,
            3 => OutputKind::RawAuxMic,
            5 => OutputKind::RawFeedback,
            6 => OutputKind::Omni,
            7 => OutputKind::Beamforming,
            8 => OutputKind::NoiseReduced,
            9 => OutputKind::OmniGain,
            _ => return None,
        })
    }
}

/// Static parameters of an engine instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EngineInfo {
    pub input_rate: u32,
    pub output_rate: u32,
    /// Input frames consumed per [`VoiceEngine::process`].
    pub chunk: usize,
    /// Output samples per channel produced per call.
    pub frame: usize,
    pub mics: usize,
    pub speakers: usize,
}

/// A voice front-end: consumes microphone + loudspeaker reference chunks, produces mono
/// streams at `output_rate`.
pub trait VoiceEngine: Send {
    fn info(&self) -> EngineInfo;
    /// `mics` / `spk`: frame-interleaved, exactly `chunk` frames of `mics` / `speakers` channels,
    /// float in [-1, 1].
    fn process(&mut self, mics: &[f32], spk: &[f32]) -> Result<(), String>;
    /// Output of the last `process`; empty if the engine has no such output.
    fn output(&self, kind: OutputKind) -> &[f32];
    /// Current loudspeaker volume as the stock "capability Level" (stock passes the integer
    /// platform level, default 5; its maximum is unverified, see docs/research/orion-vqe.md).
    fn set_speaker_volume(&mut self, _level: i32) {}
    fn name(&self) -> &str;
}

/// Engine selection in configs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum EngineConfig {
    /// Firmware VQE.
    Yandex {
        #[serde(default = "default_preset")]
        preset: String,
        #[serde(default = "default_models")]
        models: String,
        /// Overrides the preset's counts when the library cannot report them.
        #[serde(default)]
        mics: Option<usize>,
        #[serde(default)]
        speakers: Option<usize>,
    },
    /// Built-in stand-in.
    Sim {
        #[serde(default = "default_sim_mics")]
        mics: usize,
        #[serde(default = "default_sim_spk")]
        speakers: usize,
        #[serde(default = "default_in_rate")]
        input_rate: u32,
        #[serde(default = "default_out_rate")]
        output_rate: u32,
        #[serde(default = "default_sim_chunk")]
        chunk: usize,
    },
}

fn default_preset() -> String {
    "orion".into()
}
fn default_models() -> String {
    "/system/vendor/quasar/vqe_models".into()
}
fn default_sim_mics() -> usize {
    6
}
fn default_sim_spk() -> usize {
    7
}
fn default_in_rate() -> u32 {
    96000
}
fn default_out_rate() -> u32 {
    16000
}
fn default_sim_chunk() -> usize {
    3072
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig::Sim {
            mics: 6,
            speakers: 7,
            input_rate: 96000,
            output_rate: 16000,
            chunk: 3072,
        }
    }
}

pub fn build_engine(cfg: &EngineConfig) -> Result<Box<dyn VoiceEngine>, String> {
    match cfg {
        EngineConfig::Yandex {
            preset,
            models,
            mics,
            speakers,
        } => {
            let e = yandex::YandexVqe::new(preset, std::path::Path::new(models), *mics, *speakers)?;
            Ok(Box::new(e))
        }
        EngineConfig::Sim {
            mics,
            speakers,
            input_rate,
            output_rate,
            chunk,
        } => Ok(Box::new(sim::SimVqe::new(
            *mics,
            *speakers,
            *input_rate,
            *output_rate,
            *chunk,
        )?)),
    }
}
