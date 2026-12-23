//! Voice front-end: capture → channel map → VQE → mono S16 stream for other processes.
//!
//! Clients connect to `voice.sock` and send one JSON line, e.g. `{"history_ms": 2000}`.
//! maind answers with one JSON line
//! `{"format":"s16le","rate":16000,"channels":1,"position":<abs sample index>}` and then
//! streams raw PCM: first up to `history_ms` of buffered audio (for a pre-roll before a wake
//! word), then live audio. llmd can opt into live Omni + BNR blocks (ls_ipc::voice). A client that cannot keep up is disconnected; it may reconnect.

use crate::config::VoiceCfg;
use crate::spectrum::{Analyzer, Levels};
use crate::spotter;
use ls_hal::alsa::{Direction, Pcm};
use ls_hal::wav;
use ls_ipc::voice::Wake;
use ls_vqe::framer::Framer;
use ls_vqe::{build_engine, OutputKind, VoiceEngine};
use serde::Serialize;
use serde_json::json;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Blocks queued per client before it counts as stalled (one block ≈ 32 ms → ≈ 2 s).
const CLIENT_QUEUE_BLOCKS: usize = 64;

struct Client {
    vqe: bool,
    wake: bool,
    tx: std::sync::mpsc::SyncSender<Arc<Vec<u8>>>,
}

pub struct Hub {
    rate: u32,
    history: VecDeque<i16>,
    capacity: usize,
    /// Absolute index of the next sample to be pushed.
    position: u64,
    clients: Vec<Client>,
    muted: bool,
    pub spotter: Option<spotter::Worker>,
    pub level_db: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceStatus {
    pub running: bool,
    pub rate: u32,
    pub position: u64,
    pub clients: usize,
    pub level_db: f32,
    pub engine: String,
    pub bnr_db: Option<f32>,
    pub reference_db: Option<f32>,
    pub playback: bool,
    pub speaker_level: i32,
    pub omni_mic: Option<usize>,
    pub mic_health: Vec<f32>,
    pub capture_gaps: u64,
    pub error: Option<String>,
    #[serde(skip)]
    pub analyze_music: bool,
    #[serde(skip)]
    pub capture_rate: u32,
    #[serde(skip)]
    pub spectrum: Option<(Instant, Levels)>,
    #[serde(skip)]
    pub room: Option<(u64, Arc<ls_ipc::room::Profile>)>,
    #[serde(skip)]
    pub observation: Option<ls_ipc::room::Observation>,
}

fn db(power: f32) -> f32 {
    10.0 * power.max(1e-12).log10()
}

// The last two Orion references are ultrasound. They must not put
// the wake word in playback mode. Use the strongest audible channel.
fn reference_db(samples: &[f32], channels: usize) -> f32 {
    if channels == 0 {
        return -120.0;
    }
    let mut power = [0.0f32; 5];
    for frame in samples.chunks_exact(channels) {
        for (sum, x) in power.iter_mut().zip(frame) {
            *sum += x * x;
        }
    }
    db(power.into_iter().fold(0.0, f32::max) / (samples.len() / channels).max(1) as f32)
}

impl Hub {
    pub fn new(rate: u32, history_seconds: u32) -> Self {
        let capacity = (rate * history_seconds.max(1)) as usize;
        Hub {
            rate,
            history: VecDeque::with_capacity(capacity),
            capacity,
            position: 0,
            clients: Vec::new(),
            muted: false,
            spotter: None,
            level_db: -120.0,
        }
    }

