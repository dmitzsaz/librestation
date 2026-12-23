//! Seekable HTTP input (including M4A with its sample tables at EOF), a
//! bounded PCM queue and one speaker writer. A stalled NAS cannot block the
//! control loop, hold the speaker open on stop, or start a superseded song.

use super::{artwork, error, Event, File, Msg};
use crate::PlayState;
use ls_hal::alsa::{self, Direction, Pcm};
use std::io::{self, Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread;
use std::time::Duration;
use symphonia::core::common::Limit;
use symphonia::core::formats::{probe::Hint, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{Metadata, MetadataOptions, StandardVisualKey, Visual};
fn embedded(mut metadata: Metadata<'_>) -> Option<(&'static str, Box<[u8]>)> {
    let mut fallback = None;
    loop {
        let rev = metadata.current()?;
        let pictures = rev
            .media
            .visuals
            .iter()
            .chain(rev.per_track.iter().flat_map(|t| &t.metadata.visuals));
        for Visual { data, usage, .. } in pictures {
            if let Some(mime) = artwork::image_type(data) {
                if *usage == Some(StandardVisualKey::FrontCover) {
                    return Some((mime, data.clone()));
                }
                fallback.get_or_insert_with(|| (mime, data.clone()));
            }
        }
        if metadata.pop().is_none() {
            return fallback;
        }
    }
}

struct Source {
    http: ureq::Agent,
    file: File,
    pos: u64,
    body: Option<ureq::BodyReader<'static>>,
    etag: Option<ureq::http::HeaderValue>,
}

impl Source {
    fn open(&mut self) -> io::Result<()> {
        let mut req = self
            .http
            .get(&self.file.url)
            .header("Accept-Encoding", "identity");
        if self.pos > 0 {
            req = req.header("Range", format!("bytes={}-", self.pos));
            if let Some(tag) = &self.etag {
                req = req.header("If-Range", tag);
            }
        }
        let response = req.call().map_err(io::Error::other)?;
        let headers = response.headers();
        let size = self.file.size;
        if self.pos == 0 {
            if response.status() != 200 {
                return Err(io::Error::other(format!(
                    "Auvren audio: HTTP {}",
                    response.status()
                )));
            }
            self.etag = headers.get("etag").cloned();
        } else {
            let expected = format!("bytes {}-{}/{size}", self.pos, size - 1);
            if response.status() != 206
                || headers.get("content-range").is_none_or(|v| v != &expected)
            {
                return Err(io::Error::other(
                    "Auvren audio changed or invalid byte range",
                ));
            }
        }
        if headers
            .get("content-length")
            .is_some_and(|v| v != &(size - self.pos).to_string())
        {
            return Err(io::Error::other("Auvren audio size changed"));
        }
        self.body = Some(response.into_body().into_reader());
        Ok(())
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.file.size || buf.is_empty() {
            return Ok(0);
        }
        if self.body.is_none() {
            self.open()?;
        }
        let len = (self.file.size - self.pos).min(buf.len() as u64) as usize;
        let n = self.body.as_mut().unwrap().read(&mut buf[..len])?;
        if n == 0 {
            return Err(io::Error::other("truncated Auvren audio"));
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Source {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.file.size.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::other("invalid byte offset"))?;
        if self.pos != pos {
            self.pos = pos;
            self.body = None;
        }
        Ok(pos)
    }
}

impl MediaSource for Source {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.file.size)
    }
}

struct Block {
    // Symphonia aligns 24-bit input in the high bits of the full-scale i32.
    samples: Vec<i32>,
    rate: u32,
    channels: u32,
}

type Packet = Result<Block, String>;

fn decode(
    http: ureq::Agent,
    file: File,
    out: &SyncSender<Packet>,
    picture: impl FnOnce(&'static str, Box<[u8]>),
) -> Result<(), String> {
    let source = Source {
        http,
        file,
        pos: 0,
        body: None,
        etag: None,
    };
    let stream = MediaSourceStream::new(Box::new(source), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &Hint::new(),
            stream,
            Default::default(),
            MetadataOptions::default().limit_visual_bytes(Limit::Maximum(artwork::MAX_BYTES)),
        )
        .map_err(|e| e.to_string())?;
    if let Some((mime, bytes)) = embedded(format.metadata()) {
        picture(mime, bytes);
    }
    let track = format
        .default_track(TrackType::Audio)
        .ok_or("no audio track")?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or("unknown codec")?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &Default::default())
        .map_err(|e| e.to_string())?;
    let id = track.id;
    let mut decoded = false;
    while let Some(packet) = format.next_packet().map_err(|e| e.to_string())? {
        if packet.track_id != id {
            continue;
        }
        let audio = decoder.decode(&packet).map_err(|e| e.to_string())?;
        if audio.frames() == 0 {
            continue;
        }
        let channels = audio.spec().channels().count() as u32;
        let rate = audio.spec().rate();
        if !(1..=8).contains(&channels) || !(8000..=384000).contains(&rate) {
            return Err("unsupported channel count or sample rate".into());
        }
        let mut samples = vec![0i32; audio.samples_interleaved()];
        audio.copy_to_slice_interleaved(&mut samples);
        if out
            .send(Ok(Block {
                samples,
                rate,
                channels,
            }))
            .is_err()
        {
            return Ok(());
        }
        decoded = true;
    }
    if !decoded {
        return Err("no audio samples".into());
    }
    Ok(())
}

pub(super) struct Start {
    pub rid: u64,
    pub file: File,
    pub controls: Receiver<String>,
}

const POLL: Duration = Duration::from_millis(20);

enum Output {
    Wide(Pcm<i32>),
    Narrow(Pcm, Vec<i16>),
}

impl Output {
    fn open(name: &str, block: &Block) -> Result<Self, String> {
        alsa::clear_stale_dmix(1024);
        match Pcm::open_playback_i32(name, block.channels, block.rate, 100_000) {
            Ok(pcm) => Ok(Self::Wide(pcm)),
            Err(wide) => {
                // A fixed-format device without a plug may only accept S16_LE.
                let pcm = Pcm::open(
                    name,
                    Direction::Playback,
                    block.channels,
                    block.rate,
                    100_000,
                )
                .map_err(|narrow| format!("S32_LE: {wide}, S16_LE: {narrow}"))?;
                log::warn!("Auvren using S16_LE on {name}: {wide}");
                Ok(Self::Narrow(pcm, Vec::new()))
            }
        }
    }

    fn matches(&self, block: &Block) -> bool {
        let format = match self {
            Self::Wide(p) => (p.channels(), p.rate),
            Self::Narrow(p, _) => (p.channels(), p.rate),
        };
        format == (block.channels, block.rate)
    }

    fn write(&mut self, samples: &[i32]) -> Result<usize, String> {
        match self {
            Self::Wide(pcm) => pcm.write(samples),
            Self::Narrow(pcm, buf) => {
                buf.clear();
                buf.extend(samples.iter().map(|s| (s >> 16) as i16));
                pcm.write(buf)
            }
        }
    }

    fn drain(&mut self) -> Result<(), String> {
        match self {
            Self::Wide(p) => p.drain(),
            Self::Narrow(p, _) => p.drain(),
        }
    }
}

fn play(
    start: Start,
    blocks: Receiver<Packet>,
    pcm: Option<&str>,
    tx: &Sender<Msg>,
) -> Result<(), String> {
    let mut output: Option<Output> = None;
    let mut paused = false;
    let mut position = Duration::ZERO;
    let mut reported = None;
    let mut current: Option<Block> = None;
    let mut offset = 0;
    let mut stalls = 0;
    let report = |state, pos: Duration| {
        let _ = tx.send(Msg::Auvren(Event::Progress(
            start.rid,
            state,
            pos.as_millis() as u64,
        )));
    };
    loop {
        // Dropping the control sender (stop, replacement or shutdown) also
        // drops the block receiver, releasing a decoder blocked on a full FIFO.
        match start.controls.try_recv() {
            Err(TryRecvError::Disconnected) => return Ok(()),
            Ok(cmd) if cmd == "pause" => {
                output = None;
                paused = true;
                report(PlayState::Paused, position);
            }
            Ok(cmd) if cmd == "play" => {
                paused = false;
                reported = None;
            }
            _ => {}
        }
        if paused {
            thread::sleep(POLL);
            continue;
        }
        if current.is_none() {
            match blocks.recv_timeout(POLL) {
                Ok(block) => {
                    current = Some(block?);
                    offset = 0;
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    if let Some(mut out) = output {
                        out.drain()?;
                    }
                    report(PlayState::Stopped, position);
                    return Ok(());
                }
            }
        }
        let block = current.as_ref().unwrap();
        let channels = block.channels as usize;
        let count = (block.rate / 50) as usize * channels;
        let end = (offset + count).min(block.samples.len());
        let frames = if let Some(name) = pcm {
            if output.as_ref().is_none_or(|o| !o.matches(block)) {
                if let Some(mut out) = output.take() {
                    out.drain()?;
                }
                output = Some(Output::open(name, block)?);
            }
            output
                .as_mut()
                .unwrap()
                .write(&block.samples[offset..end])?
        } else {
            (end - offset) / channels
        };
        if frames == 0 {
            stalls += 1;
            if stalls > 50 {
                return Err("ALSA accepts no samples".into());
            }
            continue;
        }
        stalls = 0;
        if reported.is_none_or(|t| position >= t + Duration::from_secs(1)) {
            report(PlayState::Playing, position);
            reported = Some(position);
        }
        let elapsed = Duration::from_secs_f64(frames as f64 / block.rate as f64);
        if pcm.is_none() {
            thread::sleep(elapsed);
        }
        position += elapsed;
        offset += frames * channels;
        if offset == block.samples.len() {
            current = None;
        }
    }
}

pub(super) fn spawn(
    http: ureq::Agent,
    pcm: Option<String>,
    artwork_ip: IpAddr,
    tx: Sender<Msg>,
) -> (Sender<Start>, thread::JoinHandle<()>) {
    let (jobs, queue) = mpsc::channel::<Start>();
    let (decode_tx, decode_rx) = mpsc::channel::<(u64, File, SyncSender<Packet>)>();
    let events = tx.clone();
    thread::spawn(move || {
        for (rid, file, out) in decode_rx {
            let picture = |mime, bytes| match artwork::Artwork::publish(artwork_ip, mime, bytes) {
                Ok(art) => {
                    let _ = events.send(Msg::Auvren(Event::Artwork(rid, art)));
                }
                Err(e) => log::warn!("Auvren artwork: {e}"),
            };
            if let Err(e) = decode(http.clone(), file, &out, picture) {
                let _ = out.send(Err(e));
            }
        }
    });
    let writer = thread::spawn(move || {
        for start in queue {
            let rid = start.rid;
            let (out, blocks) = mpsc::sync_channel(24);
            if decode_tx.send((rid, start.file.clone(), out)).is_err() {
                break;
            }
            if let Err(e) = play(start, blocks, pcm.as_deref(), &tx) {
                let _ = tx.send(Msg::Auvren(Event::Failed(rid, error("unavailable", e))));
            }
        }
    });
    (jobs, writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn decode_preserves_signed_24_bit_wav_low_bytes() {
        let values = [-8_388_608_i32, 8_388_607, -1, 1, 0x123456, -0x123456];
        let mut wav = b"RIFF\x36\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
        wav.extend(48000_u32.to_le_bytes());
        wav.extend((48000_u32 * 6).to_le_bytes());
        wav.extend(b"\x06\0\x18\0data\x12\0\0\0");
        for value in values {
            wav.extend(&value.to_le_bytes()[..3]);
        }
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let file = File {
            url: format!("http://{}/song.wav", server.local_addr().unwrap()),
            size: wav.len() as u64,
        };
        let worker = thread::spawn(move || {
            let (mut client, _) = server.accept().unwrap();
            for line in BufReader::new(&client).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                client,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                wav.len()
            )
            .unwrap();
            client.write_all(&wav).unwrap();
        });
        let (tx, rx) = mpsc::sync_channel(4);
        decode(
            ureq::Agent::config_builder().proxy(None).build().into(),
            file,
            &tx,
            |_, _| {},
        )
        .unwrap();
        drop(tx);
        let samples: Vec<_> = rx.into_iter().flat_map(|b| b.unwrap().samples).collect();
        assert_eq!(samples, values.map(|s| s << 8));
        worker.join().unwrap();
    }

    #[test]
    fn seek_uses_the_file_etag_and_rejects_a_changed_version() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut source = Source {
            http: ureq::Agent::config_builder().proxy(None).build().into(),
            file: File {
                url: format!("http://{}/v1/files/song.m4a", server.local_addr().unwrap()),
                size: 6,
            },
            pos: 0,
            body: None,
            etag: None,
        };
        let worker = thread::spawn(move || {
            for offset in [0, 4, 1] {
                let (mut client, _) = server.accept().unwrap();
                let headers = BufReader::new(&client)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase();
                if offset > 0 {
                    assert!(headers.contains("if-range: \"file-1\""));
                    assert!(headers.contains(&format!("range: bytes={offset}-")));
                }
                let response = match offset {
                    0 => "200 OK\r\nETag: \"file-1\"\r\nContent-Length: 6\r\n\r\nabcdef",
                    4 => "206 Partial Content\r\nContent-Range: bytes 4-5/6\r\nContent-Length: 2\r\n\r\nef",
                    _ => "200 OK\r\nETag: \"file-2\"\r\nContent-Length: 6\r\n\r\nxyzxyz",
                };
                write!(client, "HTTP/1.1 {response}").unwrap();
            }
        });
        let mut buf = [0; 2];
        source.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ab");
        source.seek(SeekFrom::End(-2)).unwrap();
        source.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ef");
        source.seek(SeekFrom::Start(1)).unwrap();
        assert!(source.read_exact(&mut buf).is_err());
        worker.join().unwrap();
    }
}
