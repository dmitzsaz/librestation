//! Stereo music processing at 48 kHz. Each section subtracts a fraction of a
//! unity-peak band pass. Its poles do not move when the cut changes.
use ls_ipc::room::{Profile, MAX_BANDS, RATE};
use std::f64::consts::TAU;

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub enabled: bool,
    pub cut_db: [f64; MAX_BANDS],
    pub duck: f64,
    pub ramp_ms: u64,
}

impl Settings {
    fn active(&self) -> bool {
        self.enabled && self.cut_db.iter().any(|&db| db > 0.)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            cut_db: [0.; MAX_BANDS],
            duck: 1.,
            ramp_ms: 300,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Delay {
    z1: f64,
    z2: f64,
}

impl Delay {
    fn step(&mut self, x: f64, [b0, b1, b2, a1, a2]: [f64; 5]) -> f64 {
        let y = b0 * x + self.z1;
        self.z1 = b1 * x - a1 * y + self.z2;
        self.z2 = b2 * x - a2 * y;
        y
    }
}

struct Band {
    coefficients: [f64; 5],
    state: [Delay; 2],
    amount: f64,
    target: f64,
}

impl Band {
    fn new(hz: f64, q: f64, db: f64) -> Self {
        let (sin, cos) = (TAU * hz / RATE as f64).sin_cos();
        let alpha = sin / (2. * q);
        let b = alpha / (1. + alpha);
        let a1 = -2. * cos / (1. + alpha);
        let a2 = (1. - alpha) / (1. + alpha);
        let target = amount(db);
        Self {
            coefficients: [b, 0., -b, a1, a2],
            state: Default::default(),
            amount: target,
            target,
        }
    }
}

fn amount(db: f64) -> f64 {
    1. - 10f64.powf(-db / 20.)
}

// ITU-R BS.1770 K weighting, used only for a relative level estimate.
fn power(state: &mut [Delay; 2], x: f64) -> f64 {
    let high = state[0].step(
        x,
        [
            1.53512485958697,
            -2.69169618940638,
            1.19839281085285,
            -1.69065929318241,
            0.73248077421585,
        ],
    );
    state[1]
        .step(high, [1., -2., 1., -1.99004745483398, 0.99007225036621])
        .powi(2)
}

const FADE: f64 = RATE as f64 / 20.; // 50 ms

pub struct Dsp {
    bands: Vec<Band>,
    mix: f64,
    duck: f64,
    levels: Levels,
}

struct Levels {
    meter: [[[Delay; 2]; 2]; 2],
    energy: [f64; 2],
    count: u32,
    trim: f64,
    goal: f64,
    headroom: f64,
}

impl Default for Levels {
    fn default() -> Self {
        Self {
            meter: Default::default(),
            energy: [0.; 2],
            count: 0,
            trim: 1.,
            goal: 1.,
            headroom: 1.,
        }
    }
}

impl Dsp {
    pub fn new(profile: Option<&Profile>, s: Settings) -> Self {
        let bands = profile.map_or_else(Vec::new, |p| {
            p.center_bins
                .iter()
                .zip(s.cut_db)
                .map(|(&k, db)| Band::new(p.hz(k), p.q, db))
                .collect()
        });
        Self {
            bands,
            mix: if s.active() { FADE } else { 0. },
            duck: s.duck,
            levels: Levels::default(),
        }
    }

    pub fn process(&mut self, input: &[f32], s: Settings, output: &mut Vec<i16>) {
        output.clear();
        let active = s.active();
        if active {
            // Restart with clean delays after a full bypass. A reversed fade
            // keeps the live filter state and continues from its current mix.
            if self.mix == 0. {
                self.levels = Levels::default();
            }
            for (b, db) in self.bands.iter_mut().zip(s.cut_db) {
                b.target = amount(db);
                if self.mix == 0. {
                    b.state = Default::default();
                    b.amount = b.target;
                }
            }
        }
        let step = 1. / (s.ramp_ms.clamp(1, 10000) * 48) as f64;
        for frame in input.as_chunks::<2>().0 {
            self.duck += (s.duck - self.duck).clamp(-step, step);
            self.mix = (self.mix + if active { 1. } else { -1. }).clamp(0., FADE);
            let dry = frame.map(f64::from);
            let pair = if self.mix == 0. {
                dry
            } else {
                self.correct(dry)
            };
            output.extend(pair.map(|x| (x * self.duck * 32768.).round() as i16));
        }
    }

    fn correct(&mut self, dry: [f64; 2]) -> [f64; 2] {
        let mut wet = dry;
        for b in &mut self.bands {
            b.amount += (b.target - b.amount) / 24000.;
            for (x, z) in wet.iter_mut().zip(&mut b.state) {
                *x -= b.amount * z.step(*x, b.coefficients);
            }
        }
        let gain = self.levels.gain(dry, wet);
        std::array::from_fn(|c| dry[c] + self.mix / FADE * (wet[c] * gain - dry[c]))
    }
}

impl Levels {
    fn gain(&mut self, dry: [f64; 2], wet: [f64; 2]) -> f64 {
        for (i, pair) in [dry, wet].iter().enumerate() {
            let e = power(&mut self.meter[i][0], pair[0]) + power(&mut self.meter[i][1], pair[1]);
            self.energy[i] += e - self.energy[i] / 144000.;
        }
        self.count += 1;
        if self.count == 480 {
            self.count = 0;
            if self.energy[1] > 0.1 {
                self.goal = (self.energy[0] / self.energy[1])
                    .sqrt()
                    .clamp(1., 10f64.powf(1.5 / 20.))
            }
        }
        self.trim += (self.goal - self.trim) / 24000.;
        let peak = wet[0].abs().max(wet[1].abs()) * self.trim;
        self.headroom += (1. - self.headroom) / 12000.;
        if peak * self.headroom > 0.99996 {
            self.headroom = 0.99996 / peak
        }
        self.trim * self.headroom
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bypass_ducking_and_in_stream_switch() {
        let p: Profile = serde_json::from_str(ls_ipc::room::ORION).unwrap();
        let mut s = Settings::default();
        s.cut_db[5] = 3.;
        let mut dsp = Dsp::new(Some(&p), s);
        let mut out = vec![];
        let ramp: Vec<_> = (i16::MIN..=i16::MAX).map(|x| x as f32 / 32768.).collect();
        dsp.process(&ramp, s, &mut out);
        assert!(out.iter().copied().eq(i16::MIN..=i16::MAX));
        let input: Vec<_> = (0..48000)
            .flat_map(|i| {
                [
                    ((i as f64 * TAU * p.hz(37) / 48000.).sin() * 0.5) as f32,
                    0.,
                ]
            })
            .collect();
        s.enabled = true;
        dsp.process(&input, s, &mut out);
        assert!(out[48000..]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|c| c[1] == 0 && c[0].abs() < 14000));
        s.enabled = false;
        dsp.process(&ramp, s, &mut out);
        assert_eq!(out[5000], i16::MIN + 5000);
        assert_eq!(dsp.mix, 0.);
        let frozen = dsp.levels.energy;
        s.duck = 0.1;
        dsp.process(&ramp, s, &mut out);
        assert_eq!(out.last(), Some(&3277));
        assert_eq!(dsp.levels.energy, frozen);
        s.enabled = true;
        dsp.process(&[0.; 4800], s, &mut out);
        assert!(out.iter().all(|&x| x == 0));
        assert_eq!(dsp.levels.energy, [0.; 2]);
    }
}