    /// Appends samples. While the microphones are muted the stream carries silence: no private
    /// audio leaves maind even if the hardware switch does not cut the signal completely.
    fn push(&mut self, samples: &[i16], bnr: &[i16], playback: bool, wake: Wake) {
        let silence;
        let samples = if self.muted {
            silence = vec![0i16; samples.len()];
            &silence[..]
        } else {
            samples
        };
        for &s in samples {
            if self.history.len() == self.capacity {
                self.history.pop_front();
            }
            self.history.push_back(s);
        }
        self.position += samples.len() as u64;
        let e: f64 = samples
            .iter()
            .map(|&s| (s as f64 / 32768.0).powi(2))
            .sum::<f64>()
            / samples.len().max(1) as f64;
        self.level_db = if e > 0.0 {
            (10.0 * e.log10()) as f32
        } else {
            -120.0
        };
        if self.clients.is_empty() {
            return;
        }
        let mut mono = None;
        let mut vqe = None;
        let mut with_wake = None;
        // Only encode each requested format once, never wait on a slow client.
        let mut lost_listener = false;
        self.clients.retain(|c| {
            let bytes = if c.vqe {
                let cache = if c.wake { &mut with_wake } else { &mut vqe };
                cache.get_or_insert_with(|| {
                    Arc::new(ls_ipc::voice::Block::encode(
                        samples,
                        bnr,
                        playback,
                        self.muted,
                        if c.wake { wake } else { Wake::default() },
                    ))
                })
            } else {
                mono.get_or_insert_with(|| {
                    Arc::new(samples.iter().flat_map(|s| s.to_le_bytes()).collect())
                })
            };
            let sent = c.tx.try_send(bytes.clone()).is_ok();
            lost_listener |= c.wake && !sent;
            sent
        });
        if lost_listener && !self.clients.iter().any(|c| c.wake) {
            if let Some(worker) = &self.spotter {
                worker.reset();
            }
        }
    }

    /// Registers a client, sending the header and `history_ms` of pre-roll.
    /// The socket is written by the client's own thread through a bounded queue, so socket IO
    /// never happens under the hub lock and a stalled reader cannot delay capture.
    pub fn attach(
        &mut self,
        c: UnixStream,
        history_ms: u64,
        vqe: bool,
        wake: bool,
    ) -> std::io::Result<()> {
        let n =
            ((history_ms.saturating_mul(self.rate as u64) / 1000) as usize).min(self.history.len());
        let start = self.position - n as u64;
        let hdr = if vqe {
            json!({"format":"vqe1", "rate":self.rate, "position":start})
        } else {
            json!({"format": "s16le", "rate": self.rate, "channels": 1, "position": start})
        };
        let pre: Vec<u8> = self
            .history
            .iter()
            .skip(self.history.len() - n)
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<Vec<u8>>>(CLIENT_QUEUE_BLOCKS);
        tx.try_send(Arc::new(format!("{hdr}\n").into_bytes())).ok();
        tx.try_send(Arc::new(pre)).ok();
        std::thread::Builder::new()
            .name("voice-client".into())
            .spawn(move || {
                let mut c = c;
                for block in rx {
                    if c.write_all(&block).is_err() {
                        break;
                    }
                }
                let _ = c.shutdown(std::net::Shutdown::Both);
            })?;
        self.clients.push(Client { tx, vqe, wake });
        Ok(())
    }

    /// Microphones muted: from now on the stream carries silence, and the history recorded
    /// before is wiped, so nobody can fetch earlier speech as pre-roll while muted.
    pub fn set_muted(&mut self, muted: bool) {
        if muted && !self.muted {
            self.history.clear();
            if let Some(worker) = &self.spotter {
                worker.reset();
            }
        }
        self.muted = muted;
    }

    /// Disconnects every client (their writer threads end when the queue closes).
    pub fn drop_clients(&mut self) {
        if let Some(worker) = &self.spotter {
            worker.reset();
        }
        self.clients.clear();
        self.history.clear();
    }

