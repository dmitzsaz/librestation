//! Mono PCM playback for station signals and assistant speech.
use crate::alsa::{Direction, Pcm};
use crate::wav::{self, SampleFormat, WavSpec};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

pub fn rms(pcm: &[i16]) -> f32 {
    (pcm.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / pcm.len().max(1) as f32).sqrt()
}

/// SIGTERM/SIGINT (supervise.sh --stop, a deploy, Ctrl-C): close the speakers before exiting.
/// A process that dies with a playback device open leaves the speaker dmix (shared with TIDAL)
/// dead for whoever opens it next.
pub fn handle_signals() {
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
            shutdown_playback(Duration::from_secs(1));
            std::process::exit(0);
        });
    if let Err(e) = spawned {
        log::error!("signal thread: {e}");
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

/// The player was stopped, or the daemon is shutting down.
fn stopping(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst) || SHUTDOWN.load(Ordering::SeqCst)
}

/// Set on SIGTERM/SIGINT: players close their devices and end.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
/// Playback devices open right now.
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Stops every player and waits (at most `timeout`) until their devices are closed, so the
/// speaker dmix is left clean for the next process (see `crate::alsa::clear_stale_dmix`).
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
            if crate::alsa::clear_stale_dmix(SPEAKER_DMIX_KEY) {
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
                if let Err(e) = p.drain() {
                    log::warn!("playback: {e}");
                }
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
}
