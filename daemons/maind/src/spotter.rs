//! Only the selected firmware detector sees RawMainMic. The child has a
//! private socket, no voice history and no access to the capture thread.
use crate::config::VoiceCfg;
use ls_hal::wav::f32_to_s16;
use ls_ipc::voice::WakeWord;
use ls_vqe::spotter::{Spotter, FRAME};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

const NATIVE: [WakeWord; 3] = [WakeWord::Alisa, WakeWord::Yasmina, WakeWord::Yandex];

fn directory(word: WakeWord) -> PathBuf {
    PathBuf::from("/system/vendor/quasar/spotter_models/activation").join(word.id())
}

pub fn options(cfg: &VoiceCfg) -> Vec<WakeWord> {
    let mut words = vec![WakeWord::Custom];
    if cfg.enabled
        && cfg.output == ls_vqe::OutputKind::Omni
        && cfg.gain == 1.0
        && matches!(&cfg.engine, ls_vqe::EngineConfig::Yandex {preset, ..} if preset == "orion")
    {
        words.extend(NATIVE.into_iter().filter(|w| directory(*w).is_dir()));
    }
    words
}

/// Entry point of the isolated child. The socket is inherited as fd 0;
/// vendor output on stdout/stderr can never be mistaken for a detection.
pub fn run(id: &str) -> io::Result<()> {
    let word = NATIVE
        .into_iter()
        .find(|w| w.id() == id)
        .ok_or_else(|| io::Error::other("unknown firmware wake word"))?;
    let mut socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let bnr = word == WakeWord::Alisa;
    let mut detector = Spotter::open(&directory(word), bnr).map_err(io::Error::other)?;
    let mut buf = vec![0u8; FRAME * if bnr { 6 } else { 4 }];
    let mut pcm = vec![0i16; buf.len() / 2];
    socket.write_all(&[1])?;
    while socket.read_exact(&mut buf).is_ok() {
        for (sample, bytes) in pcm.iter_mut().zip(buf.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*bytes);
        }
        let hit = detector.feed(&pcm).map_err(io::Error::other)?;
        socket.write_all(&[hit as u8])?;
    }
    Ok(())
}

struct Process {
    child: Child,
    socket: UnixStream,
}

impl Process {
    fn start(word: WakeWord) -> io::Result<Self> {
        let (socket, peer) = UnixStream::pair()?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        let child = Command::new(std::env::current_exe()?)
            .args(["--spotter", word.id()])
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .spawn()?;
        let mut process = Self { child, socket };
        let mut ready = [0];
        process.socket.read_exact(&mut ready)?;
        if ready != [1] {
            return Err(io::Error::other("spotter not ready"));
        }
        Ok(process)
    }

    fn feed(&mut self, data: &[u8]) -> io::Result<bool> {
        let mut reply = [0];
        self.socket.write_all(data)?;
        self.socket.read_exact(&mut reply)?;
        Ok(reply == [1])
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Frame {
    epoch: u64,
    data: Vec<u8>,
}

pub struct Worker {
    pub word: WakeWord,
    epoch: Arc<AtomicU64>,
    frames: SyncSender<Option<Frame>>,
    hits: Receiver<u64>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.reset();
    }
}

impl Worker {
    pub fn restore(cfg: &VoiceCfg) -> Option<Self> {
        let word = cfg.wake_word;
        if word == WakeWord::Custom || !options(cfg).contains(&word) {
            return None;
        }
        Self::start(word)
            .inspect_err(|e| log::error!("spotter unavailable, using configured models: {e}"))
            .ok()
    }

    pub fn start(word: WakeWord) -> io::Result<Self> {
        // Confirm that the actual firmware and model load before persisting a change.
        let mut process = Some(Process::start(word)?);
        let (frames, rx) = mpsc::sync_channel::<Option<Frame>>(4);
        let (tx, hits) = mpsc::sync_channel(1);
        let epoch = Arc::new(AtomicU64::new(0));
        let current = epoch.clone();
        std::thread::Builder::new()
            .name("spotter".into())
            .spawn(move || {
                let mut processed = None;
                for frame in rx {
                    if processed.is_some_and(|e| e != current.load(Ordering::Acquire)) {
                        process = None;
                        processed = None;
                    }
                    let Some(frame) = frame else { continue };
                    if current.load(Ordering::Acquire) != frame.epoch {
                        continue;
                    }
                    let child = process.take().map_or_else(|| Process::start(word), Ok);
                    match child.and_then(|mut child| {
                        // Loading can outlast the queue. Keep the fresh detector
                        // but discard the frame if capture has moved on.
                        if current.load(Ordering::Acquire) == frame.epoch {
                            processed = Some(frame.epoch);
                            if child.feed(&frame.data)? {
                                let _ = tx.try_send(frame.epoch);
                            }
                        }
                        Ok(child)
                    }) {
                        Ok(child) => process = Some(child),
                        Err(e) => {
                            log::error!("spotter failed: {e}");
                            std::thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
            })?;
        Ok(Self {
            word,
            epoch,
            frames,
            hits,
        })
    }

    pub fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        // Wake a waiting worker to discard the old detector even on a long mute.
        let _ = self.frames.try_send(None);
    }

    pub fn feed(&self, omni: &[i16], bnr: &[i16], raw: &[f32]) -> bool {
        let with_bnr = self.word == WakeWord::Alisa;
        if omni.len() != FRAME || raw.len() != FRAME || (with_bnr && bnr.len() != FRAME) {
            self.reset();
            return false;
        }
        let mut data = Vec::with_capacity(FRAME * if with_bnr { 6 } else { 4 });
        for i in 0..FRAME {
            data.extend(omni[i].to_le_bytes());
            if with_bnr {
                data.extend(bnr[i].to_le_bytes());
            }
            data.extend(f32_to_s16(raw[i]).to_le_bytes());
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        if self.frames.try_send(Some(Frame { epoch, data })).is_err() {
            self.reset();
            return false;
        }
        self.hits.try_recv() == Ok(epoch)
    }
}