    pub fn clients(&self) -> usize {
        self.clients.len()
    }
    pub fn position(&self) -> u64 {
        self.position
    }
}

/// Accepts voice clients.
pub fn serve(path: &Path, hub: Arc<Mutex<Hub>>, allow_vqe: bool) -> std::io::Result<()> {
    let (listener, lock) = ls_ipc::listen(path)?;
    std::thread::Builder::new()
        .name("voice-accept".into())
        .spawn(move || {
            let _lock = lock;
            for conn in listener.incoming().flatten() {
                let hub = hub.clone();
                std::thread::spawn(move || {
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut line = String::new();
                    let reader = conn.try_clone().map(BufReader::new);
                    if reader.and_then(|mut r| r.read_line(&mut line)).is_err() {
                        return;
                    }
                    let request: serde_json::Value =
                        serde_json::from_str(&line).unwrap_or_default();
                    let history_ms = request["history_ms"].as_u64().unwrap_or(0);
                    let vqe = allow_vqe && request["vqe"] == 1 && history_ms == 0;
                    let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
                    let wake = vqe && request["wake"] == true;
                    if let Err(e) = hub.lock().unwrap().attach(conn, history_ms, vqe, wake) {
                        log::warn!("voice client: {e}");
                    }
                });
            }
        })?;
    Ok(())
}

/// Capture source producing interleaved S16 frames of `channels`.
enum Source {
    Alsa(Pcm),
    File {
        data: Vec<i16>,
        pos: usize,
        rate: u32,
        started: Instant,
        sent: u64,
    },
    Silence {
        rate: u32,
        started: Instant,
        sent: u64,
    },
}

impl Source {
    fn open(spec: &str, channels: usize, rate: u32) -> Result<Source, String> {
        if let Some(pcm) = spec.strip_prefix("alsa:") {
            log::warn!("voice: opening ALSA capture {pcm} ({channels} ch @ {rate} Hz)");
            return Ok(Source::Alsa(Pcm::open(
                pcm,
                Direction::Capture,
                channels as u32,
                rate,
                100_000,
            )?));
        }
        if let Some(path) = spec.strip_prefix("file:") {
            let d = wav::read_file(path).map_err(|e| format!("{path}: {e}"))?;
            if d.spec.channels as usize != channels || d.spec.rate != rate {
                return Err(format!(
                    "{path}: {} ch @ {} Hz, need {channels} ch @ {rate} Hz",
                    d.spec.channels, d.spec.rate
                ));
            }
            let data = d.samples.iter().map(|&s| wav::f32_to_s16(s)).collect();
            return Ok(Source::File {
                data,
                pos: 0,
                rate,
                started: Instant::now(),
                sent: 0,
            });
        }
        if spec == "silence" {
            return Ok(Source::Silence {
                rate,
                started: Instant::now(),
                sent: 0,
            });
        }
        Err(format!("unknown voice source {spec}"))
    }

