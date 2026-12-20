//! Orion SmartVolume input, before the gain used for the network microphone.
//! Keep only features for the last two seconds of a request. No audio history.
use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::sync::OnceLock;

const N: usize = 256; // 16 ms at 16 kHz
const WINDOWS: usize = 2000 / 16;
const SKIP: usize = 31;
const MIN: usize = 20;

struct Tables {
    hann: [f32; N],
    twiddle: [(f32, f32); N / 2],
    weight: [f32; N / 2 + 1],
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let hann = std::array::from_fn(|i| 0.5 - 0.5 * (TAU * i as f32 / (N - 1) as f32).cos());
        let norm = (N / 2) as f32 * hann.iter().map(|x| x * x).sum::<f32>();
        let weight = std::array::from_fn(|k| {
            if k == 0 {
                return 0.;
            }
            let z = (16000.0 * k as f64 / N as f64).powi(2);
            // IEC A-weighting, power scale. Fold window normalization into the table.
            let r = 148698928.0 * z * z
                / ((z + 148698928.)
                    * (z + 424.31866455)
                    * ((z + 11589.09277344) * (z + 544440.6875)).sqrt());
            let edge = if k == N / 2 { 0.25 } else { 1.0 };
            edge * (10f64.powf(0.2) * r * r) as f32 / norm
        });
        let twiddle = std::array::from_fn(|i| (-TAU * i as f32 / N as f32).sin_cos());
        Tables {
            hann,
            twiddle,
            weight,
        }
    })
}

/// Fixed-size radix-2 FFT. No allocations or trig in the capture path.
fn spectrum(pcm: &[i16]) -> [f32; N / 2 + 1] {
    let t = tables();
    let mut x = [(0f32, 0f32); N];
    for (i, &sample) in pcm.iter().enumerate() {
        x[(i as u8).reverse_bits() as usize].0 = (sample as f32 + 0.5) * t.hann[i] / 32767.5;
    }
    let mut half = 1;
    while half < N {
        for block in x.chunks_exact_mut(half * 2) {
            let (left, right) = block.split_at_mut(half);
            for (k, (a, b)) in left.iter_mut().zip(right).enumerate() {
                let (s, c) = t.twiddle[k * (N / 2) / half];
                let (re, im) = (b.0 * c - b.1 * s, b.0 * s + b.1 * c);
                *b = (a.0 - re, a.1 - im);
                *a = (a.0 + re, a.1 + im);
            }
        }
        half *= 2;
    }
    std::array::from_fn(|i| x[i].0 * x[i].0 + x[i].1 * x[i].1)
}

#[derive(Default, Copy, Clone)]
struct Frame {
    db: f32,
    voiced: bool,
    breathy: bool,
    playback: bool,
}

impl Frame {
    fn measure(pcm: &[i16], playback: bool) -> Self {
        let power = spectrum(pcm);
        let energy: f32 = power.iter().zip(&tables().weight).map(|(x, w)| x * w).sum();
        let db = 10.0 * energy.max(1e-15).log10();
        let mut frame = Frame {
            db,
            playback,
            ..Self::default()
        };
        if db < -80. {
            return frame;
        }

        // A quiet voiced vowel still has a pitch. Look for periodic energy
        // at 90..400 Hz and for low harmonics, independent of input gain.
        let mean = pcm.iter().map(|&x| x as f32).sum::<f32>() / N as f32;
        let x: [f32; N] = std::array::from_fn(|i| pcm[i] as f32 - mean);
        let periodic = (40..=178).step_by(2).any(|lag| {
            let (mut aa, mut ab, mut bb) = (0., 0., 0.);
            for (&a, &b) in x.iter().zip(&x[lag..]) {
                aa += a * a;
                ab += a * b;
                bb += b * b;
            }
            ab > 0. && ab * ab > 0.65 * 0.65 * aa * bb
        });
        let band = &power[2..113]; // 125 Hz .. 7 kHz
        let total = band.iter().sum::<f32>().max(1e-15);
        let low = power[2..9].iter().sum::<f32>() / total;
        let high = power[24..113].iter().sum::<f32>() / total;
        let flatness = (band.iter().map(|p| p.max(1e-18).ln()).sum::<f32>() / band.len() as f32)
            .exp()
            * band.len() as f32
            / total;
        let crossings = x.windows(2).filter(|p| p[0] * p[1] < 0.).count();
        frame.voiced = periodic || low > 0.55;
        frame.breathy = !frame.voiced
            && low < 0.24
            && high > 0.22
            && (0.012..0.53).contains(&flatness)
            && (24..126).contains(&crossings);
        frame
    }
}

fn quantile(sorted: &[f32], q: f32) -> f32 {
    let pos = q * (sorted.len() - 1) as f32;
    let a = sorted[pos.floor() as usize];
    a + pos.fract() * (sorted[pos.ceil() as usize] - a)
}

