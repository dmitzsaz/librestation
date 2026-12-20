//! Wake word detection with microWakeWord models (github.com/kahrendt/microWakeWord): the
//! TFLite Micro audio frontend (40 log-mel channels every 10 ms, vendored C) feeding a streaming
//! int8 TFLite model, run by a small interpreter of our own (`tflite.rs`). A model comes as
//! `<name>.tflite` plus its v2 manifest `<name>.json` (`probability_cutoff`,
//! `sliding_window_size`), as published for ESPHome / pymicro-wakeword.

pub mod dual;
mod frontend;
mod tflite;

use std::collections::VecDeque;
use std::path::Path;

pub use frontend::Frontend;

#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    pub word: String,
    /// Mean probability over the sliding window.
    pub probability: f32,
}

#[derive(serde::Deserialize)]
struct Manifest {
    wake_word: String,
    model: String,
    micro: Micro,
}

#[derive(serde::Deserialize)]
struct Micro {
    probability_cutoff: f32,
    sliding_window_size: usize,
}

pub struct MicroWakeWord {
    pub word: String,
    pub cutoff: f32,
    window: usize,
    model: tflite::Interpreter,
    frontend: Frontend,
    stride: usize,
    features: Vec<[f32; frontend::CHANNELS]>,
    probs: VecDeque<f32>,
    /// Frames still to skip after a detection (the stream state still holds the word).
    quiet: usize,
    refractory_frames: usize,
    /// Highest windowed probability since the last `take_peak` (near-miss diagnostics).
    peak: f32,
}

impl MicroWakeWord {
    /// Loads `<name>.json` (and the model it names, next to it).
    pub fn load(manifest: &Path) -> Result<MicroWakeWord, String> {
        let text = std::fs::read_to_string(manifest)
            .map_err(|e| format!("{}: {e}", manifest.display()))?;
        let m: Manifest =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", manifest.display()))?;
        let path = manifest.parent().unwrap_or(Path::new(".")).join(&m.model);
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let model =
            tflite::Interpreter::load(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let shape = model.input_shape().to_vec();
        if shape.len() != 3 || shape[2] != frontend::CHANNELS {
            return Err(format!(
                "{}: unexpected input shape {shape:?}",
                path.display()
            ));
        }
        Ok(MicroWakeWord {
            word: m.wake_word,
            cutoff: m.micro.probability_cutoff,
            window: m.micro.sliding_window_size.max(1),
            model,
            frontend: Frontend::new(),
            stride: shape[1],
            features: Vec::new(),
            probs: VecDeque::new(),
            quiet: 0,
            refractory_frames: 200, // 2 s
            peak: 0.0,
        })
    }

    /// Highest windowed probability since the previous call.
    pub fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }

    pub fn set_refractory_ms(&mut self, ms: u64) {
        self.refractory_frames = (ms / 10) as usize;
    }

    /// Back to the start of a stream.
    pub fn reset(&mut self) -> Result<(), String> {
        self.frontend.reset();
        self.model.reset()?;
        self.features.clear();
        self.probs.clear();
        self.quiet = 0;
        self.peak = 0.0;
        Ok(())
    }

    /// Feeds 16 kHz mono audio; returns a detection if the word was heard.
    pub fn feed(&mut self, pcm: &[i16]) -> Result<Option<Detection>, String> {
        let mut frames = Vec::new();
        self.frontend.feed(pcm, |f| frames.push(*f));
        let mut hit = None;
        for f in frames {
            if let Some(p) = self.frame(f)? {
                if self.quiet > 0 {
                    continue;
                }
                if p > self.cutoff {
                    self.quiet = self.refractory_frames;
                    hit = Some(Detection {
                        word: self.word.clone(),
                        probability: p,
                    });
                }
            }
        }
        Ok(hit)
    }

