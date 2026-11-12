//! tidal-connect-ng "speaker controller" protocol (docs/research/tidal-spkcon.md):
//! Unix stream socket served by the receiver; frames `FF 02 | u16 BE length | JSON | FF 03`.

pub const MAX_PAYLOAD: usize = 0xFFFF;

pub fn encode(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > MAX_PAYLOAD {
        return None;
    }
    let mut f = Vec::with_capacity(payload.len() + 6);
    f.extend_from_slice(&[0xFF, 0x02]);
    f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    f.extend_from_slice(payload);
    f.extend_from_slice(&[0xFF, 0x03]);
    Some(f)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Start1,
    Start2,
    Len1,
    Len2,
    Payload,
    End1,
    End2,
}

/// Incremental decoder with resynchronisation, mirroring the receiver's own decoder.
pub struct Decoder {
    st: St,
    len: usize,
    buf: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            st: St::Start1,
            len: 0,
            buf: Vec::new(),
        }
    }
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8], mut on_frame: impl FnMut(Vec<u8>)) {
        for &b in bytes {
            self.st = match self.st {
                St::Start1 => {
                    if b == 0xFF {
                        St::Start2
                    } else {
                        St::Start1
                    }
                }
                St::Start2 => match b {
                    0x02 => St::Len1,
                    0xFF => St::Start2,
                    _ => St::Start1,
                },
                St::Len1 => {
                    self.len = (b as usize) << 8;
                    St::Len2
                }
                St::Len2 => {
                    self.len |= b as usize;
                    self.buf.clear();
                    if self.len == 0 {
                        St::End1
                    } else {
                        St::Payload
                    }
                }
                St::Payload => {
                    self.buf.push(b);
                    if self.buf.len() >= self.len {
                        St::End1
                    } else {
                        St::Payload
                    }
                }
                St::End1 => {
                    if b == 0xFF {
                        St::End2
                    } else {
                        log::warn!("spkcon: bad end marker");
                        St::Start1
                    }
                }
                St::End2 => {
                    if b == 0x03 {
                        on_frame(std::mem::take(&mut self.buf));
                        St::Start1
                    } else if b == 0xFF {
                        St::Start2
                    } else {
                        St::Start1
                    }
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_split_and_garbage() {
        let a = encode(br#"{"command":"play"}"#).unwrap();
        let b = encode(b"").unwrap();
        let mut stream = vec![0x00, 0x13];
        stream.extend(&a);
        stream.extend(&b);
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for chunk in stream.chunks(3) {
            d.feed(chunk, |f| got.push(f));
        }
        assert_eq!(got, vec![br#"{"command":"play"}"#.to_vec(), vec![]]);
        assert_eq!(&a[..4], &[0xFF, 0x02, 0x00, 18]);
    }
}
