//! Speech-only gain for Orion. Never write Master or change the media focus.
//! Decision once per request, smoothing per sample, statistics for active speech.
mod analysis;

use analysis::{Analysis, Estimate};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub whisper: bool,
    pub base_db: f32,
    pub max_db: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            whisper: false,
            base_db: 4.,
            max_db: 11.,
        }
    }
}

const SPL: [f32; 11] = [
    0., 30.4, 33.8, 38., 42.7, 47.6, 52.4, 57.4, 62.4, 67.4, 71.8,
];

/// The firmware's discrete options, retaining a hard zero for LibreStation.
fn candidate(level: u8, noise: Option<f32>) -> (usize, usize) {
    if level == 0 {
        return (0, 0);
    }
    let base = ((level.min(100) as usize + 5) / 10).max(1);
    let Some(n) = noise else {
        return (base, base);
    };
    let other = if base <= 6 { base + 2 } else { base - 2 };
    let cost = |step: usize| (n - 5. - SPL[step]).max(SPL[step] - n - 0.01).max(0.);
    (
        base,
        if cost(other) < cost(base) {
            other
        } else {
            base
        },
    )
}

#[derive(Default, Debug, Serialize)]
pub struct Status {
    #[serde(flatten)]
    request: Estimate,
    base_step: usize,
    reply_step: usize,
    gain_db: f32,
    input_db: Option<f32>,
    output_db: Option<f32>,
    input_peak_db: Option<f32>,
    peak_db: Option<f32>,
    limited_samples: u64,
    manual: bool,
}

#[derive(Default)]
pub struct Reply {
    pub status: Status,
    pub config: Config,
    analysis: Option<Analysis>,
    // WebRTC setup and turn detection can lag the local input. Retain the
    // last measured speech features briefly, never the corresponding PCM.
    last_speech: Option<Estimate>,
    since_check: usize,
    since_speech: usize,
    hinted: bool,
    level: Option<u8>,
    input_power: f64,
    output_power: f64,
    samples: u64,
    gain: f32,
    manual: bool,
}

