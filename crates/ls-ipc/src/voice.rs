//! Optional live-only voice.sock protocol. Request {"vqe":1,"history_ms":0}.
//! A "vqe1" reply switches to blocks: LE u16 frame count, u16 flags, one
//! plane of S16LE Omni, then an optional equal-length plane of BNR. No raw
//! microphone or speaker signal is carried. Clients requesting "wake":true
//! also get the selected detector and its confirmed hits in the flags.

use serde::{Deserialize, Serialize};
use std::io::{self, Read};

const BNR: u16 = 1;
const PLAYBACK: u16 = 2;
const MUTED: u16 = 4;
const WORD: u16 = 3 << 3;
const CONFIRMED: u16 = 1 << 5;
const MAX_FRAMES: usize = 4096;

/// Custom keeps the configured microWakeWord model(s) in llmd.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u16)]
pub enum WakeWord {
    #[default]
    Custom = 0,
    Alisa = 1,
    Yasmina = 2,
    Yandex = 3,
}

impl WakeWord {
    pub fn id(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Alisa => "alisa",
            Self::Yasmina => "yasmina",
            Self::Yandex => "yandex",
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct Wake {
    pub word: WakeWord,
    pub confirmed: bool,
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Block {
    pub omni: Vec<i16>,
    pub bnr: Vec<i16>,
    pub playback: bool,
    pub muted: bool,
    pub wake: Wake,
}

impl Block {
    pub fn mono(omni: Vec<i16>) -> Self {
        Self {
            omni,
            ..Self::default()
        }
    }

    pub fn encode(omni: &[i16], bnr: &[i16], playback: bool, muted: bool, wake: Wake) -> Vec<u8> {
        let dual = bnr.len() == omni.len() && !muted;
        let mut flags = if dual { BNR } else { 0 };
        if muted {
            flags |= MUTED;
        } else if playback {
            flags |= PLAYBACK;
        }
        flags |= (wake.word as u16) << 3;
        if wake.confirmed && !muted && wake.word != WakeWord::Custom {
            flags |= CONFIRMED;
        }
        let mut bytes = Vec::with_capacity(4 + omni.len() * if dual { 4 } else { 2 });
        bytes.extend((omni.len() as u16).to_le_bytes());
        bytes.extend(flags.to_le_bytes());
        if muted {
            bytes.resize(4 + 2 * omni.len(), 0);
        } else {
            bytes.extend(omni.iter().flat_map(|x| x.to_le_bytes()));
            if dual {
                bytes.extend(bnr.iter().flat_map(|x| x.to_le_bytes()));
            }
        }
        bytes
    }

    pub fn read(r: &mut impl Read, framed: bool) -> io::Result<Self> {
        let (n, flags) = if framed {
            let mut h = [0; 4];
            r.read_exact(&mut h)?;
            (
                u16::from_le_bytes([h[0], h[1]]) as usize,
                u16::from_le_bytes([h[2], h[3]]),
            )
        } else {
            (320, 0) // 20 ms of legacy mono
        };
        if !(1..=MAX_FRAMES).contains(&n)
            || flags & !(BNR | PLAYBACK | MUTED | WORD | CONFIRMED) != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid voice block",
            ));
        }
        let mut buf = vec![0; n * 2];
        let mut plane = || -> io::Result<Vec<i16>> {
            r.read_exact(&mut buf)?;
            Ok(buf
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| i16::from_le_bytes(b))
                .collect())
        };
        Ok(Self {
            omni: plane()?,
            bnr: if flags & BNR != 0 {
                plane()?
            } else {
                Vec::new()
            },
            playback: flags & PLAYBACK != 0,
            muted: flags & MUTED != 0,
            wake: Wake {
                word: match (flags & WORD) >> 3 {
                    1 => WakeWord::Alisa,
                    2 => WakeWord::Yasmina,
                    3 => WakeWord::Yandex,
                    _ => WakeWord::Custom,
                },
                confirmed: flags & (MUTED | CONFIRMED) == CONFIRMED && flags & WORD != 0,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn planes_stay_aligned_across_mute_and_missing_bnr() {
        let mut wire = Block::encode(&[1, 2], &[-3, -4], true, false, Wake::default());
        wire.extend(Block::encode(&[1, 2], &[3, 4], true, true, Wake::default()));
        wire.extend(Block::encode(&[5], &[], false, false, Wake::default()));
        let mut r = wire.as_slice();
        let b = Block::read(&mut r, true).unwrap();
        assert_eq!(
            (b.omni, b.bnr, b.playback),
            (vec![1, 2], vec![-3, -4], true)
        );
        let m = Block::read(&mut r, true).unwrap();
        assert_eq!(
            m,
            Block {
                muted: true,
                ..Block::mono(vec![0, 0])
            }
        );
        assert_eq!(Block::read(&mut r, true).unwrap(), Block::mono(vec![5]));
        assert!(r.is_empty());
        assert!(Block::read(&mut &[1, 0, 1, 0, 1, 0][..], true).is_err());
        assert_eq!(
            Block::read(&mut &[0; 640][..], false).unwrap(),
            Block::mono(vec![0; 320])
        );
    }

    #[test]
    fn mute_preserves_selection_but_never_carries_a_confirmation() {
        for word in [WakeWord::Alisa, WakeWord::Yasmina, WakeWord::Yandex] {
            let wake = Wake {
                word,
                confirmed: true,
            };
            for muted in [false, true] {
                let bytes = Block::encode(&[7], &[8], false, muted, wake);
                let b = Block::read(&mut bytes.as_slice(), true).unwrap();
                assert_eq!(
                    b.wake,
                    Wake {
                        word,
                        confirmed: !muted
                    }
                );
            }
        }
    }
}
