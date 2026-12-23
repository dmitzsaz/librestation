//! Only this thread touches storage. One atomic directory per review group.
use super::{now_ms, Group, Monitor, RATE};
use ls_hal::wav::{SampleFormat, WavSpec, WavWriter};
use serde::Serialize;
use serde_json::json;
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const MAX_CLIPS: usize = 2048;
const RESERVED: usize = 512;
const MIN_FREE: u64 = 512 * 1024 * 1024;
const MAX_SECONDS: u64 = 72 * 3600;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    until_unix: u64,
    accepted: usize,
    borderline: usize,
    likely_misses: usize,
    skipped: usize,
    stopped: Option<String>,
}

impl Stats {
    fn count(&self) -> usize {
        self.accepted + self.borderline + self.likely_misses
    }

    fn add(&mut self, kind: &str) {
        match kind {
            "accepted" => self.accepted += 1,
            "borderline" => self.borderline += 1,
            "retry1" | "retry2" => {
                self.accepted += 1;
                self.likely_misses += if kind == "retry1" { 1 } else { 2 };
            }
            _ => {}
        }
    }
}

fn deadline(dir: &Path) -> io::Result<u64> {
    let meta = dir.symlink_metadata()?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other("expected a private, owned directory"));
    }
    match fs::read_to_string(dir.join("until")) {
        Ok(text) => text.trim().parse().map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn space(dir: &Path) -> io::Result<u64> {
    let path = CString::new(dir.as_os_str().as_encoded_bytes())?;
    // SAFETY: a valid NUL-terminated path and a writable statvfs structure.
    unsafe {
        let mut v = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut v) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((v.f_bavail as u64).saturating_mul(v.f_frsize as u64))
    }
}

pub(super) fn start(m: Monitor, word: &str, rx: Receiver<Group>) -> bool {
    let dir = std::env::var_os("LS_WAKE_SAMPLES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/data/librestation/var/wake-samples"));
    let word = word.to_owned();
    std::thread::Builder::new()
        .name("wake-samples".into())
        .spawn(move || {
            let result = run(&dir, &word, &m, rx);
            m.enabled.store(false, Ordering::Release);
            let reason = match result {
                Ok(reason) => reason.to_owned(),
                Err(e) => e.to_string(),
            };
            log::info!("wake samples stopped: {reason}");
            m.stats.lock().unwrap().stopped = Some(reason);
        })
        .map_err(|e| log::error!("wake samples: {e}"))
        .is_ok()
}

