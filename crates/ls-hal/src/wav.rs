//! Minimal RIFF/WAVE PCM reader/writer (16-bit integer and 32-bit float, any channel count),
//! enough for multichannel test recordings of the voice front-end.

use std::io::{self, Read, Seek, SeekFrom, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    S16,
    F32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavSpec {
    pub channels: u16,
    pub rate: u32,
    pub format: SampleFormat,
}

/// Whole-file reader into interleaved f32 in [-1, 1].
pub struct WavData {
    pub spec: WavSpec,
    pub samples: Vec<f32>,
}

impl WavData {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.spec.channels as usize
    }
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub fn read(mut r: impl Read) -> io::Result<WavData> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let mut hdr = [0u8; 12];
    r.read_exact(&mut hdr)?;
    if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return Err(bad("not a RIFF/WAVE file"));
    }
    let mut spec = None;
    loop {
        let mut ch = [0u8; 8];
        r.read_exact(&mut ch)?;
        let len = u32le(&ch[4..8]) as usize;
        let mut body = vec![0u8; len + (len & 1)];
        r.read_exact(&mut body)?;
        body.truncate(len);
        match &ch[0..4] {
            b"fmt " => {
                if body.len() < 16 {
                    return Err(bad("short fmt chunk"));
                }
                let mut tag = u16le(&body[0..2]);
                if tag == 0xFFFE && body.len() >= 26 {
                    tag = u16le(&body[24..26]); // WAVE_FORMAT_EXTENSIBLE sub-format
                }
                let bits = u16le(&body[14..16]);
                let format = match (tag, bits) {
                    (1, 16) => SampleFormat::S16,
                    (3, 32) => SampleFormat::F32,
                    _ => return Err(bad(&format!("unsupported format tag {tag} / {bits} bits"))),
                };
                spec = Some(WavSpec {
                    channels: u16le(&body[2..4]),
                    rate: u32le(&body[4..8]),
                    format,
                });
            }
            b"data" => {
                let spec = spec.ok_or_else(|| bad("data before fmt"))?;
                let samples = match spec.format {
                    SampleFormat::S16 => body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
                        .collect(),
                    SampleFormat::F32 => body
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect(),
                };
                return Ok(WavData { spec, samples });
            }
            _ => {}
        }
    }
}

pub fn read_file(path: impl AsRef<std::path::Path>) -> io::Result<WavData> {
    read(io::BufReader::new(std::fs::File::open(path)?))
}

/// Streaming writer; the header is patched on `finish`.
pub struct WavWriter<W: Write + Seek> {
    w: W,
    spec: WavSpec,
    data_bytes: u64,
}

impl<W: Write + Seek> WavWriter<W> {
    pub fn new(mut w: W, spec: WavSpec) -> io::Result<Self> {
        w.write_all(&[0u8; 44])?;
        Ok(WavWriter {
            w,
            spec,
            data_bytes: 0,
        })
    }

    /// Interleaved samples in [-1, 1]; clipped.
    pub fn write_f32(&mut self, samples: &[f32]) -> io::Result<()> {
        let mut buf = Vec::with_capacity(samples.len() * 4);
        for &s in samples {
            match self.spec.format {
                SampleFormat::S16 => buf.extend_from_slice(&f32_to_s16(s).to_le_bytes()),
                SampleFormat::F32 => buf.extend_from_slice(&s.to_le_bytes()),
            }
        }
        self.data_bytes += buf.len() as u64;
        self.w.write_all(&buf)
    }

    pub fn write_s16(&mut self, samples: &[i16]) -> io::Result<()> {
        assert_eq!(self.spec.format, SampleFormat::S16);
        let buf: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.data_bytes += buf.len() as u64;
        self.w.write_all(&buf)
    }

    pub fn finish(mut self) -> io::Result<W> {
        let (tag, bits) = match self.spec.format {
            SampleFormat::S16 => (1u16, 16u16),
            SampleFormat::F32 => (3, 32),
        };
        let block = self.spec.channels * bits / 8;
        let data = self.data_bytes.min(u32::MAX as u64 - 36) as u32;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + data).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&tag.to_le_bytes());
        h.extend_from_slice(&self.spec.channels.to_le_bytes());
        h.extend_from_slice(&self.spec.rate.to_le_bytes());
        h.extend_from_slice(&(self.spec.rate * block as u32).to_le_bytes());
        h.extend_from_slice(&block.to_le_bytes());
        h.extend_from_slice(&bits.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data.to_le_bytes());
        self.w.seek(SeekFrom::Start(0))?;
        self.w.write_all(&h)?;
        self.w.seek(SeekFrom::End(0))?;
        self.w.flush()?;
        Ok(self.w)
    }
}

pub fn create(
    path: impl AsRef<std::path::Path>,
    spec: WavSpec,
) -> io::Result<WavWriter<io::BufWriter<std::fs::File>>> {
    WavWriter::new(io::BufWriter::new(std::fs::File::create(path)?), spec)
}

/// Round-to-nearest with clipping.
pub fn f32_to_s16(s: f32) -> i16 {
    (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_s16_multichannel() {
        let spec = WavSpec {
            channels: 13,
            rate: 96000,
            format: SampleFormat::S16,
        };
        let mut w = WavWriter::new(io::Cursor::new(Vec::new()), spec).unwrap();
        let samples: Vec<f32> = (0..13 * 10).map(|i| (i as f32 / 200.0) - 0.3).collect();
        w.write_f32(&samples).unwrap();
        let bytes = w.finish().unwrap().into_inner();
        let d = read(io::Cursor::new(bytes)).unwrap();
        assert_eq!(d.spec, spec);
        assert_eq!(d.frames(), 10);
        for (a, b) in d.samples.iter().zip(&samples) {
            assert!((a - b).abs() < 1.0 / 16384.0);
        }
    }
}
