//! Voice input from maind and answer playback.

use crate::Msg;
use ls_hal::alsa::{Direction, Pcm};

use ls_ipc::voice::Block;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
#[cfg(feature = "wake-samples")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::time::{Duration, Instant};

pub struct WakeInput {
    pub dropped: u64,
    pub block: Block,
    /// When the block was captured, the same as in [`Capture`].
    pub at: Instant,
    // Audio queued during a conversation stays excluded even if the
    // conversation has ended by the time the detector catches up.
    #[cfg(feature = "wake-samples")]
    pub in_conversation: bool,
}

/// The detector reads from the capture thread even if the voice loop falls behind.
#[derive(Default)]
pub struct Tap {
    pub wake: Option<SyncSender<WakeInput>>,
    #[cfg(feature = "wake-samples")]
    pub in_conversation: std::sync::Arc<AtomicBool>,
    pub dual: bool,
    /// Blocks the wake-word thread could not take (it fell behind).
    pub wake_dropped: u64,
}

impl Tap {
    /// The stream has a hole (overrun, reconnect): the detector must not join the two sides.
    fn gap(&mut self) {
        self.send_to_wake(&Block::default(), Instant::now());
    }

    fn send_to_wake(&mut self, block: &Block, at: Instant) {
        if let Some(w) = &self.wake {
            let input = WakeInput {
                dropped: self.wake_dropped,
                block: block.clone(),
                at,
                #[cfg(feature = "wake-samples")]
                in_conversation: self.in_conversation.load(Ordering::Acquire),
            };
            if w.try_send(input).is_err() {
                self.wake_dropped += 1;
            }
        }
    }
}

pub struct Capture {
    pub block: Block,
    pub gap: bool,
    pub at: Instant,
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
        let at = Instant::now();
        self.tap.send_to_wake(&block, at);
        let frame = Capture {
            block,
            gap: self.gap,
            at,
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

/// The detector fires 50 to 300 ms after the end of the wake word, sometimes
/// when the request has already begun. The quietest moment before that separates
/// the two. Returns where the request starts in `pcm`, given the samples that
/// arrived since the detection.
pub fn after_wake_word(pcm: &[i16], rate: u32, since: usize) -> usize {
    const SEARCH_MS: usize = 240;
    let step = rate as usize / 100;
    let hit = pcm.len().saturating_sub(since);
    let start = hit.saturating_sub(rate as usize * SEARCH_MS / 1000);
    let power = |i: usize| -> f64 {
        // 30 ms around the step. A single pitch period can look quiet.
        let frame = &pcm[i.saturating_sub(step)..(i + 2 * step).min(hit)];
        let mean = frame.iter().map(|&x| x as f64).sum::<f64>() / frame.len() as f64;
        let sum: f64 = frame.iter().map(|&x| (x as f64 - mean).powi(2)).sum();
        sum / frame.len() as f64
    };
    (start..(hit + 1).saturating_sub(step))
        .step_by(step)
        .map(|i| (i, power(i)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(hit, |(i, _)| i)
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

/// Integer-factor decimation: windowed-sinc low-pass cut off at 7/16 of the output rate.
/// Keeps its history across calls.
pub struct Decimate {
    taps: Vec<f32>,
    hist: VecDeque<f32>,
    phase: usize,
    by: usize,
}

impl Decimate {
    pub fn new(from: u32, to: u32) -> Self {
        const N: usize = 63;
        let fc = 7.0 * to as f32 / (16.0 * from as f32);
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
        Decimate {
            hist: std::iter::repeat_n(0.0, N).collect(),
            taps,
            phase: 0,
            by: (from / to) as usize,
        }
    }

    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for &x in input {
            self.hist.pop_front();
            self.hist.push_back(x as f32);
            self.phase += 1;
            if self.phase == self.by {
                self.phase = 0;
                let y: f32 = self.hist.iter().zip(&self.taps).map(|(h, t)| h * t).sum();
                out.push(y.round().clamp(-32768.0, 32767.0) as i16);
            }
        }
    }
}

/// Energy VAD with an adaptive noise floor.
pub struct Vad {
    rate: u32,
    floor_db: f32,
    speaking: bool,
    silence_ms: u32,
    speech_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadEvent {
    Start,
    End,
}

impl Vad {
    pub fn new(rate: u32) -> Self {
        Vad {
            rate,
            floor_db: -60.0,
            speaking: false,
            silence_ms: 0,
            speech_ms: 0,
        }
    }

    /// One block of any length at the configured rate.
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
        let ms = pcm.len() as u32 * 1000 / self.rate;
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
                if self.silence_ms >= 800 {
                    self.speaking = false;
                    return Some(VadEvent::End);
                }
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
    fn the_request_is_kept_and_the_wake_word_is_not() {
        const RATE: usize = 16_000;
        let ms = |n: usize| n * RATE / 1000;
        let part = |level: f64, n: usize| {
            (0..ms(n)).map(move |i| ((i as f64 * 0.35).sin() * level) as i16)
        };
        // Name, pause, start of the request, audio after the detection.
        for (pause, request, since) in [
            (150, 0, 0),
            (60, 90, 0),
            (60, 90, 64),
            (230, 0, 96),
            (300, 200, 32),
        ] {
            let mut pcm: Vec<i16> = part(9000., 500).collect();
            pcm.extend(part(20., pause));
            pcm.extend(part(7000., request + since));
            let start = after_wake_word(&pcm, RATE as u32, ms(since));
            // Nothing of the name, everything of the request.
            assert!(start >= ms(490), "{pause} {request} {since}: {start}");
            assert!(
                start <= ms(500 + pause),
                "{pause} {request} {since}: {start}"
            );
        }
        assert_eq!(after_wake_word(&[], 16_000, 0), 0);
        assert_eq!(after_wake_word(&[1; 100], 16_000, 500), 0);
    }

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
    fn decimation_keeps_speech_band_and_removes_aliases() {
        for (from, to, alias) in [
            (48_000, 16_000, 12_000.0),
            (16_000, 8_000, 6_000.0),
            (48_000, 8_000, 5_000.0),
        ] {
            let peak = |f: f32| {
                let tone: Vec<i16> = (0..4800)
                    .map(|i| {
                        let t = i as f32 / from as f32;
                        (10000.0 * (2.0 * std::f32::consts::PI * f * t).sin()) as i16
                    })
                    .collect();
                let mut out = Vec::new();
                Decimate::new(from, to).push(&tone, &mut out);
                assert_eq!(out.len(), 4800 * to as usize / from as usize);
                out[200..].iter().map(|v| v.abs()).max().unwrap()
            };
            assert!(peak(1000.0) > 9500, "{from} {to}: {}", peak(1000.0));
            assert!(peak(alias) < 300, "{from} {to}: {}", peak(alias));
        }
    }

    #[test]
    fn vad_reports_every_utterance_at_any_rate() {
        for rate in [16_000, 48_000] {
            let mut v = Vad::new(rate);
            let block = rate as usize / 50;
            let quiet = vec![10i16; block];
            let loud = [8000, -8000].repeat(block / 2);
            let mut events = Vec::new();
            for _ in 0..2 {
                for (pcm, blocks) in [(&quiet, 20), (&loud, 10), (&quiet, 60)] {
                    events.extend((1..=blocks).filter_map(|n| Some((v.feed(pcm)?, n * 20))));
                }
            }
            use VadEvent::{End, Start};
            let turn = [(Start, 100), (End, 800)];
            assert_eq!(events, [turn, turn].concat(), "{rate}");
        }
    }
}
