//! Integer-ratio decimation with a windowed-sinc low-pass FIR (used by the simulator and for
//! monitoring raw channels at the output rate).

pub struct Decimator {
    factor: usize,
    taps: Vec<f32>,
    hist: Vec<f32>,
    phase: usize,
}

impl Decimator {
    pub fn new(factor: usize) -> Self {
        assert!(factor >= 1);
        let n = 16 * factor + 1;
        let fc = 0.45 / factor as f32; // cutoff, fraction of the input rate
        let m = (n - 1) as f32 / 2.0;
        let mut taps: Vec<f32> = (0..n)
            .map(|i| {
                let x = i as f32 - m;
                let sinc = if x == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * std::f32::consts::PI * fc * x).sin() / (std::f32::consts::PI * x)
                };
                let w =
                    0.54 - 0.46 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
                sinc * w
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Decimator {
            factor,
            hist: vec![0.0; n],
            taps,
            phase: 0,
        }
    }

    /// Pushes input samples, appends decimated output to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = self.taps.len();
        for &x in input {
            self.hist.rotate_left(1);
            self.hist[n - 1] = x;
            self.phase += 1;
            if self.phase == self.factor {
                self.phase = 0;
                let y: f32 = self.hist.iter().zip(&self.taps).map(|(a, b)| a * b).sum();
                out.push(y);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_low_and_rejects_high_frequencies() {
        let rate = 96000.0;
        let gen = |f: f32| {
            (0..96000)
                .map(|i| (2.0 * std::f32::consts::PI * f * i as f32 / rate).sin())
                .collect::<Vec<_>>()
        };
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let mut d = Decimator::new(6);
        let mut out = Vec::new();
        d.push(&gen(1000.0), &mut out);
        assert_eq!(out.len(), 16000);
        assert!((rms(&out[1000..]) - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02);
        let mut d = Decimator::new(6);
        let mut out = Vec::new();
        d.push(&gen(20000.0), &mut out);
        assert!(rms(&out[1000..]) < 0.02);
    }
}
