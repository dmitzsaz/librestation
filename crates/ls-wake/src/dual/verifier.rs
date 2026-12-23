//! Optional word classifier for ambiguous wake attempts across speakers.
//! Reuse Omni (BNR during playback) and run the network only on candidates.
use crate::frontend::CHANNELS;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::Path;

const FRAMES: usize = 80;
const POOL: usize = 5;
const STEPS: usize = FRAMES / POOL;
const INPUT: usize = STEPS * CHANNELS;

#[derive(Deserialize)]
struct Network {
    version: u8,
    model_sha256: [u8; 32],
    #[serde(flatten)]
    word: Classifier,
    // Optional classifier trained with overlapping voices. It uses exactly
    // the same features, with separate weights and confidence thresholds.
    overlap: Option<Classifier>,
}

#[derive(Deserialize)]
struct Classifier {
    // Row-major input -> ReLU -> scalar logit.
    weights: Vec<f32>,
    bias: Vec<f32>,
    output: Vec<f32>,
    offset: f32,
}

impl Network {
    fn validate(&self, model: &[u8]) -> Result<(), String> {
        if self.version != 1 || self.model_sha256 != <[u8; 32]>::from(Sha256::digest(model)) {
            return Err("unsupported verifier version or different TFLite model".into());
        }
        self.word.validate()?;
        if let Some(other) = &self.overlap {
            other.validate()?;
        }
        Ok(())
    }
}

impl Classifier {
    fn validate(&self) -> Result<(), String> {
        let hidden = self.bias.len();
        if !(1..=128).contains(&hidden)
            || self.output.len() != hidden
            || self.weights.len() != hidden * INPUT
            || !self
                .weights
                .iter()
                .chain(&self.bias)
                .chain(&self.output)
                .chain([&self.offset])
                .all(|x| x.is_finite())
        {
            return Err("invalid verifier dimensions or weights".into());
        }
        Ok(())
    }

    fn logit(&self, x: &[f32; INPUT]) -> f32 {
        let mut y = self.offset;
        for ((w, b), v) in self.weights.chunks(INPUT).zip(&self.bias).zip(&self.output) {
            let dot = w.iter().zip(x).map(|(a, b)| a * b).sum::<f32>();
            y += (dot + b).max(0.) * v;
        }
        y
    }
}

pub(super) struct Verifier {
    net: Network,
    frames: VecDeque<[f32; CHANNELS]>,
}

impl Verifier {
    pub fn load(manifest: &Path, model: &[u8]) -> Result<Option<Self>, String> {
        let path = manifest.with_extension("verify.json");
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let net: Network = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        net.validate(model)?;
        Ok(Some(Self {
            net,
            frames: VecDeque::with_capacity(FRAMES),
        }))
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    pub fn push(&mut self, frame: &[f32; CHANNELS]) {
        if self.frames.len() == FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(*frame);
    }

    pub fn score(&self) -> Option<f32> {
        self.classify(&self.net.word)
    }

    pub fn has_overlap(&self) -> bool {
        self.net.overlap.is_some()
    }

    pub fn overlap_score(&self) -> Option<f32> {
        self.classify(self.net.overlap.as_ref()?)
    }

    fn classify(&self, classifier: &Classifier) -> Option<f32> {
        if self.frames.len() < FRAMES {
            return None;
        }
        // Pool 5 x 10 ms, subtract each row's mean and then each band's
        // temporal mean. L2 normalization cancels the constant pool factor.
        let mut x = [0.; INPUT];
        let mut means = [0.; CHANNELS];
        let mut frames = self.frames.iter();
        for row in x.chunks_mut(CHANNELS) {
            for frame in frames.by_ref().take(POOL) {
                for (value, f) in row.iter_mut().zip(frame) {
                    *value += f;
                }
            }
            let mean = row.iter().sum::<f32>() / CHANNELS as f32;
            for (value, m) in row.iter_mut().zip(&mut means) {
                *value -= mean;
                *m += *value / STEPS as f32;
            }
        }
        for (value, m) in x.iter_mut().zip(means.iter().cycle()) {
            *value -= m;
        }
        let norm = x.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm <= 1e-5 || !norm.is_finite() {
            return None;
        }
        for value in &mut x {
            *value /= norm;
        }
        let score = classifier.logit(&x);
        score.is_finite().then_some(score)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub() -> Network {
        let mut weights = vec![0.; INPUT];
        weights[0] = 1.;
        Network {
            version: 1,
            model_sha256: Sha256::digest(b"test model").into(),
            word: Classifier {
                weights,
                bias: vec![0.],
                output: vec![2.],
                offset: -0.5,
            },
            overlap: None,
        }
    }

    #[test]
    fn version_dimensions_model_and_finite_values_must_match() {
        let mut net = stub();
        assert!(net.validate(b"test model").is_ok());
        assert!(net.validate(b"other model").is_err());
        net.version += 1;
        assert!(net.validate(b"test model").is_err());
        net = stub();
        net.word.weights.pop();
        assert!(net.validate(b"test model").is_err());
        net = stub();
        net.word.output[0] = f32::NAN;
        assert!(net.validate(b"test model").is_err());
        net = stub();
        net.overlap = Some(stub().word);
        net.overlap.as_mut().unwrap().bias.clear();
        assert!(net.validate(b"test model").is_err());
    }

    #[test]
    fn rolling_window_centers_both_axes_and_normalizes_gain() {
        let mut v = Verifier {
            net: stub(),
            frames: VecDeque::new(),
        };
        for gain in [1., 15.] {
            for i in 0..FRAMES {
                // Add a time-dependent floor, fixed band offsets, and a
                // single 50 ms burst. Only the burst should survive.
                let mut frame = std::array::from_fn(|j| i as f32 + 3. * j as f32);
                if i < POOL {
                    frame[0] += gain;
                }
                v.push(&frame);
            }
            let expected = 2. * (15.0_f32 / 16. * 39. / 40.).sqrt() - 0.5;
            assert!((v.score().unwrap() - expected).abs() < 1e-4);
        }
        v.clear();
        let mut pulse = [0.; CHANNELS];
        pulse[0] = 10.;
        v.push(&pulse);
        for _ in 0..FRAMES - 2 {
            v.push(&[0.; CHANNELS]);
        }
        assert_eq!(v.score(), None);
        v.push(&[0.; CHANNELS]);
        assert!(v.score().is_some());
        v.push(&[0.; CHANNELS]);
        assert_eq!(v.score(), None);
    }
}
