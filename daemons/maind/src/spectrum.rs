//! Lightweight logarithmic filter bank on the first two speaker references.
//! Only band energies leave the capture thread. Never use mic or processed voice samples.

use std::f32::consts::TAU;

pub const BANDS: usize = 9;
pub type Levels = [f32; BANDS];

pub struct Analyzer {
    alpha: [f32; BANDS + 1],
    low: [[f32; BANDS + 1]; 2],
    power: Levels,
    window: usize,
    count: usize,
}

impl Analyzer {
    pub fn new(rate: u32) -> Self {
        let edges = [
            40., 80., 150., 280., 520., 970., 1800., 3400., 6400., 12000.,
        ];
        Self {
            alpha: edges.map(|hz| 1.0 - (-TAU * hz / rate as f32).exp()),
            low: Default::default(),
            power: Default::default(),
            window: (rate as usize / 25).max(1),
            count: 0,
        }
    }

    /// Interleaved references. Combine power, so opposite stereo phases don't cancel.
    pub fn push(&mut self, refs: &[f32], channels: usize) -> Option<Levels> {
        if channels == 0 {
            return None;
        }
        let mut result = None;
        for frame in refs.chunks_exact(channels) {
            for (&sample, low) in frame.iter().zip(&mut self.low) {
                for (v, &alpha) in low.iter_mut().zip(&self.alpha) {
                    *v += alpha * (sample - *v);
                }
                for (power, pair) in self.power.iter_mut().zip(low.windows(2)) {
                    let band = pair[1] - pair[0];
                    *power += band * band;
                }
            }
            self.count += 1;
            if self.count == self.window {
                let n = (self.window * channels.min(2)) as f32;
                result = Some(self.power.map(|p| (p / n).sqrt()));
                self.power.fill(0.);
                self.count = 0;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_frequencies_ignores_other_channels_and_accumulates_partial_windows() {
        let tone = |hz: f32| {
            let input: Vec<_> = (0..3840)
                .flat_map(|i| {
                    let x = (TAU * hz * i as f32 / 96000.).sin();
                    [x, -x, 1.]
                })
                .collect();
            let mut a = Analyzer::new(96000);
            assert!(a.push(&input[..9216], 3).is_none());
            a.push(&input[9216..], 3).unwrap()
        };
        let bass = tone(60.);
        let treble = tone(8000.);
        assert!(bass[0] > bass[8] * 10.);
        assert!(treble[8] > treble[0] * 10.);
        assert_eq!(tone(0.), [0.; BANDS]);
    }
}
