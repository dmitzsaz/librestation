//! Voice input from maind and answer playback.

use ls_hal::alsa::{Direction, Pcm};
use ls_hal::wav::{self, SampleFormat, WavSpec};
use ls_ipc::voice::Block;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::time::Duration;

/// Where captured audio goes besides the main loop: the wake word (straight from the capture
/// thread, so a busy main loop never delays or drops it) and optional debug recordings.
#[derive(Clone, Default)]
pub struct Tap {
    pub wake: Option<SyncSender<(u64, Block)>>,
    pub dual: bool,
    pub debug: Option<crate::debug::Debug>,
    /// Blocks the wake-word thread could not take (it fell behind).
    pub wake_dropped: Arc<AtomicU64>,
}

impl Tap {
    fn feed(&self, block: &Block) {
        if let Some(d) = &self.debug {
            d.write(crate::debug::Stream::Mic, &block.omni);
        }
        if let Some(w) = &self.wake {
            if w.try_send((self.wake_dropped.load(Ordering::Relaxed), block.clone()))
                .is_err()
            {
                self.wake_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// The stream has a hole (overrun, reconnect): the detector must not join the two sides.
    fn gap(&self) {
        if let Some(w) = &self.wake {
            if w.try_send((self.wake_dropped.load(Ordering::Relaxed), Block::default()))
                .is_err()
            {
                self.wake_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Connects to maind's voice socket and forwards 16 kHz blocks; reconnects forever.
pub fn spawn_voice_reader<T: Send + 'static>(
    path: PathBuf,
    tx: Sender<T>,
    wrap: fn(Block) -> T,
    connected: fn(bool) -> T,
    tap: Tap,
) {
    std::thread::Builder::new()
        .name("voice-in".into())
        .spawn(move || loop {
            match UnixStream::connect(&path) {
                Ok(mut s) => {
                    let request = if tap.dual {
                        "{\"history_ms\":0,\"vqe\":1}\n"
                    } else {
                        "{\"history_ms\":0}\n"
                    };
                    let sent = s.write_all(request.as_bytes());
                    let mut r = BufReader::new(s);
                    let mut hdr = String::new();
                    let header = sent
                        .and_then(|_| r.read_line(&mut hdr))
                        .ok()
                        .and_then(|_| serde_json::from_str::<serde_json::Value>(&hdr).ok())
                        .unwrap_or_default();
                    let framed = header["format"] == "vqe1" && tap.dual;
                    if header["rate"] != 16000
                        || (!framed && (header["format"] != "s16le" || header["channels"] != 1))
                    {
                        log::warn!("invalid voice stream header");
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    log::info!("voice stream: {}", hdr.trim());
                    tap.gap();
                    let _ = tx.send(connected(true));
                    while let Ok(block) = Block::read(&mut r, framed) {
                        tap.feed(&block);
                        if tx.send(wrap(block)).is_err() {
                            return;
                        }
                    }
                    tap.gap();
                    let _ = tx.send(connected(false));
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
pub fn spawn_alsa_reader<T: Send + 'static>(
    device: String,
    rate: u32,
    channel: Option<usize>,
    tx: Sender<T>,
    wrap: fn(Block) -> T,
    connected: fn(bool) -> T,
    tap: Tap,
) {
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
                    tap.gap();
                    let _ = tx.send(connected(true));
                    let frame = rate as usize / 50;
                    let mut buf = vec![0i16; frame * channels as usize];
                    loop {
                        match pcm.read(&mut buf) {
                            Ok(0) => tap.gap(), // overrun recovered: samples are missing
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
                                let mono = Block::mono(mono);
                                tap.feed(&mono);
                                if tx.send(wrap(mono)).is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                log::warn!("microphone: {e}");
                                break;
                            }
                        }
                    }
                    let _ = tx.send(connected(false));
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

/// The two ends of the same mono sample timeline, including streaming silence.
pub struct Player {
    tx: Option<Sender<Vec<i16>>>,
    rate: u32,
    queued: u64,
    speech_end: u64,
    played: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

pub enum Sink {
    /// Real speakers (`alsa:default`).
    Alsa(String),
    /// Simulator: each answer is appended to `<dir>/answer-N.wav`.
    Files(PathBuf),
    Null,
}

impl Player {
    pub fn start(sink: &Sink, rate: u32) -> Result<Player, String> {
        let (tx, rx) = mpsc::channel::<Vec<i16>>();
        let played = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (progress, s) = (played.clone(), stop.clone());
        match sink {
            Sink::Alsa(name) => {
                // Opened with the first sound and closed after a second of quiet (see `Speaker`).
                let name = name.clone();
                let s2 = s.clone();
                std::thread::spawn(move || {
                    let out = std::cell::RefCell::new(Speaker::new(name, rate));
                    play_loop(
                        rx,
                        progress,
                        s,
                        |chunk| out.borrow_mut().write(chunk, &s2),
                        || out.borrow_mut().idle(),
                        || out.borrow_mut().close(true),
                    )
                });
            }
            Sink::Files(dir) => {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                let path = next_file(dir);
                let w = wav::create(
                    &path,
                    WavSpec {
                        channels: 1,
                        rate,
                        format: SampleFormat::S16,
                    },
                )
                .map_err(|e| e.to_string())?;
                log::info!("sim playback -> {}", path.display());
                let w2 = Arc::new(std::sync::Mutex::new(Some(w)));
                let w3 = w2.clone();
                std::thread::spawn(move || {
                    play_loop(
                        rx,
                        progress,
                        s,
                        move |chunk| {
                            if let Some(w) = w2.lock().unwrap().as_mut() {
                                let _ = w.write_s16(chunk);
                            }
                            // Real-time pacing so state transitions look like on the device.
                            std::thread::sleep(Duration::from_secs_f64(
                                chunk.len() as f64 / rate as f64,
                            ));
                            Some(0)
                        },
                        || Some(0),
                        move || {
                            if let Some(w) = w3.lock().unwrap().take() {
                                let _ = w.finish();
                            }
                        },
                    )
                });
            }
            Sink::Null => {
                std::thread::spawn(move || play_loop(rx, progress, s, |_| None, || None, || {}));
            }
        }
        Ok(Player {
            tx: Some(tx),
            rate,
            queued: 0,
            speech_end: 0,
            played,
            stop,
        })
    }

    pub fn queued_ms(&self) -> u64 {
        self.queued * 1000 / u64::from(self.rate)
    }

    pub fn played_ms(&self) -> u64 {
        self.played.load(Ordering::Relaxed) * 1000 / u64::from(self.rate)
    }

    pub fn enqueue_reply(&mut self, pcm: Vec<i16>, loud: bool) {
        self.enqueue(pcm);
        if loud {
            self.speech_end = self.queued;
        }
    }

    /// GPT-Live sends silence continuously. Only wait for the last speech
    /// packet, including the samples already written but buffered by ALSA.
    pub fn pending_speech_ms(&self) -> u64 {
        let played = self.played.load(Ordering::Relaxed);
        (self.speech_end.saturating_sub(played) * 1000).div_ceil(u64::from(self.rate))
    }

    pub fn trailing_quiet_ms(&self) -> u64 {
        (self.queued - self.speech_end) * 1000 / u64::from(self.rate)
    }

    pub fn enqueue(&mut self, pcm: Vec<i16>) {
        if let Some(tx) = &self.tx {
            self.queued += pcm.len() as u64;
            let _ = tx.send(pcm);
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.tx = None;
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Writes the whole chunk (mono): short writes continue with the rest, a recovered underrun
/// (0 frames) retries the same data. Stops on `stop` or an unrecoverable error (logged; the
/// answer is cut, the turn still ends when the queue drains).
fn write_all(
    mut chunk: &[i16],
    stop: &AtomicBool,
    mut write: impl FnMut(&[i16]) -> Result<usize, String>,
) -> bool {
    let mut stalls = 0;
    while !chunk.is_empty() && !stopping(stop) {
        match write(chunk) {
            Ok(0) => {
                stalls += 1;
                if stalls > 50 {
                    log::error!("playback: device accepts no data, dropping the rest");
                    return false;
                }
            }
            Ok(n) => {
                stalls = 0;
                chunk = &chunk[n.min(chunk.len())..];
            }
            Err(e) => {
                log::error!("playback: {e}");
                return false;
            }
        }
    }
    chunk.is_empty()
}

/// `idle` runs whenever the queue has been empty for 50 ms; `finish` once the player is done
/// (not after `stop` or a shutdown: whatever is queued is cut then).
fn play_loop(
    rx: Receiver<Vec<i16>>,
    played: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    mut write: impl FnMut(&[i16]) -> Option<u64>,
    mut idle: impl FnMut() -> Option<u64>,
    finish: impl FnOnce(),
) {
    let mut position = 0u64;
    let advance = |end: u64, delay: Option<u64>| {
        if let Some(delay) = delay {
            played.fetch_max(end.saturating_sub(delay), Ordering::Relaxed);
        }
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(pcm) => {
                for chunk in pcm.chunks(1024) {
                    if stopping(&stop) {
                        break;
                    }
                    // Dropped chunks still occupy space on the source timeline. Only
                    // publish a playhead when the sink actually took the audio.
                    position += chunk.len() as u64;
                    advance(position, write(chunk));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                advance(position, idle());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if stopping(&stop) {
            break;
        }
    }
    if !stopping(&stop) {
        finish();
    }
}

/// The player was stopped, or llmd is shutting down.
fn stopping(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst) || SHUTDOWN.load(Ordering::SeqCst)
}

/// Set on SIGTERM/SIGINT: players close their devices and end.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
/// Playback devices open right now.
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Stops every player and waits (at most `timeout`) until their devices are closed, so the
/// speaker dmix is left clean for the next process (see `ls_hal::alsa::clear_stale_dmix`).
pub fn shutdown_playback(timeout: Duration) {
    SHUTDOWN.store(true, Ordering::SeqCst);
    let until = std::time::Instant::now() + timeout;
    while OPEN.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// ipc_key of the speakers dmix (`/etc/asound.conf`, TIDAL's asound.conf too).
const SPEAKER_DMIX_KEY: i32 = 1024;
/// Quiet this long closes the device (the next sound opens it again).
const SPEAKER_IDLE_CLOSE: Duration = Duration::from_secs(1);

/// The ALSA device of one player, open only while there is something to play: an open dmix
/// client that dies (a restart, a crash) would leave the speakers dead for everyone after it.
struct Speaker {
    name: String,
    rate: u32,
    pcm: Option<Pcm>,
    last: std::time::Instant,
    failed: bool,
}

impl Speaker {
    fn new(name: String, rate: u32) -> Self {
        Speaker {
            name,
            rate,
            pcm: None,
            last: std::time::Instant::now(),
            failed: false,
        }
    }

    fn write(&mut self, chunk: &[i16], stop: &AtomicBool) -> Option<u64> {
        self.last = std::time::Instant::now();
        if self.pcm.is_none() {
            if ls_hal::alsa::clear_stale_dmix(SPEAKER_DMIX_KEY) {
                log::warn!("playback: removed a dead speaker dmix left by a killed client");
            }
            match Pcm::open(&self.name, Direction::Playback, 1, self.rate, 100_000) {
                Ok(p) => {
                    OPEN.fetch_add(1, Ordering::SeqCst);
                    self.pcm = Some(p);
                    self.failed = false;
                }
                Err(e) => {
                    if !self.failed {
                        log::error!("playback: {e}");
                    }
                    self.failed = true; // logged once per failure streak, the sound is dropped
                    return None;
                }
            }
        }
        let p = self.pcm.as_mut()?;
        write_all(chunk, stop, |c| p.write(c)).then(|| p.playback_delay().unwrap_or(0))
    }

    fn idle(&mut self) -> Option<u64> {
        let delay = self.pcm.as_mut()?.playback_delay();
        if self.last.elapsed() >= SPEAKER_IDLE_CLOSE {
            self.close(true);
        }
        delay
    }

    /// `drain`: let what is buffered play out first.
    fn close(&mut self, drain: bool) {
        if let Some(mut p) = self.pcm.take() {
            if drain && !SHUTDOWN.load(Ordering::SeqCst) {
                p.drain();
            }
            drop(p);
            OPEN.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.close(false);
    }
}

fn next_file(dir: &Path) -> PathBuf {
    (1..)
        .map(|n| dir.join(format!("answer-{n}.wav")))
        .find(|p| !p.exists())
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn speech_tail_waits_for_the_device_but_not_streaming_silence() {
        let mut p = Player::start(&Sink::Null, 48_000).unwrap();
        p.enqueue_reply(vec![1000; 960], true);
        p.enqueue_reply(vec![0; 9600], false);
        assert_eq!(p.pending_speech_ms(), 20);
        assert_eq!(p.trailing_quiet_ms(), 200);
        p.played.store(959, Ordering::Relaxed);
        assert_eq!(p.pending_speech_ms(), 1);
        p.played.store(960, Ordering::Relaxed);
        assert_eq!(p.pending_speech_ms(), 0);
        p.enqueue_reply(vec![1000; 960], true);
        assert_eq!(p.pending_speech_ms(), 220);
        assert_eq!(p.trailing_quiet_ms(), 0);
        p.played.store(11520, Ordering::Relaxed);
        assert_eq!(p.pending_speech_ms(), 0);
    }

    #[test]
    fn playback_progress_subtracts_device_delay_without_rewinding() {
        let (tx, rx) = mpsc::channel();
        for _ in 0..4 {
            tx.send(vec![0; 960]).unwrap();
        }
        drop(tx);
        let pos = Arc::new(AtomicU64::new(0));
        let mut delays = [Some(480), Some(1600), None, Some(960)].into_iter();
        let mut before = vec![];
        play_loop(
            rx,
            pos.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| {
                before.push(pos.load(Ordering::Relaxed));
                delays.next().unwrap()
            },
            || unreachable!(),
            || {},
        );
        assert_eq!(before, [0, 480, 480, 480]);
        assert_eq!(pos.load(Ordering::Relaxed), 2880);
    }

    #[test]
    fn short_writes_and_recovered_underruns_keep_all_audio() {
        let data: Vec<i16> = (0..2000).collect();
        let mut got = Vec::new();
        let mut calls = 0;
        write_all(&data, &AtomicBool::new(false), |c| {
            calls += 1;
            if calls % 3 == 0 {
                return Ok(0); // underrun recovered, nothing written
            }
            let n = c.len().min(256);
            got.extend_from_slice(&c[..n]);
            Ok(n)
        });
        assert_eq!(got, data);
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