    /// One feature frame; returns the windowed probability when the model ran.
    fn frame(&mut self, f: [f32; frontend::CHANNELS]) -> Result<Option<f32>, String> {
        self.quiet = self.quiet.saturating_sub(1);
        self.features.push(f);
        if self.features.len() < self.stride {
            return Ok(None);
        }
        let q = self.model.input_quant().clone();
        let (scale, zero) = (
            q.scale.first().copied().unwrap_or(1.0),
            q.zero.first().copied().unwrap_or(0) as f32,
        );
        // As pymicro-wakeword: round half to even, then cast to int8 (wrapping).
        let input: Vec<i8> = self
            .features
            .iter()
            .flatten()
            .map(|&v| (v / scale + zero).round_ties_even() as i32 as i8)
            .collect();
        self.features.clear();
        let out = self.model.invoke(&input)?;
        self.probs.push_back(out.first().copied().unwrap_or(0.0));
        while self.probs.len() > self.window {
            self.probs.pop_front();
        }
        if self.probs.len() < self.window {
            return Ok(Some(0.0));
        }
        let p = self.probs.iter().sum::<f32>() / self.probs.len() as f32;
        self.peak = self.peak.max(p);
        Ok(Some(p))
    }

    /// Windowed probability after every inference (one per `stride` feature frames, i.e. every
    /// 30 ms for the usual models) over a stream — threshold tuning in one pass.
    pub fn probabilities(&mut self, pcm: &[i16]) -> Result<Vec<f32>, String> {
        let mut frames = Vec::new();
        self.frontend.feed(pcm, |f| frames.push(*f));
        let mut out = Vec::new();
        for f in frames {
            if let Some(p) = self.frame(f)? {
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Milliseconds between two inferences (`probabilities` entries).
    pub fn inference_ms(&self) -> u64 {
        self.stride as u64 * 10
    }

    /// Highest windowed probability over a clip (tests, threshold tuning).
    pub fn max_probability(&mut self, pcm: &[i16]) -> Result<f32, String> {
        let mut frames = Vec::new();
        self.frontend.feed(pcm, |f| frames.push(*f));
        let mut best = 0.0f32;
        for f in frames {
            if let Some(p) = self.frame(f)? {
                best = best.max(p);
            }
        }
        Ok(best)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `MWW_DIR` with a model manifest (`MWW_MODEL`, default irina.json) and clips
    /// `p1.wav` (the word), `n1.wav` (other speech); scores from pymicro-wakeword in
    /// `MWW_EXPECT` as "p1,n1" (e.g. "0.9961,0.0398").
    #[test]
    fn matches_the_reference_runtime() {
        let Ok(dir) = std::env::var("MWW_DIR") else {
            return;
        };
        let dir = Path::new(&dir);
        let manifest = std::env::var("MWW_MODEL").unwrap_or_else(|_| "irina.json".into());
        let expect: Vec<f32> = std::env::var("MWW_EXPECT")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.parse().ok())
            .collect();
        let mut m = MicroWakeWord::load(&dir.join(manifest)).unwrap();
        for (i, clip) in ["p1.wav", "n1.wav"].iter().enumerate() {
            // Odd chunk sizes must give the same scores as whole-clip processing.
            for chunk in [256usize, 333] {
                let w = ls_hal::wav::read_file(dir.join(clip)).unwrap();
                let mut pcm = vec![0i16; 16000];
                pcm.extend(w.samples.iter().map(|&s| ls_hal::wav::f32_to_s16(s)));
                pcm.extend(vec![0i16; 16000]);
                m.reset().unwrap();
                let mut best = 0.0f32;
                for c in pcm.chunks(chunk) {
                    best = best.max(m.max_probability(c).unwrap());
                }
                if let Some(e) = expect.get(i) {
                    assert!(
                        (best - e).abs() < 0.02,
                        "{clip} in {chunk}-sample chunks: {best} vs {e}"
                    );
                }
            }
            let w = ls_hal::wav::read_file(dir.join(clip)).unwrap();
            let mut pcm = vec![0i16; 16000];
            pcm.extend(w.samples.iter().map(|&s| ls_hal::wav::f32_to_s16(s)));
            pcm.extend(vec![0i16; 16000]);
            m.reset().unwrap();
            let p = m.max_probability(&pcm).unwrap();
            eprintln!("{clip}: {p:.4} (reference {:?})", expect.get(i));
            if let Some(e) = expect.get(i) {
                assert!((p - e).abs() < 0.02, "{clip}: {p} vs reference {e}");
            }
        }
    }
}