#[derive(Default, Debug, Clone, Copy, serde::Serialize)]
pub struct Estimate {
    pub ambient: Option<f32>,
    pub speech_db: Option<f32>,
    pub weak_voiced: bool,
    pub whisper: bool,
}

#[derive(Default)]
pub struct Analysis {
    partial: Vec<i16>,
    frames: VecDeque<Frame>,
    partial_playback: bool,
}

impl Analysis {
    pub fn feed(&mut self, mut pcm: &[i16], playback: bool) {
        while !pcm.is_empty() {
            let n = pcm.len().min(N - self.partial.len());
            self.partial.extend_from_slice(&pcm[..n]);
            self.partial_playback |= playback;
            pcm = &pcm[n..];
            if self.partial.len() == N {
                if self.frames.len() == WINDOWS {
                    self.frames.pop_front();
                }
                self.frames
                    .push_back(Frame::measure(&self.partial, self.partial_playback));
                self.partial.clear();
                self.partial_playback = false;
            }
        }
    }

    pub fn estimate(&self) -> Estimate {
        let mut out = Estimate::default();
        if self.frames.len() < MIN {
            return out;
        }
        let mut levels: Vec<f32> = self.frames.iter().skip(SKIP).map(|f| f.db).collect();
        if levels.len() >= MIN {
            levels.sort_unstable_by(f32::total_cmp);
            let q = quantile(&levels, 0.15);
            let power = (10f32.powf(q / 10.) - 1e-15).max(10f32.powf(-12.18));
            out.ambient = Some((121.8 + 10. * power.log10()).max(0.));
        }
        // Exclude the activation chime and loudspeaker leakage from style
        // detection. Require modulation above background and sustained evidence.
        levels.clear();
        levels.extend(self.frames.iter().filter(|f| !f.playback).map(|f| f.db));
        if levels.len() < MIN {
            return out;
        }
        levels.sort_unstable_by(f32::total_cmp);
        let floor = quantile(&levels, 0.15);
        let speech = quantile(&levels, 0.90);
        if speech < floor + 8. || speech < -77. {
            return out;
        }
        let threshold = (floor + 6.).max(speech - 15.).max(-80.);
        let (mut active, mut voiced, mut breathy) = (0, 0, 0);
        for f in self
            .frames
            .iter()
            .filter(|f| !f.playback && f.db > threshold)
        {
            active += 1;
            voiced += i32::from(f.voiced);
            breathy += i32::from(f.breathy);
        }
        if active >= 10 {
            out.speech_db = Some(speech);
            out.weak_voiced = speech < -53. && voiced >= 6 && voiced * 3 >= active;
            out.whisper = active >= 16 && breathy * 2 >= active && voiced * 8 <= active;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_tone_and_quantile() {
        let tone: Vec<_> = (0..256)
            .map(|i| (327.68 * (TAU * i as f32 / 16.).sin()).round() as i16)
            .collect();
        assert!((Frame::measure(&tone, false).db + 43.01).abs() < 0.05);
        let mut a = Analysis::default();
        a.feed(&[0; 50 * N], false);
        assert!(a.estimate().ambient.is_none());
        a.feed(&[0; N], false);
        assert!(a.estimate().ambient.unwrap() < 0.001);
        for (f, db) in a.frames.iter_mut().skip(SKIP).zip(-80..-60) {
            f.db = db as f32;
        }
        assert!((a.estimate().ambient.unwrap() - 44.65).abs() < 0.01);
        a.feed(&[0; 130 * N], false);
        assert_eq!(a.frames.len(), WINDOWS);
    }
    #[test]
    fn quiet_voiced_speech_is_not_whispering() {
        let mut a = Analysis::default();
        a.feed(&[0; 40 * N], false);
        let tone: Vec<_> = (0..60 * N)
            .map(|i| (74. * (TAU * i as f32 / 80.).sin()) as i16)
            .collect();
        for b in tone.chunks(320) {
            a.feed(b, false);
        }
        let e = a.estimate();
        assert!(e.weak_voiced && !e.whisper, "{e:?}");
    }
    #[test]
    fn sustained_unvoiced_formants_but_not_playback_or_steady_noise() {
        let mut seed = 41_u32;
        let mut low = 0.;
        let mut lower = 0.;
        let signal: Vec<_> = (0..58 * N)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = (seed as i32) as f32 / i32::MAX as f32;
                low = 0.62 * low + 0.38 * white;
                lower = 0.72 * lower + 0.28 * low;
                ((low - lower) * 260.) as i16
            })
            .collect();
        for playing in [true, false] {
            let mut a = Analysis::default();
            a.feed(&signal, playing);
            assert!(!a.estimate().whisper);
            a.feed(&[0; N * 25], false);
            assert_eq!(a.estimate().whisper, !playing, "{:?}", a.estimate());
        }
    }
}
