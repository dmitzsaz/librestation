//! Local little-endian wire protocol. Each ALSA client has one connection.
//! Blocking device writes provide backpressure without a second PCM queue.
use super::{
    dsp::{Dsp, Settings},
    rate::Converter,
};
use ls_hal::alsa::{self, Direction, Pcm};
use ls_ipc::room::{Profile, RATE};
use std::io::{self, Read, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Sink {
    name: String,
    profile: Option<Arc<Profile>>,
    settings: Arc<Mutex<Settings>>,
}

pub fn serve(
    name: String,
    profile: Option<Arc<Profile>>,
    settings: Arc<Mutex<Settings>>,
) -> io::Result<()> {
    let path = ls_ipc::socket_path("music-pcm");
    let (listener, lock) = ls_ipc::listen(&path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::Builder::new()
        .name("music-pcm".into())
        .spawn(move || {
            let _lock = lock;
            let sink = Arc::new(Sink {
                name,
                profile,
                settings,
            });
            for stream in listener.incoming().flatten() {
                if Arc::strong_count(&sink) > 6 {
                    continue;
                }
                let sink = sink.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name("pcm".into())
                    .spawn(move || {
                        if let Err(e) = session(stream, &sink) {
                            if e.kind() != io::ErrorKind::UnexpectedEof {
                                log::warn!("music PCM: {e}")
                            }
                        }
                    })
                {
                    log::warn!("music PCM worker: {e}")
                }
            }
        })?;
    Ok(())
}

fn word(stream: &mut UnixStream) -> io::Result<u32> {
    let mut bytes = [0; 4];
    stream.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn decode(bytes: &[u8], bits: u32, pcm: &mut Vec<f32>) {
    pcm.clear();
    pcm.extend(bytes.chunks_exact(bits as usize / 8).map(|p| {
        let value = match p {
            [a, b] => i32::from_le_bytes([0, 0, *a, *b]),
            [a, b, c] => i32::from_le_bytes([0, *a, *b, *c]),
            [a, b, c, d] => i32::from_le_bytes([*a, *b, *c, *d]),
            _ => unreachable!(),
        };
        value as f32 / 2147483648.
    }));
}

fn session(mut stream: UnixStream, sink: &Sink) -> io::Result<()> {
    let name = &sink.name;
    let timeout = Some(Duration::from_secs(3));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let magic = word(&mut stream)?;
    let rate = word(&mut stream)?;
    let bits = word(&mut stream)?;
    if magic != u32::from_le_bytes(*b"LSP1")
        || !(8000..=192000).contains(&rate)
        || !matches!(bits, 16 | 24 | 32)
    {
        return Err(io::Error::other("invalid PCM format"));
    }
    let mut src = if rate == RATE {
        None
    } else {
        Some(Converter::new(rate).map_err(io::Error::other)?)
    };
    let mut dsp = Dsp::new(sink.profile.as_deref(), *sink.settings.lock().unwrap());
    let mut bytes = [0; 8192];
    let (mut samples, mut out) = (Vec::new(), Vec::new());
    let mut device: Option<Pcm> = None;
    let (mut received, mut sent) = (0u64, 0u64);
    stream.write_all(&0u32.to_le_bytes())?;
    loop {
        stream.set_read_timeout(Some(Duration::from_secs(600)))?;
        let n = word(&mut stream)?;
        if n != u32::MAX {
            if n > 1024 {
                return Err(io::Error::other("oversize PCM packet"));
            }
            let data = &mut bytes[..n as usize * bits as usize / 4];
            stream.set_read_timeout(timeout)?;
            stream.read_exact(data)?;
            received += n as u64;
            decode(data, bits, &mut samples);
            let converted = match &mut src {
                Some(filter) => filter.process(&samples, n == 0).map_err(io::Error::other)?,
                None => &samples,
            };
            let snapshot = *sink.settings.lock().unwrap();
            dsp.process(converted, snapshot, &mut out);
            if !out.is_empty() {
                if device.is_none() {
                    if name == "speakers" {
                        alsa::clear_stale_dmix(1024);
                    }
                    device = Some(
                        Pcm::open(name, Direction::Playback, 2, RATE, 100_000)
                            .map_err(io::Error::other)?,
                    );
                }
                let pcm = device.as_mut().unwrap();
                let mut pos = 0;
                let mut stalled = 0;
                while pos < out.len() {
                    let frames = pcm.write(&out[pos..]).map_err(io::Error::other)?;
                    if frames == 0 {
                        stalled += 1;
                        if stalled >= 4 {
                            return Err(io::Error::other("output stalled"));
                        }
                    } else {
                        stalled = 0
                    }
                    pos += frames * 2;
                    sent += frames as u64;
                }
            }
            if n == 0 {
                if let Some(mut pcm) = device {
                    pcm.drain().map_err(io::Error::other)?;
                }
                return stream.write_all(&0u32.to_le_bytes());
            }
        }
        let queued = device.as_mut().and_then(Pcm::playback_delay).unwrap_or(0);
        let played = sent.saturating_sub(queued) * rate as u64 / RATE as u64;
        let delay = received.saturating_sub(played).min(rate as u64 * 2) as u32;
        stream.write_all(&delay.to_le_bytes())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_full_scale_alignment() {
        let mut x = vec![];
        decode(&[0, 128, 255, 127], 16, &mut x);
        assert_eq!(x, [-1., 32767. / 32768.]);
        decode(&[0, 0, 128, 1, 0, 0, 255, 255, 255], 24, &mut x);
        assert_eq!(x, [-1., 1. / 8388608., -1. / 8388608.]);
        decode(&[0, 0, 0, 128, 0, 1, 0, 0], 32, &mut x);
        assert_eq!(x, [-1., 1. / 8388608.]);
    }
}