fn run(dir: &Path, word: &str, m: &Monitor, rx: Receiver<Group>) -> io::Result<&'static str> {
    let until = deadline(dir)?;
    let seconds = until.saturating_sub(now_ms() / 1000);
    if seconds == 0 || seconds > MAX_SECONDS {
        return Ok("missing or expired recording window");
    }
    let expires = Instant::now() + Duration::from_secs(seconds);
    let mut stats = Stats {
        until_unix: until,
        ..Stats::default()
    };
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Some((kind, _)) = entry.file_name().to_string_lossy().split_once('-') {
                stats.add(kind);
            }
        }
    }
    if stats.count() >= MAX_CLIPS || space(dir)? < MIN_FREE {
        return Ok("storage limit");
    }
    *m.stats.lock().unwrap() = stats;
    m.enabled.store(true, Ordering::Release);
    log::info!("wake samples enabled locally until {until}, max {MAX_CLIPS} clips");
    loop {
        let message = rx.recv_timeout(Duration::from_secs(1));
        if now_ms() / 1000 >= until || Instant::now() >= expires || deadline(dir)? != until {
            return Ok("recording window closed");
        }
        let group = match message {
            Ok(group) => group,
            Err(RecvTimeoutError::Disconnected) => return Ok("detector stopped"),
            Err(RecvTimeoutError::Timeout) => continue,
        };
        let kind = match group.len() {
            3 => "retry2",
            2 => "retry1",
            _ if group[0].decision.accepted => "accepted",
            _ => "borderline",
        };
        {
            let mut stats = m.stats.lock().unwrap();
            if kind == "borderline" && stats.count() >= MAX_CLIPS - RESERVED {
                stats.skipped += 1;
                continue;
            }
            if stats.count() + group.len() > MAX_CLIPS {
                return Ok("clip limit");
            }
        }
        if space(dir)? < MIN_FREE {
            return Ok("low disk space");
        }
        write_group(dir, word, kind, &group)?;
        let mut stats = m.stats.lock().unwrap();
        stats.add(kind);
        if stats.count() >= MAX_CLIPS {
            return Ok("clip limit");
        }
    }
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn write_group(root: &Path, word: &str, kind: &str, group: &Group) -> io::Result<()> {
    let last = group.last().unwrap();
    let name = format!("{kind}-{}", last.ms);
    let dir = root.join(format!(".{name}.partial"));
    DirBuilder::new().mode(0o700).create(&dir)?;
    let result = (|| {
        let mut clips = Vec::new();
        for (i, clip) in group.iter().enumerate() {
            let mut paths = Vec::new();
            for (plane, samples) in [("omni", &clip.omni), ("bnr", &clip.bnr)] {
                let file = format!("{}-{plane}.wav", i + 1);
                let mut wav = WavWriter::new(
                    BufWriter::new(private_file(&dir.join(&file))?),
                    WavSpec {
                        rate: RATE as u32,
                        channels: 1,
                        format: SampleFormat::S16,
                    },
                )?;
                wav.write_s16(samples)?;
                wav.finish()?;
                paths.push(file);
            }
            let d = clip.decision;
            clips.push(json!({
                "attempt": i+1, "at_ms": clip.ms, "samples": clip.omni.len(),
                "before_last_ms": (last.end - clip.end) * 1000 / RATE,
                "accepted": d.accepted, "playback": d.playback,
                "background_rejected": d.background,
                "omni": d.score.omni, "bnr": d.score.bnr,
                "likely_miss": !d.accepted && last.decision.accepted,
                "label": null, "files": paths,
            }));
        }
        let metadata = json!({"version":1, "word":word, "kind":kind, "rate":RATE, "clips":clips});
        private_file(&dir.join("review.json"))?
            .write_all(&serde_json::to_vec_pretty(&metadata)?)?;
        fs::rename(&dir, root.join(name))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::{Clip, Decision};
    use super::*;
    use ls_wake::dual::Scores;
    use std::sync::mpsc;

    #[test]
    fn private_atomic_review_group_and_expiring_opt_in() {
        let root =
            std::env::temp_dir().join(format!("ls-sample-{}-{}", std::process::id(), now_ms()));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let marker = root.join("until");
        let monitor = Monitor::default();
        for until in [
            None,
            Some(now_ms() / 1000 - 1),
            Some(now_ms() / 1000 + MAX_SECONDS + 100),
        ] {
            if let Some(t) = until {
                fs::write(&marker, t.to_string()).unwrap();
            }
            assert_eq!(
                run(&root, "test", &monitor, mpsc::channel().1).unwrap(),
                "missing or expired recording window"
            );
            assert!(!monitor.enabled.load(Ordering::Acquire));
        }
        let clip = |end, accepted| Clip {
            end,
            ms: end as u64,
            decision: Decision {
                score: Scores::default(),
                playback: true,
                background: false,
                accepted,
            },
            omni: vec![11; 8000],
            bnr: vec![22; 8000],
        };
        let group = vec![clip(16000, false), clip(48000, true)];
        fs::write(&marker, (now_ms() / 1000 + 300).to_string()).unwrap();
        let (tx, rx) = mpsc::channel();
        tx.send(group).unwrap();
        drop(tx);
        assert_eq!(
            run(&root, "test", &monitor, rx).unwrap(),
            "detector stopped"
        );
        let dir = root.join("retry1-48000");
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        let file = dir.join("1-omni.wav");
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        let wav = ls_hal::wav::read_file(file).unwrap();
        assert_eq!(
            (wav.spec.rate, wav.spec.channels, wav.frames()),
            (16000, 1, 8000)
        );
        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("review.json")).unwrap()).unwrap();
        assert_eq!(meta["clips"][0]["before_last_ms"], 2000);
        assert_eq!(meta["clips"][0]["likely_miss"], true);
        assert_eq!(meta["clips"][1]["likely_miss"], false);
        assert!(meta["clips"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["label"].is_null()));
        // Restart reconstructs quota from the original group.
        let (tx, rx) = mpsc::channel();
        drop(tx);
        assert_eq!(
            run(&root, "test", &monitor, rx).unwrap(),
            "detector stopped"
        );
        assert_eq!(monitor.stats.lock().unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }
}
