//! Optional live-only voice.sock protocol. Request {"vqe":1,"history_ms":0}.
//! A "vqe1" reply switches to blocks: LE u16 frame count, u16 flags, one
//! plane of S16LE Omni, then an optional equal-length plane of BNR. No raw
//! microphone or speaker signal is carried. Older peers keep mono S16LE.

use std::io::{self, Read};

const BNR: u16 = 1;
const PLAYBACK: u16 = 2;
const MUTED: u16 = 4;
const MAX_FRAMES: usize = 4096;

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Block {
    pub omni: Vec<i16>,
    pub bnr: Vec<i16>,
    pub playback: bool,
    pub muted: bool,
}

impl Block {
    pub fn mono(omni: Vec<i16>) -> Self {
        Self {
            omni,
            ..Self::default()
        }
    }

    pub fn encode(omni: &[i16], bnr: &[i16], playback: bool, muted: bool) -> Vec<u8> {
        let dual = bnr.len() == omni.len() && !muted;
        let mut flags = if dual { BNR } else { 0 };
        if muted {
            flags |= MUTED;
        } else if playback {
            flags |= PLAYBACK;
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
        if !(1..=MAX_FRAMES).contains(&n) || flags & !(BNR | PLAYBACK | MUTED) != 0 {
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn planes_stay_aligned_across_mute_and_missing_bnr() {
        let mut wire = Block::encode(&[1, 2], &[-3, -4], true, false);
        wire.extend(Block::encode(&[1, 2], &[3, 4], true, true));
        wire.extend(Block::encode(&[5], &[], false, false));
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
}