impl Reply {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            gain: 1.,
            ..Self::default()
        }
    }

    pub fn volume(&mut self, level: Option<u8>) {
        if self.level != level && self.level.is_some() {
            self.manual = true;
        }
        self.level = level;
    }

    pub fn listen(&mut self) {
        self.analysis = self.config.enabled.then(Analysis::default);
        self.last_speech = None;
        self.since_check = 0;
        self.hinted = false;
        self.manual = false;
    }

    pub fn clear(&mut self) {
        self.status = Status::default();
        self.analysis = None;
        self.last_speech = None;
        self.hinted = false;
        self.gain = 1.;
        self.reset_meter();
    }

    fn reset_meter(&mut self) {
        self.input_power = 0.;
        self.output_power = 0.;
        self.samples = 0;
    }

    /// Signal a style hint while the server is still listening, before
    /// synthesis starts. Require two estimates and confirmed user speech.
    pub fn feed(&mut self, omni: &[i16], playback: bool, user_speaking: bool) -> bool {
        let Some(a) = &mut self.analysis else {
            return false;
        };
        a.feed(omni, playback);
        self.since_speech += omni.len();
        self.since_check += omni.len();
        if self.since_check < 160 * 16 {
            return false;
        }
        self.since_check = 0;
        let e = a.estimate();
        if e.speech_db.is_some() {
            let stable = self.last_speech.is_some_and(|last| last.whisper);
            self.last_speech = Some(e);
            self.since_speech = 0;
            if self.config.whisper
                && e.whisper
                && stable
                && !playback
                && user_speaking
                && !self.hinted
            {
                self.hinted = true;
                return true;
            }
        } else if self.since_speech > 3 * 16000 {
            self.last_speech = None;
        }
        false
    }

    /// Last opportunity to request whisper synthesis if no hint was sent.
    pub fn decide(&mut self) -> bool {
        let Some(a) = self.analysis.take() else {
            return false;
        };
        let mut request = a.estimate();
        if request.speech_db.is_none() {
            if let Some(last) = self.last_speech.take() {
                request = Estimate {
                    ambient: request.ambient,
                    ..last
                };
            }
        }
        request.whisper &= self.config.whisper;
        let (base_step, reply_step) = candidate(self.level.unwrap_or(0), request.ambient);
        self.status = Status {
            request,
            base_step,
            reply_step,
            manual: self.manual,
            ..Status::default()
        };
        self.reset_meter();
        self.gain = 1.;
        log::info!("reply: ambient={:?} speech_db={:?} weak={} whisper={} step={base_step}->{reply_step} manual={}",
            request.ambient,request.speech_db,request.weak_voiced,request.whisper,self.manual);
        request.whisper && !self.hinted
    }

    fn target(&self, rms_db: f32) -> f32 {
        let st = &self.status;
        if st.request.whisper {
            return -8.;
        }
        // A stock step is calibrated for Alice's TTS. Use half the measured
        // difference, and keep normal speech at least at its original level.
        let noise = (SPL[st.reply_step] - SPL[st.base_step]) * 0.5;
        let far = if st.request.weak_voiced { 3. } else { 0. };
        let boost = if self.manual {
            0.
        } else {
            (noise + far).max(-2.)
        };
        let normalize = (-18. - rms_db - self.config.base_db).clamp(-3., 2.);
        let max = self.config.max_db.clamp(0., 12.);
        let cap = match self.level {
            Some(1..=14) => max.min(3.),
            Some(85..=100) => max.min(5.),
            _ => max,
        };
        (self.config.base_db + normalize + boost).clamp(0., cap)
    }

    pub fn process(&mut self, pcm: &mut [i16], rate: u32, rms: f32) {
        if !self.config.enabled || pcm.is_empty() {
            return;
        }
        if self.level == Some(0) {
            pcm.fill(0);
            return;
        }
        let active = rms > crate::VOICE_OUT_RMS;
        // The WebRTC stream includes continuous comfort noise. Don't use it
        // for normalization, or count it as a new answer.
        if self.samples == 0 && !active {
            return;
        }
        if active {
            self.decide();
            self.input_power += (rms as f64 / 32768.).powi(2) * pcm.len() as f64;
            self.samples += pcm.len() as u64;
            self.status.input_db =
                Some((10. * (self.input_power / self.samples as f64).log10()) as f32);
        }
        self.status.manual = self.manual;
        let target = self.target(self.status.input_db.unwrap_or(-18.));
        let amplitude = 10f32.powf(target / 20.);
        let tau = if amplitude < self.gain { 0.008 } else { 0.060 };
        let smooth = 1. - (-1. / (rate.max(1) as f32 * tau)).exp();
        let mut input_peak = 0f32;
        let mut peak = 0f32;
        let mut energy = 0f64;
        for s in pcm.iter_mut() {
            self.gain += smooth * (amplitude - self.gain);
            let input = *s as f32 / 32768.;
            input_peak = input_peak.max(input.abs());
            let x = input * self.gain;
            let y = if x.abs() > 0.78 {
                self.status.limited_samples += 1;
                (0.78 + 0.20 * ((x.abs() - 0.78) / 0.20).tanh()).copysign(x)
            } else {
                x
            };
            peak = peak.max(y.abs());
            energy += (y as f64).powi(2);
            *s = (y * 32768.).round() as i16;
        }
        if active {
            self.output_power += energy;
            self.status.output_db =
                Some((10. * (self.output_power / self.samples as f64).max(1e-12).log10()) as f32);
            self.status.input_peak_db = Some(
                self.status
                    .input_peak_db
                    .unwrap_or(-120.)
                    .max(20. * input_peak.max(1e-6).log10()),
            );
            self.status.peak_db = Some(
                self.status
                    .peak_db
                    .unwrap_or(-120.)
                    .max(20. * peak.max(1e-6).log10()),
            );
            self.status.gain_db = 20. * self.gain.log10();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn enabled() -> Reply {
        let mut r = Reply::new(Config {
            enabled: true,
            whisper: true,
            ..Default::default()
        });
        r.volume(Some(50));
        r.listen();
        r
    }
    #[test]
    fn stock_steps_and_hard_zero() {
        assert_eq!(candidate(50, Some(54.9)), (5, 5));
        assert_eq!(candidate(50, Some(55.1)), (5, 7));
        assert_eq!(candidate(70, Some(38.)), (7, 5));
        assert_eq!(candidate(45, None), (5, 5));
        assert_eq!(candidate(0, Some(60.)), (0, 0));
    }
    #[test]
    fn speech_ramps_and_limits_without_touching_silence_or_mute() {
        let mut r = enabled();
        let mut silence = [0; 960];
        r.process(&mut silence, 48000, 0.);
        assert!(r.status.input_db.is_none());
        let mut x = [1000; 9600];
        r.process(&mut x, 48000, 1000.);
        assert!(x[0] < 1010 && x[9599] > 1800);
        let mut y = [i16::MIN, i16::MAX];
        r.process(&mut y, 48000, 32767.);
        assert!(y[0] > -32200 && y[1] < 32200 && r.status.limited_samples == 2);
        r.volume(Some(0));
        r.process(&mut x, 48000, 1000.);
        assert!(x.iter().all(|&s| s == 0));
    }
    #[test]
    fn delayed_turn_keeps_speech_features_only_for_this_request() {
        let mut r = enabled();
        let tone: Vec<_> = (0..16000)
            .map(|i| (74. * (std::f32::consts::TAU * i as f32 / 80.).sin()) as i16)
            .collect();
        for b in tone.chunks(320) {
            assert!(!r.feed(b, false, true));
        }
        for _ in 0..110 {
            r.feed(&[0; 320], false, false);
        }
        r.decide();
        assert!(r.status.request.weak_voiced);
        r.listen();
        r.decide();
        assert!(!r.status.request.weak_voiced);
    }

    #[test]
    fn per_request_style_manual_override_and_reset() {
        let mut r = enabled();
        r.decide();
        r.status.reply_step = 7;
        r.status.request.weak_voiced = true;
        assert_eq!(r.target(-25.), 11.);
        r.volume(Some(48));
        assert_eq!(r.target(-25.), 6.);
        r.status.request.whisper = true;
        assert_eq!(r.target(-25.), -8.);
        r.listen();
        r.decide();
        assert_eq!(r.target(-25.), 6.);
        assert!(!r.status.manual && !r.status.request.whisper);
    }
}
