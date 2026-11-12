//! Capture → VQE chunks.

use serde::{Deserialize, Serialize};

/// Which captured channels are microphones and which are loudspeaker references, in the
/// order the engine expects them.
///
/// Default = stock `default` capture PCM on Orion (`mroute`, 13 channels) under the
/// **unverified** assumption that stock `audiod` uses the first 6 as `raw_mic_0..5` and the
/// next 7 as `raw_spk_0..6` (`micChannels: 6`, `spkChannels: 7` in `quasar.cfg`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMap {
    pub capture_channels: usize,
    pub mics: Vec<usize>,
    pub speakers: Vec<usize>,
}

impl Default for ChannelMap {
    fn default() -> Self {
        ChannelMap {
            capture_channels: 13,
            mics: (0..6).collect(),
            speakers: (6..13).collect(),
        }
    }
}

impl ChannelMap {
    pub fn validate(&self) -> Result<(), String> {
        let bad = self
            .mics
            .iter()
            .chain(&self.speakers)
            .find(|&&c| c >= self.capture_channels);
        if let Some(c) = bad {
            return Err(format!(
                "channel {c} out of {} captured",
                self.capture_channels
            ));
        }
        if self.mics.is_empty() {
            return Err("no microphone channels".into());
        }
        Ok(())
    }
}

pub struct Framer {
    map: ChannelMap,
    chunk: usize,
    mic: Vec<f32>,
    spk: Vec<f32>,
    filled: usize,
}

impl Framer {
    pub fn new(map: ChannelMap, chunk: usize) -> Result<Self, String> {
        map.validate()?;
        Ok(Framer {
            mic: vec![0.0; chunk * map.mics.len()],
            spk: vec![0.0; chunk * map.speakers.len()],
            map,
            chunk,
            filled: 0,
        })
    }

    pub fn map(&self) -> &ChannelMap {
        &self.map
    }

    fn push_frame(
        &mut self,
        frame: impl Fn(usize) -> f32,
        on_chunk: &mut impl FnMut(&[f32], &[f32]),
    ) {
        let (nm, ns) = (self.map.mics.len(), self.map.speakers.len());
        for (k, &c) in self.map.mics.iter().enumerate() {
            self.mic[self.filled * nm + k] = frame(c);
        }
        for (k, &c) in self.map.speakers.iter().enumerate() {
            self.spk[self.filled * ns + k] = frame(c);
        }
        self.filled += 1;
        if self.filled == self.chunk {
            self.filled = 0;
            on_chunk(&self.mic, &self.spk);
        }
    }

    /// Interleaved S16 capture data (any number of whole frames).
    pub fn push_s16(&mut self, data: &[i16], mut on_chunk: impl FnMut(&[f32], &[f32])) {
        for f in data.chunks_exact(self.map.capture_channels) {
            self.push_frame(|c| f[c] as f32 / 32768.0, &mut on_chunk);
        }
    }

    /// Interleaved float data.
    pub fn push_f32(&mut self, data: &[f32], mut on_chunk: impl FnMut(&[f32], &[f32])) {
        for f in data.chunks_exact(self.map.capture_channels) {
            self.push_frame(|c| f[c], &mut on_chunk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_chunks() {
        let map = ChannelMap {
            capture_channels: 3,
            mics: vec![2, 0],
            speakers: vec![1],
        };
        let mut fr = Framer::new(map, 2).unwrap();
        let data: Vec<f32> = vec![0.0, 0.1, 0.2, 1.0, 1.1, 1.2, 2.0, 2.1, 2.2];
        let mut got = Vec::new();
        fr.push_f32(&data, |m, s| got.push((m.to_vec(), s.to_vec())));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, vec![0.2, 0.0, 1.2, 1.0]);
        assert_eq!(got[0].1, vec![0.1, 1.1]);
    }

    #[test]
    fn rejects_bad_map() {
        assert!(Framer::new(
            ChannelMap {
                capture_channels: 2,
                mics: vec![2],
                speakers: vec![]
            },
            4
        )
        .is_err());
    }
}
