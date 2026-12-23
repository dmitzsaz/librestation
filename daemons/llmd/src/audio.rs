//! Voice input from maind and answer playback.

use crate::Msg;
use ls_hal::alsa::{Direction, Pcm};

use ls_ipc::voice::Block;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
#[cfg(feature = "wake-samples")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct WakeInput {
    pub dropped: u64,
    pub block: Block,
    // Audio queued during a conversation stays excluded even if the
    // conversation has ended by the time the detector catches up.
    #[cfg(feature = "wake-samples")]
    pub in_conversation: bool,
}

/// The detector reads from the capture thread even if the voice loop falls behind.
#[derive(Clone, Default)]
pub struct Tap {
    pub wake: Option<SyncSender<WakeInput>>,
    #[cfg(feature = "wake-samples")]
    pub in_conversation: Arc<AtomicBool>,
    pub dual: bool,
    /// Blocks the wake-word thread could not take (it fell behind).
    pub wake_dropped: Arc<AtomicU64>,
}

impl Tap {
    /// The stream has a hole (overrun, reconnect): the detector must not join the two sides.
    fn gap(&self) {
        self.send_to_wake(&Block::default());
    }

    fn send_to_wake(&self, block: &Block) {
        if let Some(w) = &self.wake {
            let input = WakeInput {
                dropped: self.wake_dropped.load(Ordering::Relaxed),
                block: block.clone(),
                #[cfg(feature = "wake-samples")]
                in_conversation: self.in_conversation.load(Ordering::Acquire),
            };
            if w.try_send(input).is_err() {
                self.wake_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

pub struct Capture {
    pub block: Block,
    pub gap: bool,
    at: Instant,
}

impl Capture {
    pub fn stale(&self) -> bool {
        self.at.elapsed() > Duration::from_millis(300)
    }
}

/// Keep PCM out of the unbounded control queue. Every accepted block posts
/// one notification in order with reconnects, wake hits and control events.
pub struct Input {
    tap: Tap,
    tx: Sender<Msg>,
    blocks: SyncSender<Capture>,
    gap: bool,
}

impl Input {
    pub fn new(tx: Sender<Msg>, tap: Tap) -> (Self, mpsc::Receiver<Capture>) {
        let (blocks, rx) = mpsc::sync_channel(10);
        (
            Self {
                tap,
                tx,
                blocks,
                gap: false,
            },
            rx,
        )
    }

    fn feed(&mut self, block: Block) -> bool {
        self.tap.send_to_wake(&block);
        let frame = Capture {
            block,
            gap: self.gap,
            at: Instant::now(),
        };
        match self.blocks.try_send(frame) {
            Ok(()) => {
                self.gap = false;
                self.tx.send(Msg::Voice).is_ok()
            }
            Err(TrySendError::Full(_)) => {
                self.gap = true;
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    fn connected(&mut self, up: bool) {
        self.tap.gap();
        let _ = self.tx.send(Msg::VoiceUp(up));
    }
}

/// Connects to maind's voice socket and forwards 16 kHz blocks; reconnects forever.
pub fn spawn_voice_reader(path: PathBuf, mut input: Input) {
    std::thread::Builder::new()
        .name("voice-in".into())
        .spawn(move || loop {
            match UnixStream::connect(&path) {
                Ok(mut s) => {
                    let request = match (input.tap.dual, input.tap.wake.is_some()) {
                        (true, true) => "{\"history_ms\":0,\"vqe\":1,\"wake\":true}\n",
                        (true, false) => "{\"history_ms\":0,\"vqe\":1}\n",
                        _ => "{\"history_ms\":0}\n",
                    };
                    let sent = s.write_all(request.as_bytes());
                    let mut r = BufReader::new(s);
                    let mut hdr = String::new();
                    let header = sent
                        .and_then(|_| r.read_line(&mut hdr))
                        .ok()
                        .and_then(|_| serde_json::from_str::<serde_json::Value>(&hdr).ok())
                        .unwrap_or_default();
                    let framed = header["format"] == "vqe1" && input.tap.dual;
                    if header["rate"] != 16000
                        || (!framed && (header["format"] != "s16le" || header["channels"] != 1))
                    {
                        log::warn!("invalid voice stream header");
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    log::info!("voice stream: {}", hdr.trim());
                    input.connected(true);
                    while let Ok(block) = Block::read(&mut r, framed) {
                        if !input.feed(block) {
                            return;
                        }
                    }
                    input.connected(false);
                    log::warn!("voice stream closed");
                }
                Err(e) => log::debug!("voice: {}: {e}", path.display()),
            }
            std::thread::sleep(Duration::from_secs(1));
        })
        .expect("spawn voice reader");
}

/// Development without maind (a laptop): captures from an ALSA device at `rate` and forwards
/// 20 ms mono blocks. `channel`: take that channel of a stereo capture instead of the stack's
/// average of both. No echo cancellation: use headphones or `half_duplex`.
pub fn spawn_alsa_reader(device: String, rate: u32, channel: Option<usize>, mut input: Input) {
    std::thread::Builder::new()
        .name("mic-in".into())
        .spawn(move || loop {
            let channels = if channel.is_some() { 2 } else { 1 };
            match Pcm::open(&device, Direction::Capture, channels, rate, 60_000) {
                Ok(mut pcm) => {
                    log::info!(
                        "microphone: ALSA {device}, {rate} Hz, {}",
                        channel
                            .map_or("mono mix".to_string(), |c| format!("channel {c} of stereo"))
                    );
                    input.connected(true);
                    let frame = rate as usize / 50;
                    let mut buf = vec![0i16; frame * channels as usize];
                    loop {
                        match pcm.read(&mut buf) {
                            Ok(0) => {
                                input.tap.gap();
                                input.gap = true;
                            } // overrun recovered: samples are missing
                            Ok(n) => {
                                let mono: Vec<i16> = match channel {
                                    Some(c) => buf[..n * 2]
                                        .as_chunks::<2>()
                                        .0
                                        .iter()
                                        .map(|f| f[c.min(1)])
                                        .collect(),
                                    None => buf[..n].to_vec(),
                                };
                                if !input.feed(Block::mono(mono)) {
                                    return;
                                }
                            }
                            Err(e) => {
                                log::warn!("microphone: {e}");
                                break;
                            }
                        }
                    }
                    input.connected(false);
                }
                Err(e) => log::warn!("microphone {device}: {e}"),
            }
            std::thread::sleep(Duration::from_secs(2));
        })
        .expect("spawn mic reader");
}

/// The network gets one mono signal. Use the extra cancellation while
/// the speaker references are live, with a 10 ms transition. Keep the
/// original unamplified planes for the two wake detectors.
#[derive(Default)]
pub struct SpeechInput {
    mix: f32,
}

impl SpeechInput {
    pub fn select(&mut self, mut block: Block) -> Vec<i16> {
        if block.bnr.len() != block.omni.len() {
            self.mix = 0.;
            return block.omni;
        }
        let step = if block.playback {
            1. / 160.
        } else {
            -1. / 160.
        };
        for (x, y) in block.omni.iter_mut().zip(block.bnr) {
            self.mix = (self.mix + step).clamp(0., 1.);
            *x = (*x as f32 + (y as f32 - *x as f32) * self.mix).round() as i16;
        }
        block.omni
    }
}

/// 48 kHz → 16 kHz for the wake word: windowed-sinc low-pass (cut-off 7 kHz), every third
/// sample; keeps its history across calls.
pub struct Down3 {
    taps: Vec<f32>,
    hist: VecDeque<f32>,
    phase: usize,
}

impl Default for Down3 {
    fn default() -> Self {
        const N: usize = 63;
        let fc = 7000.0 / 48000.0;
        let mut taps: Vec<f32> = (0..N)
            .map(|i| {
                let x = i as f32 - (N - 1) as f32 / 2.0;
                let sinc = if x == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * std::f32::consts::PI * fc * x).sin() / (std::f32::consts::PI * x)
                };
                let w = 0.42 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (N - 1) as f32).cos()
                    + 0.08 * (4.0 * std::f32::consts::PI * i as f32 / (N - 1) as f32).cos();
                sinc * w
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Down3 {
            hist: std::iter::repeat_n(0.0, N).collect(),
            taps,
            phase: 0,
        }
    }
}

impl Down3 {
    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for &x in input {
            self.hist.pop_front();
            self.hist.push_back(x as f32);
            self.phase += 1;
            if self.phase == 3 {
                self.phase = 0;
                let y: f32 = self.hist.iter().zip(&self.taps).map(|(h, t)| h * t).sum();
                out.push(y.round().clamp(-32768.0, 32767.0) as i16);
            }
        }
    }
}

/// Energy VAD with an adaptive noise floor.
pub struct Vad {
    floor_db: f32,
    pub speaking: bool,
    silence_ms: u32,
    speech_ms: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum VadEvent {
    Start,
    EndAfter(u32),
}

impl Default for Vad {
    fn default() -> Self {
        Vad {
            floor_db: -60.0,
            speaking: false,
            silence_ms: 0,
            speech_ms: 0,
        }
    }
}

impl Vad {
    /// One 20 ms block.
    pub fn feed(&mut self, pcm: &[i16]) -> Option<VadEvent> {
        let e = pcm
            .iter()
            .map(|&s| (s as f32 / 32768.0).powi(2))
            .sum::<f32>()
            / pcm.len().max(1) as f32;
        let db = if e > 0.0 { 10.0 * e.log10() } else { -120.0 };
        let loud = db > self.floor_db + 12.0 && db > -55.0;
        if !loud {
            // Track the floor slowly upwards, quickly downwards.
            let k = if db < self.floor_db { 0.2 } else { 0.01 };
            self.floor_db += k * (db - self.floor_db);
        }
        let ms = (pcm.len() as u32 * 1000) / 16000;
        if loud {
            self.speech_ms += ms;
            self.silence_ms = 0;
            if !self.speaking && self.speech_ms >= 100 {
                self.speaking = true;
                return Some(VadEvent::Start);
            }
        } else {
            self.speech_ms = 0;
            if self.speaking {
                self.silence_ms += ms;
                return Some(VadEvent::EndAfter(self.silence_ms));
            }
        }
        None
    }
}

/// `gain_db` on 16-bit audio. Above half scale a tanh knee bends the peaks under full scale
/// instead of clipping them.
pub fn apply_gain(pcm: &mut [i16], gain_db: f32) {
    if gain_db == 0.0 {
        return;
    }
    const KNEE: f32 = 0.5;
    let g = 10f32.powf(gain_db / 20.0);
    for s in pcm.iter_mut() {
        let x = *s as f32 / 32768.0 * g;
        let a = x.abs();
        let y = if a <= KNEE {
            a
        } else {
            KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()
        };
        *s = (y.copysign(x) * 32767.0).round() as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_conversation_does_not_block_wake_or_queue_stale_audio() {
        let (tx, events) = mpsc::channel();
        let (wake, detector) = mpsc::sync_channel(32);
        let (mut input, frames) = Input::new(
            tx,
            Tap {
                wake: Some(wake),
                ..Tap::default()
            },
        );
        for n in 0..32 {
            assert!(input.feed(Block::mono(vec![n])));
        }
        assert_eq!(detector.try_iter().count(), 32);
        let queued = frames.try_iter().count();
        assert!(queued > 0 && queued < 32);
        assert_eq!(events.try_iter().count(), queued);
        assert!(input.feed(Block::mono(vec![32])));
        assert!(frames.try_recv().unwrap().gap);
    }

    #[test]
    fn speech_uses_bnr_only_during_playback_and_falls_back_to_mono() {
        let mut input = SpeechInput::default();
        let mut b = Block {
            playback: true,
            bnr: vec![100; 512],
            ..Block::mono(vec![900; 512])
        };
        let switched = input.select(b.clone());
        assert!(switched[0] > 890 && switched[511] == 100);
        b.playback = false;
        assert_eq!(input.select(b)[511], 900);
        assert_eq!(input.select(Block::mono(vec![450; 320])), vec![450; 320]);
    }

    #[test]
    fn gain_boosts_quiet_and_never_clips() {
        let mut v = vec![33i16, -33, 32767, -32768, 0];
        apply_gain(&mut v, 30.0);
        assert!((1040..=1046).contains(&v[0]), "{}", v[0]); // 33 * 31.6
        assert_eq!(v[1], -v[0]);
        assert!(v[2] > 32000); // bent under full scale, no wrap-around
        assert!(v[3] < -32000 && v[3] >= -32767);
        assert_eq!(v[4], 0);
    }

    #[test]
    fn decimation_by_three_keeps_speech_band_and_removes_aliases() {
        let tone = |f: f32| -> Vec<i16> {
            (0..4800)
                .map(|i| {
                    (10000.0 * (2.0 * std::f32::consts::PI * f * i as f32 / 48000.0).sin()) as i16
                })
                .collect()
        };
        let peak = |f: f32| {
            let mut d = Down3::default();
            let mut out = Vec::new();
            d.push(&tone(f), &mut out);
            assert_eq!(out.len(), 1600);
            out[200..].iter().map(|v| v.abs()).max().unwrap()
        };
        assert!(peak(1000.0) > 9500, "{}", peak(1000.0)); // passband
        assert!(peak(12000.0) < 300, "{}", peak(12000.0)); // would alias to 4 kHz
    }

    #[test]
    fn vad_start_and_end() {
        let mut v = Vad::default();
        let quiet = vec![10i16; 320];
        let loud: Vec<i16> = (0..320)
            .map(|i| if i % 2 == 0 { 8000 } else { -8000 })
            .collect();
        for _ in 0..20 {
            assert_eq!(v.feed(&quiet), None);
        }
        let mut started = false;
        for _ in 0..10 {
            if v.feed(&loud) == Some(VadEvent::Start) {
                started = true;
            }
        }
        assert!(started);
        let mut last = None;
        for _ in 0..40 {
            last = v.feed(&quiet);
        }
        assert_eq!(last, Some(VadEvent::EndAfter(800)));
    }
}