    /// Fills `buf` with whole frames; paces non-ALSA sources to real time.
    fn read(&mut self, buf: &mut [i16], channels: usize) -> Result<usize, String> {
        match self {
            Source::Alsa(p) => p.read(buf),
            Source::File {
                data,
                pos,
                rate,
                started,
                sent,
            } => {
                pace(*started, *sent, *rate);
                let frames = buf.len() / channels;
                for f in 0..frames {
                    if *pos + channels > data.len() {
                        *pos = 0;
                    }
                    buf[f * channels..(f + 1) * channels]
                        .copy_from_slice(&data[*pos..*pos + channels]);
                    *pos += channels;
                }
                *sent += frames as u64;
                Ok(frames)
            }
            Source::Silence {
                rate,
                started,
                sent,
            } => {
                pace(*started, *sent, *rate);
                buf.fill(0);
                let frames = buf.len() / channels;
                *sent += frames as u64;
                Ok(frames)
            }
        }
    }
}

fn pace(started: Instant, sent: u64, rate: u32) {
    let due = started + Duration::from_secs_f64(sent as f64 / rate as f64);
    let now = Instant::now();
    if due > now {
        std::thread::sleep(due - now);
    }
}

/// Starts the pipeline thread. Returns the shared status cell.
/// `speaker_level`: current loudspeaker level for the engine (stock capability scale).
pub fn start(
    cfg: VoiceCfg,
    hub: Arc<Mutex<Hub>>,
    stop: Arc<AtomicBool>,
    speaker_level: Arc<AtomicI32>,
) -> Arc<Mutex<VoiceStatus>> {
    let status = Arc::new(Mutex::new(VoiceStatus {
        running: false,
        rate: 16000,
        position: 0,
        clients: 0,
        level_db: -120.0,
        engine: String::new(),
        bnr_db: None,
        reference_db: None,
        playback: false,
        speaker_level: 0,
        omni_mic: None,
        mic_health: Vec::new(),
        capture_gaps: 0,
        error: None,
        analyze_music: false,
        capture_rate: 0,
        spectrum: None,
        room: None,
        observation: None,
    }));
    let st = status.clone();
    std::thread::Builder::new()
        .name("voice".into())
        .spawn(move || {
            // Supervised: a capture/VQE failure restarts the pipeline with backoff (1 s … 30 s)
            // instead of silently ending voice while maind keeps running.
            let mut backoff = Duration::from_secs(1);
            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                match run(&cfg, &hub, &stop, &st, &speaker_level) {
                    Ok(()) => break,
                    Err(e) => {
                        log::error!("voice pipeline: {e}; restarting in {} s", backoff.as_secs());
                        // Clients must notice the gap (they reconnect for a fresh header).
                        hub.lock().unwrap().drop_clients();
                        let mut s = st.lock().unwrap();
                        s.running = false;
                        s.observation = None;
                        s.room = None;
                        s.error = Some(e);
                    }
                }
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
                let until = Instant::now() + backoff;
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        })
        .expect("spawn voice thread");
    status
}

fn run(
    cfg: &VoiceCfg,
    hub: &Arc<Mutex<Hub>>,
    stop: &AtomicBool,
    status: &Mutex<VoiceStatus>,
    speaker_level: &AtomicI32,
) -> Result<(), String> {
    let mut engine: Box<dyn VoiceEngine> = build_engine(&cfg.engine)?;
    let info = engine.info();
    if info.mics != cfg.map.mics.len() || info.speakers != cfg.map.speakers.len() {
        return Err(format!(
            "engine wants {} mic + {} ref channels, map gives {} + {}",
            info.mics,
            info.speakers,
            cfg.map.mics.len(),
            cfg.map.speakers.len()
        ));
    }
    let ch = cfg.map.capture_channels;
    let mut source = Source::open(&cfg.source, ch, info.input_rate)?;
    let mut framer = Framer::new(cfg.map.clone(), info.chunk)?;
    {
        let mut s = status.lock().unwrap();
        s.running = true;
        s.capture_rate = info.input_rate;
        s.error = None;
        s.rate = info.output_rate;
        s.engine = engine.name().to_string();
    }
    log::info!(
        "voice: {} engine {:?}, source {}",
        engine.name(),
        info,
        cfg.source
    );
    let mut buf = vec![0i16; 512 * ch];
    let mut out = Vec::with_capacity(info.frame);
    let mut bnr = Vec::with_capacity(info.frame);
    let mut playback_tail = 0usize;
    let mut err = None;
    let mut level_sent = None;
    let mut analyzer = None;
    let mut room: Option<crate::room::Analyzer> = None;
    while !stop.load(Ordering::Relaxed) {
        let level = speaker_level.load(Ordering::Relaxed);
        if level_sent != Some(level) {
            room = None;
            engine.set_speaker_volume(level);
            level_sent = Some(level);
        }
        let n = source.read(&mut buf, ch)?;
        if n == 0 {
            room = None;
            status.lock().unwrap().capture_gaps += 1;
            framer = Framer::new(cfg.map.clone(), info.chunk)?;
            hub.lock().unwrap().drop_clients();
            continue;
        }
        framer.push_s16(&buf[..n * ch], |m, s| {
            if err.is_some() {
                return;
            }
            // Use the time-aligned input before echo cancellation. Never pass
            // microphone samples to an IPC client or a second capture device.
            let request = if cfg.room_analysis && level > 0 && !hub.lock().unwrap().muted {
                status.lock().unwrap().room.clone()
            } else {
                None
            };
            if let Some((epoch, profile)) = request {
                if room.as_ref().is_none_or(|a| a.epoch != epoch) {
                    room = crate::room::Analyzer::new(
                        epoch,
                        profile,
                        info.input_rate,
                        info.mics,
                        info.speakers,
                    );
                }
                if let Some(report) = room
                    .as_mut()
                    .and_then(|a| a.push(m, s, info.mics, info.speakers))
                {
                    status.lock().unwrap().observation = Some(report);
                }
            } else {
                room = None
            }
            if let Err(e) = engine.process(m, s) {
                err = Some(e);
                return;
            }
            let bands = if status.lock().unwrap().analyze_music {
                analyzer
                    .get_or_insert_with(|| Analyzer::new(info.input_rate))
                    .push(s, info.speakers)
            } else {
                analyzer = None;
                None
            };
            out.clear();
            out.extend(
                engine
                    .output(cfg.output)
                    .iter()
                    .map(|&x| wav::f32_to_s16(x * cfg.gain)),
            );
            let reduced = engine.output(OutputKind::NoiseReduced);
            bnr.clear();
            if reduced.len() == out.len() {
                bnr.extend(reduced.iter().copied().map(wav::f32_to_s16));
            }
            let reference = reference_db(s, info.speakers);
            // Hold across brief gaps in music and the acoustic tail.
            playback_tail = if reference > -65.0 {
                info.output_rate as usize / 3
            } else {
                playback_tail.saturating_sub(out.len())
            };
            let mut h = hub.lock().unwrap();
            let playback = !h.muted && playback_tail > 0;
            let mut wake = Wake::default();
            if let Some(worker) = &h.spotter {
                wake.word = worker.word;
                wake.confirmed = !h.muted
                    && h.clients.iter().any(|c| c.wake)
                    && worker.feed(&out, &bnr, engine.output(OutputKind::RawMainMic));
            }
            h.push(&out, &bnr, playback, wake);
            let mut st = status.lock().unwrap();
            st.position = h.position();
            st.clients = h.clients();
            st.level_db = h.level_db;
            st.speaker_level = level;
            st.playback = playback;
            st.reference_db = (!h.muted).then_some(reference);
            st.bnr_db = (!h.muted && !bnr.is_empty())
                .then(|| db(reduced.iter().map(|x| x * x).sum::<f32>() / reduced.len() as f32));
            if let Some((index, health)) = (!h.muted).then(|| engine.mic_health()).flatten() {
                st.omni_mic = Some(index);
                st.mic_health = health;
            } else {
                st.omni_mic = None;
                st.mic_health.clear();
            }
            if let Some(levels) = bands {
                st.spectrum = Some((Instant::now(), levels));
            }
        });
        if let Some(e) = err.take() {
            return Err(e);
        }
    }
    status.lock().unwrap().running = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn history_and_live_stream() {
        let dir = std::env::temp_dir().join(format!("ls-voice-{}", std::process::id()));
        let path = dir.join("voice.sock");
        let hub = Arc::new(Mutex::new(Hub::new(16000, 1)));
        serve(&path, hub.clone(), true).unwrap();
        hub.lock()
            .unwrap()
            .push(&(0..100).collect::<Vec<i16>>(), &[], false, Wake::default());

        let mut c = UnixStream::connect(&path).unwrap();
        c.write_all(b"{\"history_ms\": 2}\n").unwrap(); // 2 ms = 32 samples
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = BufReader::new(c.try_clone().unwrap());
        let mut hdr = String::new();
        r.read_line(&mut hdr).unwrap();
        let v: serde_json::Value = serde_json::from_str(&hdr).unwrap();
        assert_eq!(v["position"], 68);
        // Wait for registration, then push live data.
        let deadline = Instant::now() + Duration::from_secs(2);
        while hub.lock().unwrap().clients() == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        hub.lock()
            .unwrap()
            .push(&[1000, 1001], &[], false, Wake::default());
        let mut pcm = vec![0u8; 34 * 2];
        r.read_exact(&mut pcm).unwrap();
        let s: Vec<i16> = pcm
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(s[0], 68);
        assert_eq!(s[31], 99);
        assert_eq!(&s[32..], &[1000, 1001]);
    }

    #[test]
    fn only_subscribed_live_clients_receive_spotter_decisions() {
        let mut h = Hub::new(16000, 1);
        let mut attach = |wake| {
            let (c, r) = UnixStream::pair().unwrap();
            h.attach(c, 0, true, wake).unwrap();
            let mut reader = BufReader::new(r);
            reader.read_line(&mut String::new()).unwrap();
            reader
        };
        let mut legacy = attach(false);
        let mut assistant = attach(true);
        let wake = Wake {
            word: ls_ipc::voice::WakeWord::Alisa,
            confirmed: true,
        };
        h.push(&[1], &[2], false, wake);
        let read = |r: &mut BufReader<UnixStream>| ls_ipc::voice::Block::read(r, true).unwrap();
        let mut block = read(&mut assistant);
        assert_eq!(block.wake, wake);
        block.wake = Wake::default();
        assert_eq!(read(&mut legacy), block);
    }

    #[test]
    fn dual_client_is_live_only_and_mute_covers_both_outputs() {
        let mut h = Hub::new(16000, 1);
        let (c, r) = UnixStream::pair().unwrap();
        h.push(&[1, 2], &[3, 4], true, Wake::default());
        h.attach(c, 0, true, false).unwrap();
        let mut r = BufReader::new(r);
        let mut hdr = String::new();
        r.read_line(&mut hdr).unwrap();
        assert!(hdr.contains("vqe1"));
        h.push(&[5, 6], &[7, 8], true, Wake::default());
        let b = ls_ipc::voice::Block::read(&mut r, true).unwrap();
        assert_eq!((b.omni, b.bnr, b.playback), (vec![5, 6], vec![7, 8], true));
        h.set_muted(true);
        h.push(&[1, 2], &[3, 4], true, Wake::default());
        let b = ls_ipc::voice::Block::read(&mut r, true).unwrap();
        assert!(b.muted && b.bnr.is_empty() && !b.playback);
        assert_eq!(b.omni, [0, 0]);
        assert_eq!(reference_db(&[0., 0., 0., 0., 0., 0.9, 0.9], 7), -120.);
        assert!(reference_db(&[0., 0., 0., 0., 0.5, 0., 0.], 7) > -7.);
    }

    #[test]
    fn mute_wipes_history() {
        let mut h = Hub::new(16000, 2);
        h.push(&[1000; 1600], &[], false, Wake::default());
        h.set_muted(true);
        h.push(&[1000; 320], &[], false, Wake::default());
        assert!(h.history.iter().all(|&s| s == 0));
        assert_eq!(h.history.len(), 320);
        h.set_muted(false);
        h.push(&[1000; 160], &[], false, Wake::default());
        h.drop_clients();
        assert!(h.history.is_empty());
    }

    #[test]
    fn pipeline_recovers_after_source_failure() {
        let dir = std::env::temp_dir().join(format!("ls-voice-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wavp = dir.join("late.wav");
        let _ = std::fs::remove_file(&wavp);
        let cfg = VoiceCfg {
            enabled: true,
            source: format!("file:{}", wavp.display()),
            ..Default::default()
        };
        let hub = Arc::new(Mutex::new(Hub::new(16000, 2)));
        let stop = Arc::new(AtomicBool::new(false));
        let st = start(cfg, hub.clone(), stop.clone(), Arc::new(AtomicI32::new(5)));
        std::thread::sleep(Duration::from_millis(200));
        assert!(st.lock().unwrap().error.is_some());
        let spec = wav::WavSpec {
            channels: 13,
            rate: 96000,
            format: wav::SampleFormat::S16,
        };
        let mut w = wav::create(&wavp, spec).unwrap();
        w.write_f32(&vec![0.1; 13 * 9600]).unwrap();
        w.finish().unwrap();
        let t0 = Instant::now();
        while !st.lock().unwrap().running && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
        let s = st.lock().unwrap();
        assert!(s.error.is_none(), "{:?}", s.error);
    }

    #[test]
    fn pipeline_with_sim_engine_and_file() {
        // 13-channel 96 kHz file through the sim engine produces 16 kHz output.
        let dir = std::env::temp_dir().join(format!("ls-voice-pipe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wavp = dir.join("in.wav");
        let spec = wav::WavSpec {
            channels: 13,
            rate: 96000,
            format: wav::SampleFormat::S16,
        };
        let mut w = wav::create(&wavp, spec).unwrap();
        let tone: Vec<f32> = (0..9600)
            .flat_map(|i| {
                let v = 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 96000.0).sin();
                std::iter::repeat_n(v, 13)
            })
            .collect();
        w.write_f32(&tone).unwrap();
        w.finish().unwrap();

        let cfg = VoiceCfg {
            enabled: true,
            source: format!("file:{}", wavp.display()),
            ..Default::default()
        };
        let hub = Arc::new(Mutex::new(Hub::new(16000, 2)));
        let stop = Arc::new(AtomicBool::new(false));
        let st = start(cfg, hub.clone(), stop.clone(), Arc::new(AtomicI32::new(5)));
        let t0 = Instant::now();
        while hub.lock().unwrap().position() < 1600 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        assert!(
            hub.lock().unwrap().position() >= 1600,
            "{:?}",
            st.lock().unwrap()
        );
        assert!(hub.lock().unwrap().level_db > -20.0);
    }
}
